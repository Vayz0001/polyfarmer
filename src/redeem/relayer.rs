//! The Deposit Wallet `Batch` (EIP-712) and a small client for Polymarket's gasless relayer.
//!
//! The relayer is the only way to run calls from a Deposit Wallet: it hands the signed batch to the wallet factory,
//! which calls `wallet.execute(batch, signature)`. The wallet checks a plain ECDSA signature by its `owner()` over the
//! batch's EIP-712 digest (WalletLib.sol), so the types and the domain here must match the contract's byte for byte.
//! A Safe's transaction ([`super::safe`]) goes through the same `/submit`; its nonce and status have their own
//! endpoints.
//!
//! Every request is time-limited and none is retried here: a refusal stops the job with the relayer's own words
//! (the invariant "Outages back off, rejections pause. No retry storms").

use std::time::Duration;

use alloy::primitives::{Address, Signature, B256, U256};
use alloy::signers::local::PrivateKeySigner;
use alloy::signers::SignerSync as _;
use alloy::sol_types::{Eip712Domain, SolStruct as _};
use reqwest::header::CONTENT_TYPE;
use reqwest::{Method, StatusCode, Url};
use serde::de::value::StrDeserializer;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::builder_auth::{builder_headers, BuilderCreds, POLY_BUILDER_SIGNATURE};
use super::{RedeemError, DEPOSIT_WALLET_FACTORY, POLYGON_CHAIN_ID};

/// Polymarket's relayer.
pub const RELAYER_URL: &str = "https://relayer-v2.polymarket.com";
/// Each relayer request, from connect to the last byte of the answer.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// The most characters kept of a text the relayer sends back.
const REMOTE_TEXT_MAX_CHARS: usize = 300;
/// Relayer transaction ids are UUIDs; this bounds anything else.
const TRANSACTION_ID_MAX_LEN: usize = 64;
/// The most of an answer that is read; the relayer's answers are a few hundred bytes.
const MAX_ANSWER_BYTES: usize = 64 * 1024;
/// Stands in for an answer over [`MAX_ANSWER_BYTES`].
const TOO_LARGE: &str = "an answer over 64 KiB, not read";

const NONCE_PATH: &str = "/v1/account/transactions/params";
const SUBMIT_PATH: &str = "/submit";
const TRANSACTION_PATH: &str = "/v1/account/transactions/";
/// A Safe's nonce (relayer-openapi.yaml `GET /nonce`).
const SAFE_NONCE_PATH: &str = "/nonce";
/// A transaction's status, documented for every type (relayer-openapi.yaml `GET /transaction`).
const SAFE_TRANSACTION_PATH: &str = "/transaction";
/// `GET /relay-payload?address=&type=PROXY`: the relay and hub nonce for a Proxy request (Polymarket's clients'
/// `getRelayPayload`).
const RELAY_PAYLOAD_PATH: &str = "/relay-payload";

alloy::sol! {
    /// One call a Deposit Wallet makes (WalletLib.sol `Call`).
    #[derive(Debug, PartialEq, Eq)]
    struct Call {
        address target;
        uint256 value;
        bytes data;
    }

    /// What the wallet's owner signs (WalletLib.sol `Batch`). `nonce` must equal the wallet's own, and the wallet
    /// refuses the batch after `deadline` (Unix seconds). All calls run, or none.
    #[derive(Debug, PartialEq, Eq)]
    struct Batch {
        address wallet;
        uint256 nonce;
        uint256 deadline;
        Call[] calls;
    }
}

/// The wallet's EIP-712 domain: name "DepositWallet", version "1", Polygon, verified by the wallet itself.
pub fn domain(wallet: Address) -> Eip712Domain {
    alloy::sol_types::eip712_domain! {
        name: "DepositWallet",
        version: "1",
        chain_id: POLYGON_CHAIN_ID,
        verifying_contract: wallet,
    }
}

/// What the owner signs: `keccak256(0x1901 ‖ domainSeparator(batch.wallet) ‖ hashStruct(batch))`.
pub fn batch_digest(batch: &Batch) -> B256 {
    batch.eip712_signing_hash(&domain(batch.wallet))
}

/// The owner's signature over [`batch_digest`]. The key never leaves `signer`.
pub fn sign_batch(signer: &PrivateKeySigner, batch: &Batch) -> Result<Signature, RedeemError> {
    signer
        .sign_hash_sync(&batch_digest(batch))
        .map_err(|e| RedeemError::Transport(format!("couldn't sign the batch: {e}")))
}

/// The `/submit` body for a signed batch, in the field order of Polymarket's docs (trading/wallets-auth, "Execute
/// Gasless Transactions"). Serialized once: these exact bytes are signed for the builder headers and sent.
/// `signature` goes out as r ‖ s ‖ v with v = 27 or 28, the form the wallet's ECDSA check reads. An empty batch is
/// refused.
pub fn submit_body(
    signer: Address,
    batch: &Batch,
    signature: &Signature,
    metadata: &str,
) -> Result<String, RedeemError> {
    if batch.calls.is_empty() {
        return Err(RedeemError::NothingToClose);
    }
    let body = SubmitBody {
        kind: "WALLET",
        from: signer.to_checksum(None),
        to: DEPOSIT_WALLET_FACTORY.to_checksum(None),
        nonce: batch.nonce.to_string(),
        signature: alloy::hex::encode_prefixed(signature.as_bytes()),
        metadata,
        deposit_wallet_params: DepositWalletParams {
            deposit_wallet: batch.wallet.to_checksum(None),
            deadline: batch.deadline.to_string(),
            calls: batch
                .calls
                .iter()
                .map(|call| CallBody {
                    target: call.target.to_checksum(None),
                    value: call.value.to_string(),
                    data: alloy::hex::encode_prefixed(&call.data),
                })
                .collect(),
        },
    };
    serde_json::to_string(&body).map_err(|e| RedeemError::Transport(format!("couldn't encode the batch: {e}")))
}

// Serialized in declaration order, which is the order of the docs.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SubmitBody<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    from: String,
    to: String,
    nonce: String,
    signature: String,
    metadata: &'a str,
    deposit_wallet_params: DepositWalletParams,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DepositWalletParams {
    deposit_wallet: String,
    deadline: String,
    calls: Vec<CallBody>,
}

#[derive(Serialize)]
struct CallBody {
    target: String,
    value: String,
    data: String,
}

/// A relayer transaction's state. `Confirmed` is the end of a success; `Invalid` and `Failed` are the end of a
/// failure. Any other text from the relayer is an error, never a guess.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum RelayerState {
    #[serde(rename = "STATE_NEW")]
    New,
    #[serde(rename = "STATE_EXECUTED")]
    Executed,
    #[serde(rename = "STATE_MINED")]
    Mined,
    #[serde(rename = "STATE_CONFIRMED")]
    Confirmed,
    #[serde(rename = "STATE_INVALID")]
    Invalid,
    #[serde(rename = "STATE_FAILED")]
    Failed,
}

/// The relayer's own name for the state, e.g. `STATE_FAILED`.
impl std::fmt::Display for RelayerState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            RelayerState::New => "STATE_NEW",
            RelayerState::Executed => "STATE_EXECUTED",
            RelayerState::Mined => "STATE_MINED",
            RelayerState::Confirmed => "STATE_CONFIRMED",
            RelayerState::Invalid => "STATE_INVALID",
            RelayerState::Failed => "STATE_FAILED",
        })
    }
}

/// The relayer took the batch. Its id is checked: letters, digits and `-` only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmitReply {
    pub transaction_id: String,
    pub state: RelayerState,
}

/// A submitted transaction as the relayer reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayerTx {
    pub transaction_id: String,
    pub state: RelayerState,
    /// `None` until the relayer has sent it on-chain.
    pub tx_hash: Option<B256>,
    /// The relayer's reason for a failure, as one bounded line.
    pub error: Option<String>,
}

#[derive(Deserialize)]
struct NonceReply {
    nonce: String,
}

#[derive(Deserialize)]
struct SubmitWire {
    #[serde(rename = "transactionID")]
    transaction_id: String,
    state: RelayerState,
}

#[derive(Deserialize)]
struct TransactionWire {
    transaction_id: String,
    /// `""` until the transaction is on-chain.
    transaction_hash: String,
    state: RelayerState,
    #[serde(default)]
    error_msg: Option<String>,
}

/// A client for Polymarket's relayer, authenticated with a builder key. Every request is limited to
/// [`REQUEST_TIMEOUT`] and none is retried. Redirects are not followed: they would carry the signed headers to
/// another host.
#[derive(Debug)]
pub struct Relayer {
    http: reqwest::Client,
    base: Url,
    creds: BuilderCreds,
}

impl Relayer {
    /// A client for the relayer at `base`: [`RELAYER_URL`], or a loopback address in tests.
    pub fn new(base: &str, creds: BuilderCreds) -> Result<Self, RedeemError> {
        Self::with_http(base, creds, http_builder())
    }

    /// Tests add loopback-only settings (no proxy, HTTP/2) to [`http_builder`] through this.
    fn with_http(base: &str, creds: BuilderCreds, http: reqwest::ClientBuilder) -> Result<Self, RedeemError> {
        let base = Url::parse(base).map_err(|e| RedeemError::Transport(format!("bad relayer address: {e}")))?;
        let http = http.build().map_err(|e| RedeemError::Transport(format!("HTTP client unavailable: {e}")))?;
        Ok(Self { http, base, creds })
    }

    /// The Deposit Wallet nonce the relayer expects next from `signer` (`GET /v1/account/transactions/params`).
    pub async fn wallet_nonce(&self, signer: Address) -> Result<U256, RedeemError> {
        const WHAT: &str = "the relayer's wallet nonce";
        let mut url = self.url(NONCE_PATH)?;
        url.query_pairs_mut().append_pair("address", &signer.to_checksum(None)).append_pair("type", "WALLET");
        let (reply, _) = self.send::<NonceReply>(WHAT, Method::GET, url, None).await?;
        parse_decimal_u256(&reply.nonce).ok_or_else(|| bad_reply(WHAT, "not a decimal number"))
    }

    /// The Safe nonce the relayer expects next from `signer`'s Safe (`GET /nonce?address=&type=SAFE`). Sent without
    /// builder headers, as Polymarket's clients send it.
    pub async fn safe_nonce(&self, signer: Address) -> Result<U256, RedeemError> {
        const WHAT: &str = "the relayer's Safe nonce";
        let mut url = self.url(SAFE_NONCE_PATH)?;
        url.query_pairs_mut().append_pair("address", &signer.to_checksum(None)).append_pair("type", "SAFE");
        let (reply, _) = self.get_unsigned::<Value>(WHAT, url).await?;
        let nonce = reply_object(WHAT, &reply)?.get("nonce").and_then(Value::as_str);
        nonce.and_then(parse_decimal_u256).ok_or_else(|| bad_reply(WHAT, "not a decimal number"))
    }

    /// Sends a body made by [`submit_body`], exactly as given (`POST /submit`). Never retried. Any error other than
    /// a refusal (401, 429, other 4xx) leaves open whether the relayer took the batch.
    /// [`RedeemError::BuilderKeyUnreadable`] comes only from making the headers, before the request is sent.
    pub async fn submit(&self, body: &str) -> Result<SubmitReply, RedeemError> {
        const WHAT: &str = "the relayer's answer to the batch";
        let url = self.url(SUBMIT_PATH)?;
        let (reply, _) = self.send::<SubmitWire>(WHAT, Method::POST, url, Some(body)).await?;
        if !is_transaction_id(&reply.transaction_id) {
            return Err(bad_reply(WHAT, "no usable transaction id"));
        }
        Ok(SubmitReply { transaction_id: reply.transaction_id, state: reply.state })
    }

    /// The state of a submitted transaction (`GET /v1/account/transactions/{id}`). A malformed `id` is refused
    /// before any request.
    pub async fn transaction(&self, id: &str) -> Result<RelayerTx, RedeemError> {
        const WHAT: &str = "the relayer's transaction status";
        if !is_transaction_id(id) {
            return Err(RedeemError::Transport("that relayer transaction id is malformed".to_owned()));
        }
        let url = self.url(&format!("{TRANSACTION_PATH}{id}"))?;
        let (reply, remote) = self.send::<TransactionWire>(WHAT, Method::GET, url, None).await?;
        if reply.transaction_id != id {
            return Err(bad_reply(WHAT, "another transaction"));
        }
        let tx_hash = match reply.transaction_hash.as_str() {
            "" => None,
            hash => Some(hash.parse::<B256>().map_err(|_| bad_reply(WHAT, "a malformed transaction hash"))?),
        };
        let error = reply.error_msg.map(|text| remote.line(&text)).filter(|text| !text.is_empty());
        Ok(RelayerTx { transaction_id: reply.transaction_id, state: reply.state, tx_hash, error })
    }

    /// The state of a submitted Safe or Proxy transaction (`GET /transaction?id=`, Polymarket's clients' one status
    /// read for both): an array that must hold exactly that one transaction. Sent without builder headers, as
    /// Polymarket's clients send it. A malformed `id` is refused before any request.
    pub async fn safe_transaction(&self, id: &str) -> Result<RelayerTx, RedeemError> {
        if !is_transaction_id(id) {
            return Err(RedeemError::Transport("that relayer transaction id is malformed".to_owned()));
        }
        let mut url = self.url(SAFE_TRANSACTION_PATH)?;
        url.query_pairs_mut().append_pair("id", id);
        let (reply, _) = self.get_unsigned::<Value>(SAFE_TRANSACTION_WHAT, url).await?;
        parse_safe_transaction(id, &reply)
    }

    fn url(&self, path: &str) -> Result<Url, RedeemError> {
        self.base.join(path).map_err(|e| RedeemError::Transport(format!("bad relayer address: {e}")))
    }

    /// One signed request, time-limited from connect to the last byte, and its 2xx answer decoded, with the means to
    /// quote that answer safely. The builder headers sign the path actually requested and, for a POST, the exact body
    /// sent.
    async fn send<T: DeserializeOwned>(
        &self,
        what: &'static str,
        method: Method,
        url: Url,
        body: Option<&str>,
    ) -> Result<(T, RemoteText<'_>), RedeemError> {
        let timestamp = chrono::Utc::now().timestamp();
        let headers = builder_headers(&self.creds, timestamp, method.as_str(), url.path(), body)?;
        // Always set by builder_headers.
        let signature = headers.get(POLY_BUILDER_SIGNATURE).and_then(|v| v.to_str().ok()).unwrap_or_default();
        let remote = RemoteText { creds: Some(&self.creds), signature: signature.to_owned() };
        let mut request = self.http.request(method, url).headers(headers);
        if let Some(body) = body {
            request = request.header(CONTENT_TYPE, "application/json").body(body.to_owned());
        }
        exchange(what, request, remote).await
    }

    /// A GET without builder headers, for the endpoints Polymarket's clients call that way.
    async fn get_unsigned<T: DeserializeOwned>(
        &self,
        what: &'static str,
        url: Url,
    ) -> Result<(T, RemoteText<'_>), RedeemError> {
        let remote = RemoteText { creds: Some(&self.creds), signature: String::new() };
        exchange(what, self.http.get(url), remote).await
    }
}

/// Sends `request`, time-limited from connect to the last byte, and decodes its 2xx answer; `remote` quotes it.
async fn exchange<'a, T: DeserializeOwned>(
    what: &'static str,
    request: reqwest::RequestBuilder,
    remote: RemoteText<'a>,
) -> Result<(T, RemoteText<'a>), RedeemError> {
    let exchange = async {
        let response = request.send().await.map_err(|e| transport_error(what, &e, &remote))?;
        let status = response.status();
        let answer = read_capped(response).await.map_err(|e| transport_error(what, &e, &remote))?;
        Ok::<_, RedeemError>((status, answer))
    };
    let (status, answer) =
        tokio::time::timeout(REQUEST_TIMEOUT, exchange).await.map_err(|_| RedeemError::Timeout(what))??;
    check_status(status, || answer.as_deref().map_or_else(|| TOO_LARGE.to_owned(), |answer| remote.reason(answer)))?;
    let answer = answer.ok_or_else(|| RedeemError::Transport(format!("{what}: {TOO_LARGE}")))?;
    let value = serde_json::from_slice(&answer).map_err(|e| bad_reply(what, &remote.line(&e.to_string())))?;
    Ok((value, remote))
}

/// What Polymarket's relayer says a Proxy request from a signer must be signed for: the relay that will send it and
/// the relay hub nonce it expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelayPayload {
    pub relay: Address,
    pub nonce: U256,
}

/// Polymarket's relayer without a builder key: only the reads Polymarket's clients send unsigned. Every request is
/// limited to [`REQUEST_TIMEOUT`], none is retried, and redirects are not followed.
#[derive(Debug)]
pub struct PublicRelayer {
    http: reqwest::Client,
    base: Url,
}

impl PublicRelayer {
    /// A client for the relayer at `base`: [`RELAYER_URL`], or a loopback address in tests.
    pub fn new(base: &str) -> Result<Self, RedeemError> {
        Self::with_http(base, http_builder())
    }

    fn with_http(base: &str, http: reqwest::ClientBuilder) -> Result<Self, RedeemError> {
        let base = Url::parse(base).map_err(|e| RedeemError::Transport(format!("bad relayer address: {e}")))?;
        let http = http.build().map_err(|e| RedeemError::Transport(format!("HTTP client unavailable: {e}")))?;
        Ok(Self { http, base })
    }

    /// The relay and hub nonce for a Proxy request from `signer` (`GET /relay-payload?address=&type=PROXY`), fresh
    /// for each request signed.
    pub async fn relay_payload(&self, signer: Address) -> Result<RelayPayload, RedeemError> {
        let mut url = self
            .base
            .join(RELAY_PAYLOAD_PATH)
            .map_err(|e| RedeemError::Transport(format!("bad relayer address: {e}")))?;
        url.query_pairs_mut().append_pair("address", &signer.to_checksum(None)).append_pair("type", "PROXY");
        let remote = RemoteText { creds: None, signature: String::new() };
        let (reply, _) = exchange::<Value>(RELAY_PAYLOAD_WHAT, self.http.get(url), remote).await?;
        parse_relay_payload(&reply)
    }
}

/// The relayer client's HTTP settings.
fn http_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        // reqwest resends HTTP/2 refusals by default; a signed batch goes out once, and only the job may try again.
        .retry(reqwest::retry::never())
        .redirect(reqwest::redirect::Policy::none())
}

/// The answer's bytes, or `None` once they pass [`MAX_ANSWER_BYTES`]; the rest is never read.
async fn read_capped(mut response: reqwest::Response) -> Result<Option<Vec<u8>>, reqwest::Error> {
    let mut answer = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if answer.len().saturating_add(chunk.len()) > MAX_ANSWER_BYTES {
            return Ok(None);
        }
        answer.extend_from_slice(&chunk);
    }
    Ok(Some(answer))
}

/// 2xx passes. 401 is a revoked or invalid builder key, 429 the relayer's quota, any other 4xx a refusal with the
/// relayer's text (e.g. "batch nonce 7 does not match on-chain nonce 8"). Anything else is an outage.
fn check_status(status: StatusCode, reason: impl FnOnce() -> String) -> Result<(), RedeemError> {
    match status.as_u16() {
        200..=299 => Ok(()),
        401 => Err(RedeemError::RelayerUnauthorized),
        429 => Err(RedeemError::RelayerRateLimited),
        code @ 400..=499 => Err(RedeemError::RelayerRejected { status: code, message: reason() }),
        code => Err(RedeemError::Transport(format!("the relayer answered {code}: {}", reason()))),
    }
}

/// Quotes text that came back from the relayer so it is safe to keep in an error or a log. The builder secret, the
/// passphrase and this request's signature become "[redacted]" (a server or gateway could echo what it was sent),
/// and only then is the text cut to one bounded line, so a cut can't leave part of a credential behind. A client
/// without a builder key has no credentials to take out.
struct RemoteText<'a> {
    creds: Option<&'a BuilderCreds>,
    signature: String,
}

impl RemoteText<'_> {
    fn line(&self, text: &str) -> String {
        match self.creds {
            Some(creds) => one_line(&creds.redact(text, &[&self.signature])),
            None => one_line(text),
        }
    }

    /// The relayer's `{"error": …}` text, else the whole answer.
    fn reason(&self, answer: &[u8]) -> String {
        #[derive(Deserialize)]
        struct ErrorBody {
            error: String,
        }
        let text = match serde_json::from_slice::<ErrorBody>(answer) {
            Ok(body) => self.line(&body.error),
            Err(_) => self.line(&String::from_utf8_lossy(answer)),
        };
        if text.is_empty() {
            "no reason given".to_owned()
        } else {
            text
        }
    }
}

/// Trimmed, control characters turned into spaces (a remote text can't start a log line of its own), and at most
/// [`REMOTE_TEXT_MAX_CHARS`] characters, with "…" when cut.
fn one_line(text: &str) -> String {
    let mut chars = text.trim().chars().map(|c| if c.is_control() { ' ' } else { c });
    let mut line: String = chars.by_ref().take(REMOTE_TEXT_MAX_CHARS).collect();
    if chars.next().is_some() {
        line.push('…');
    }
    line
}

/// `detail` is fixed text or already quoted through [`RemoteText`].
fn bad_reply(what: &str, detail: &str) -> RedeemError {
    RedeemError::Transport(format!("{what} couldn't be read: {detail}"))
}

fn transport_error(what: &'static str, error: &reqwest::Error, remote: &RemoteText<'_>) -> RedeemError {
    if error.is_timeout() {
        return RedeemError::Timeout(what);
    }
    // reqwest's own text is only the top of the chain ("error sending request"); the cause is further down.
    let top: &dyn std::error::Error = error;
    let chain: Vec<String> = std::iter::successors(Some(top), |e| e.source()).map(ToString::to_string).collect();
    RedeemError::Transport(format!("{what}: {}", remote.line(&chain.join(": "))))
}

/// Names the Safe status read in its errors.
const SAFE_TRANSACTION_WHAT: &str = "the relayer's transaction status";

/// A reply that must be a JSON object without an `error`. Read as a [`Value`]: a derived decoder would also take a
/// positional array, and an error beside an answer leaves the answer in doubt.
fn reply_object<'a>(what: &str, reply: &'a Value) -> Result<&'a Map<String, Value>, RedeemError> {
    let object = reply.as_object().ok_or_else(|| bad_reply(what, "not a JSON object"))?;
    if object.contains_key("error") {
        return Err(bad_reply(what, "it carries an error"));
    }
    Ok(object)
}

/// Names the relay payload read in its errors.
const RELAY_PAYLOAD_WHAT: &str = "the relayer's relay for this request";

/// `GET /relay-payload`'s reply: a JSON object with the relay's address and the hub nonce as a decimal string.
fn parse_relay_payload(reply: &Value) -> Result<RelayPayload, RedeemError> {
    const WHAT: &str = RELAY_PAYLOAD_WHAT;
    let object = reply_object(WHAT, reply)?;
    let relay = object
        .get("address")
        .and_then(Value::as_str)
        .and_then(parse_address)
        .ok_or_else(|| bad_reply(WHAT, "no usable relay address"))?;
    let nonce = object
        .get("nonce")
        .and_then(Value::as_str)
        .and_then(parse_decimal_u256)
        .ok_or_else(|| bad_reply(WHAT, "the nonce is not a decimal number"))?;
    Ok(RelayPayload { relay, nonce })
}

/// `0x` and 40 hex digits, all lower-case or in their EIP-55 case, not the zero address.
fn parse_address(text: &str) -> Option<Address> {
    let digits = text.strip_prefix("0x")?;
    if digits.len() != 40 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let lower = !digits.bytes().any(|b| b.is_ascii_uppercase());
    let address = if lower { digits.parse::<Address>().ok()? } else { Address::parse_checksummed(text, None).ok()? };
    (!address.is_zero()).then_some(address)
}

/// `GET /transaction`'s reply for `id`: an array of exactly that one transaction. Its hash may be missing, null or
/// `""` until it is on-chain, never once it is mined or confirmed. This endpoint documents no failure reason.
fn parse_safe_transaction(id: &str, reply: &Value) -> Result<RelayerTx, RedeemError> {
    const WHAT: &str = SAFE_TRANSACTION_WHAT;
    let all = reply.as_array().ok_or_else(|| bad_reply(WHAT, "not a JSON array"))?;
    let [tx] = all.as_slice() else {
        return Err(bad_reply(WHAT, &format!("{} transactions instead of one", all.len())));
    };
    let tx = reply_object(WHAT, tx)?;
    if tx.get("transactionID").and_then(Value::as_str) != Some(id) {
        return Err(bad_reply(WHAT, "another transaction"));
    }
    // Text first: an enum decoder would also take `{"STATE_FAILED": null}`.
    let state = tx
        .get("state")
        .and_then(Value::as_str)
        .and_then(|state| RelayerState::deserialize(StrDeserializer::<serde_json::Error>::new(state)).ok())
        .ok_or_else(|| bad_reply(WHAT, "no known state"))?;
    let tx_hash = match tx.get("transactionHash") {
        None | Some(Value::Null) => None,
        Some(Value::String(hash)) if hash.is_empty() => None,
        Some(hash) => {
            Some(hash.as_str().and_then(parse_tx_hash).ok_or_else(|| bad_reply(WHAT, "a malformed transaction hash"))?)
        }
    };
    if matches!(state, RelayerState::Mined | RelayerState::Confirmed) && tx_hash.is_none() {
        return Err(bad_reply(WHAT, &format!("{state} without its transaction hash")));
    }
    Ok(RelayerTx { transaction_id: id.to_owned(), state, tx_hash, error: None })
}

/// `0x` and 64 hex digits, not all zero.
fn parse_tx_hash(text: &str) -> Option<B256> {
    let digits = text.strip_prefix("0x")?;
    if digits.len() != 64 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    digits.parse::<B256>().ok().filter(|hash| !hash.is_zero())
}

/// Plain decimal digits that fit a uint256.
fn parse_decimal_u256(text: &str) -> Option<U256> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    U256::from_str_radix(text, 10).ok()
}

/// Safe as one URL path segment: letters, digits and `-`, as in the relayer's UUIDs.
fn is_transaction_id(id: &str) -> bool {
    (1..=TRANSACTION_ID_MAX_LEN).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use alloy::primitives::{address, b256, bytes, fixed_bytes, keccak256, Bytes, FixedBytes};
    use secrecy::SecretString;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::*;
    use crate::redeem::builder_auth::hmac_signature;
    use crate::redeem::plan::redeem_calldata;
    use crate::redeem::ROUTER;

    // ---- EIP-712 reference --------------------------------------------------------------------------------------
    // Every constant below was computed outside alloy and outside this crate: by a standalone Python Keccak-256
    // (checked against hashlib.sha3_256 with the SHA-3 padding and against the published digests of "" and "abc"),
    // straight from EIP-712 and WalletLib.sol: typehash ‖ abi-encoded words, keccak256(data) per call, the call
    // hashes concatenated and hashed, then keccak256(0x1901 ‖ domainSeparator ‖ structHash).
    const WALLET: Address = address!("0x6e0c80c90ea6c15917308F820Eac91Ce2724B5b5");
    const NONCE: u64 = 7;
    const DEADLINE: u64 = 1_797_400_000;
    const CONDITION: FixedBytes<31> = fixed_bytes!("02fe78d67baa3ba0288f333ab8e0efaba6001e000000000000000000000000");
    const CALL0_DATA: Bytes = bytes!("d217a3cc02fe78d67baa3ba0288f333ab8e0efaba6001e0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000989680");
    const CALL1_DATA: Bytes = bytes!("d217a3cc02fe78d67baa3ba0288f333ab8e0efaba6001e00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000100000000000000000000000000000000000000000000000000000000004c4b40");
    /// keccak256("EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)"), as published.
    const DOMAIN_TYPEHASH: B256 = b256!("0x8b73c3c69bb8fe3d512ecc4cf759cc79239f7b179b0ffacaa9a75d522b39400f");
    const CALL_TYPEHASH: B256 = b256!("0x84fa2cf05cd88e992eae77e851af68a4ee278dcff6ef504e487a55b3baadfbe5");
    const BATCH_TYPEHASH: B256 = b256!("0x712ef66e8362c387e862cabf0923c209db0fa24cfc97d25eccba7c86f3ee1dd3");
    const DOMAIN_SEPARATOR: B256 = b256!("0x2d0bcccc3e7db61c3b00a779c36e655b0a057593d2ed18661c2b37011e82e598");
    const STRUCT_HASH: B256 = b256!("0x220677b7c1ff6668c41f0ef64bf325e65d26dee23cae3bc6467d5a58dc91fd1c");
    const DIGEST: B256 = b256!("0xe82b84f01027ee33a08dde59b2e6c673cbe6fd8c768f475d6b96648bfe601f65");

    /// WalletLib.sol `BATCH_CONTENTS_TYPE`, verbatim.
    const BATCH_CONTENTS_TYPE: &str =
        "Batch(address wallet,uint256 nonce,uint256 deadline,Call[] calls)Call(address target,uint256 value,bytes data)";

    fn reference_batch() -> Batch {
        Batch {
            wallet: WALLET,
            nonce: U256::from(NONCE),
            deadline: U256::from(DEADLINE),
            calls: vec![
                Call { target: ROUTER, value: U256::ZERO, data: CALL0_DATA },
                Call { target: ROUTER, value: U256::ZERO, data: CALL1_DATA },
            ],
        }
    }

    fn word(value: U256) -> [u8; 32] {
        value.to_be_bytes::<32>()
    }

    fn address_word(address: Address) -> [u8; 32] {
        address.into_word().0
    }

    /// WalletLib.hash(Call), written out: keccak256(abi.encode(CALL_TYPEHASH, target, value, keccak256(data))).
    fn call_hash_by_hand(call: &Call) -> B256 {
        let call_typehash = keccak256("Call(address target,uint256 value,bytes data)");
        let mut encoded = Vec::new();
        encoded.extend_from_slice(call_typehash.as_slice());
        encoded.extend_from_slice(&address_word(call.target));
        encoded.extend_from_slice(&word(call.value));
        encoded.extend_from_slice(keccak256(&call.data).as_slice());
        keccak256(encoded)
    }

    /// WalletLib.hash(Batch), written out.
    fn struct_hash_by_hand(batch: &Batch) -> B256 {
        let concat: Vec<u8> = batch.calls.iter().flat_map(|call| call_hash_by_hand(call).0).collect();
        let mut encoded = Vec::new();
        encoded.extend_from_slice(keccak256(BATCH_CONTENTS_TYPE).as_slice());
        encoded.extend_from_slice(&address_word(batch.wallet));
        encoded.extend_from_slice(&word(batch.nonce));
        encoded.extend_from_slice(&word(batch.deadline));
        encoded.extend_from_slice(keccak256(concat).as_slice());
        keccak256(encoded)
    }

    fn domain_separator_by_hand(wallet: Address) -> B256 {
        let mut encoded = Vec::new();
        encoded.extend_from_slice(
            keccak256("EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)").as_slice(),
        );
        encoded.extend_from_slice(keccak256("DepositWallet").as_slice());
        encoded.extend_from_slice(keccak256("1").as_slice());
        encoded.extend_from_slice(&word(U256::from(137u64)));
        encoded.extend_from_slice(&address_word(wallet));
        keccak256(encoded)
    }

    fn digest_by_hand(batch: &Batch) -> B256 {
        let mut encoded = vec![0x19, 0x01];
        encoded.extend_from_slice(domain_separator_by_hand(batch.wallet).as_slice());
        encoded.extend_from_slice(struct_hash_by_hand(batch).as_slice());
        keccak256(encoded)
    }

    #[test]
    fn the_batch_type_is_wallet_libs_batch_contents_type() {
        assert_eq!(Batch::eip712_encode_type(), BATCH_CONTENTS_TYPE);
        assert_eq!(keccak256(BATCH_CONTENTS_TYPE), BATCH_TYPEHASH);
        assert_eq!(keccak256("Call(address target,uint256 value,bytes data)"), CALL_TYPEHASH);
        assert_eq!(reference_batch().eip712_type_hash(), BATCH_TYPEHASH);
    }

    #[test]
    fn the_domain_separator_matches_the_hand_computation_and_the_reference() {
        assert_eq!(
            keccak256("EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)"),
            DOMAIN_TYPEHASH
        );
        assert_eq!(domain(WALLET).separator(), domain_separator_by_hand(WALLET));
        assert_eq!(domain(WALLET).separator(), DOMAIN_SEPARATOR);
        let other = address!("0x6d8c4e9aDF5748Af82Dabe2C6225207770d6B4fa");
        assert_eq!(domain(other).separator(), domain_separator_by_hand(other));
        assert_ne!(domain(other).separator(), DOMAIN_SEPARATOR);
    }

    #[test]
    fn the_batch_digest_matches_wallet_lib_by_hand_and_the_reference() {
        // The planner's calldata is the reference calldata, so the vector covers what U5 will sign.
        assert_eq!(redeem_calldata(CONDITION, 0, U256::from(10_000_000u64)), CALL0_DATA);
        assert_eq!(redeem_calldata(CONDITION, 1, U256::from(5_000_000u64)), CALL1_DATA);
        let batch = reference_batch();
        assert_eq!(batch.eip712_hash_struct(), STRUCT_HASH);
        assert_eq!(struct_hash_by_hand(&batch), STRUCT_HASH);
        assert_eq!(digest_by_hand(&batch), DIGEST);
        assert_eq!(batch_digest(&batch), DIGEST);
    }

    #[test]
    fn every_field_of_the_batch_is_signed() {
        let base = batch_digest(&reference_batch());
        let mut changes: Vec<Batch> = Vec::new();
        let mut b = reference_batch();
        b.wallet = ROUTER;
        changes.push(b);
        let mut b = reference_batch();
        b.nonce = U256::from(NONCE + 1);
        changes.push(b);
        let mut b = reference_batch();
        b.deadline = U256::from(DEADLINE + 1);
        changes.push(b);
        let mut b = reference_batch();
        b.calls[0].target = DEPOSIT_WALLET_FACTORY;
        changes.push(b);
        let mut b = reference_batch();
        b.calls[1].value = U256::from(1u64);
        changes.push(b);
        let mut b = reference_batch();
        b.calls[1].data = CALL0_DATA;
        changes.push(b);
        let mut b = reference_batch();
        b.calls.swap(0, 1);
        changes.push(b);
        let mut b = reference_batch();
        b.calls.pop();
        changes.push(b);
        for changed in &changes {
            assert_eq!(batch_digest(changed), digest_by_hand(changed), "{changed:?}");
            assert_ne!(batch_digest(changed), base, "{changed:?}");
        }
        let empty = Batch { calls: Vec::new(), ..reference_batch() };
        assert_eq!(batch_digest(&empty), digest_by_hand(&empty));
    }

    #[test]
    fn the_signature_recovers_to_the_signer_with_v_27_or_28() {
        // A throwaway key, never a fixed one.
        for _ in 0..4 {
            let signer = PrivateKeySigner::random();
            let batch = reference_batch();
            let signature = sign_batch(&signer, &batch).unwrap();
            assert_eq!(signature.recover_address_from_prehash(&DIGEST).unwrap(), signer.address());
            let bytes = signature.as_bytes();
            assert_eq!(bytes.len(), 65);
            assert!(matches!(bytes[64], 27 | 28), "v = {}", bytes[64]);
            assert_eq!(Signature::try_from(bytes.as_slice()).unwrap(), signature);
        }
    }

    // ---- Submit body ---------------------------------------------------------------------------------------------
    const SIGNER: Address = address!("0x6e0c80c90ea6c15917308F820Eac91Ce2724B5b5");
    const METADATA: &str = "Redeem resolved positions";

    fn body_batch() -> Batch {
        Batch {
            wallet: address!("0x6d8c4e9adf5748af82dabe2c6225207770d6b4fa"),
            nonce: U256::from(31u64),
            deadline: U256::from(DEADLINE),
            calls: vec![Call { target: ROUTER, value: U256::ZERO, data: CALL0_DATA }],
        }
    }

    /// r = 1, s = 2, odd y: the bytes are r ‖ s ‖ 28.
    fn fixed_signature() -> Signature {
        Signature::new(U256::from(1u64), U256::from(2u64), true)
    }

    #[test]
    fn the_submit_body_matches_the_documented_shape_byte_for_byte() {
        // Field order as in docs.polymarket.com trading/wallets-auth, "Execute Gasless Transactions"; addresses in
        // their EIP-55 form as the docs print them, numbers as decimal strings.
        let expected = concat!(
            r#"{"type":"WALLET","#,
            r#""from":"0x6e0c80c90ea6c15917308F820Eac91Ce2724B5b5","#,
            r#""to":"0x00000000000Fb5C9ADea0298D729A0CB3823Cc07","#,
            r#""nonce":"31","#,
            r#""signature":"0x"#,
            "0000000000000000000000000000000000000000000000000000000000000001",
            "0000000000000000000000000000000000000000000000000000000000000002",
            r#"1c","#,
            r#""metadata":"Redeem resolved positions","#,
            r#""depositWalletParams":{"#,
            r#""depositWallet":"0x6d8c4e9aDF5748Af82Dabe2C6225207770d6B4fa","#,
            r#""deadline":"1797400000","#,
            r#""calls":[{"target":"0x12121212006e4CD160D18e3f00711DA5c3372600","value":"0","data":"0x"#,
            "d217a3cc02fe78d67baa3ba0288f333ab8e0efaba6001e000000000000000000000000000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000989680",
            r#""}]}}"#,
        );
        let body = submit_body(SIGNER, &body_batch(), &fixed_signature(), METADATA).unwrap();
        assert_eq!(body, expected);
    }

    #[test]
    fn the_submit_body_carries_every_call_and_escapes_the_metadata() {
        let mut batch = body_batch();
        batch.calls.push(Call { target: ROUTER, value: U256::ZERO, data: CALL1_DATA });
        let metadata = "a \"quoted\"\nline";
        let body = submit_body(SIGNER, &batch, &fixed_signature(), metadata).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["metadata"], metadata);
        let calls = parsed["depositWalletParams"]["calls"].as_array().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1]["data"], CALL1_DATA.to_string());
    }

    #[test]
    fn a_full_batch_submit_body_is_byte_for_byte_the_documented_shape() {
        // 15 calls, the most a batch holds: the whole body written out by hand, so any drift in field order, number
        // or address form fails here.
        let calls: Vec<Call> = (0..15u8)
            .map(|k| {
                let mut condition = CONDITION;
                condition.0[30] = k;
                Call {
                    target: ROUTER,
                    value: U256::ZERO,
                    data: redeem_calldata(condition, k % 2, U256::from(1_000_000u64 * u64::from(k + 1))),
                }
            })
            .collect();
        let calls_json: Vec<String> = (0..15u64)
            .map(|k| {
                format!(
                    r#"{{"target":"0x12121212006e4CD160D18e3f00711DA5c3372600","value":"0","data":"0xd217a3cc02fe78d67baa3ba0288f333ab8e0efaba6001e0000000000000000000000{:02x}00{:064x}{:064x}"}}"#,
                    k,
                    k % 2,
                    1_000_000 * (k + 1)
                )
            })
            .collect();
        let expected = format!(
            concat!(
                r#"{{"type":"WALLET","#,
                r#""from":"0x6e0c80c90ea6c15917308F820Eac91Ce2724B5b5","#,
                r#""to":"0x00000000000Fb5C9ADea0298D729A0CB3823Cc07","#,
                r#""nonce":"31","#,
                r#""signature":"0x"#,
                "0000000000000000000000000000000000000000000000000000000000000001",
                "0000000000000000000000000000000000000000000000000000000000000002",
                r#"1c","#,
                r#""metadata":"Redeem resolved positions","#,
                r#""depositWalletParams":{{"#,
                r#""depositWallet":"0x6d8c4e9aDF5748Af82Dabe2C6225207770d6B4fa","#,
                r#""deadline":"1797400000","#,
                r#""calls":[{}]}}}}"#,
            ),
            calls_json.join(",")
        );
        let batch = Batch { calls, ..body_batch() };
        let body = submit_body(SIGNER, &batch, &fixed_signature(), METADATA).unwrap();
        assert_eq!(body, expected);
    }

    #[test]
    fn an_empty_batch_is_never_sent() {
        let batch = Batch { calls: Vec::new(), ..body_batch() };
        let err = submit_body(SIGNER, &batch, &fixed_signature(), METADATA).unwrap_err();
        assert!(matches!(err, RedeemError::NothingToClose), "{err:?}");
    }

    // ---- Client against a loopback relayer -----------------------------------------------------------------------
    const SECRET: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    const PASSPHRASE: &str = "1816e5ed89518467ffa78c65a2d6a62d240f6fd6d159cba7b2c4dc510800f75a";
    const KEY_ID: &str = "019894b9-cb40-79c4-b2bd-6aecb6f8c6c5";
    const TX_ID: &str = "0190b317-a1d3-7bec-9b91-eeb6dcd3a620";
    const TX_HASH: &str = "0x38cbfbeae8fffa4e2b187ee5978d3ee9cafc53af0363ed90a35b7ea9016535d8";
    /// Far longer than any relayer limit: reaching it means the call hung.
    const HUNG: Duration = Duration::from_secs(3600);

    fn creds() -> BuilderCreds {
        BuilderCreds::new(
            KEY_ID.parse().unwrap(),
            SecretString::from(SECRET.to_owned()),
            SecretString::from(PASSPHRASE.to_owned()),
        )
    }

    /// One request as the relayer saw it. Header names are lower-cased.
    #[derive(Debug, Clone)]
    struct Seen {
        method: String,
        target: String,
        headers: HashMap<String, String>,
        body: String,
    }

    impl Seen {
        fn path(&self) -> &str {
            self.target.split('?').next().unwrap()
        }

        fn header(&self, name: &str) -> &str {
            self.headers.get(name).unwrap_or_else(|| panic!("no {name} header in {self:?}"))
        }

        /// The four builder headers are there and sign exactly this request: its path without the query, its
        /// method and its body.
        fn assert_signed(&self) {
            assert_eq!(self.header("poly_builder_api_key"), KEY_ID);
            assert_eq!(self.header("poly_builder_passphrase"), PASSPHRASE);
            let timestamp = self.header("poly_builder_timestamp");
            assert!(timestamp.parse::<i64>().unwrap() > 1_700_000_000, "{timestamp}");
            let message = format!("{timestamp}{}{}{}", self.method, self.path(), self.body);
            assert_eq!(self.header("poly_builder_signature"), hmac_signature(SECRET, &message).unwrap());
        }
    }

    /// A relayer on loopback that answers every request with one status and body, and records what it saw.
    struct Mock {
        base: String,
        seen: Arc<Mutex<Vec<Seen>>>,
    }

    impl Mock {
        /// `body` may hold [`ECHO_SIGNATURE`], replaced by the request's own signature header.
        async fn start(status: u16, content_type: &'static str, body: &str) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}/", listener.local_addr().unwrap());
            let seen = Arc::new(Mutex::new(Vec::new()));
            let reply = Reply { status, content_type, body: body.to_owned() };
            let recorder = Arc::clone(&seen);
            tokio::spawn(async move {
                while let Ok((sock, _)) = listener.accept().await {
                    tokio::spawn(answer(sock, reply.clone(), Arc::clone(&recorder)));
                }
            });
            Self { base, seen }
        }

        async fn json(status: u16, body: &str) -> Self {
            Self::start(status, "application/json", body).await
        }

        fn seen(&self) -> Vec<Seen> {
            self.seen.lock().unwrap().clone()
        }

        fn only(&self) -> Seen {
            let seen = self.seen();
            assert_eq!(seen.len(), 1, "{seen:?}");
            seen[0].clone()
        }

        fn relayer(&self) -> Relayer {
            loopback(&self.base)
        }
    }

    /// Stands for the request's `POLY_BUILDER_SIGNATURE` in a mock's answer.
    const ECHO_SIGNATURE: &str = "%SIGNATURE%";

    #[derive(Clone)]
    struct Reply {
        status: u16,
        content_type: &'static str,
        body: String,
    }

    /// The production client settings, minus any proxy from the environment: loopback requests stay on loopback.
    fn loopback(base: &str) -> Relayer {
        Relayer::with_http(base, creds(), http_builder().no_proxy()).unwrap()
    }

    async fn answer(mut sock: tokio::net::TcpStream, reply: Reply, seen: Arc<Mutex<Vec<Seen>>>) {
        let mut req = Vec::new();
        let mut buf = [0u8; 4096];
        let head_end = loop {
            if let Some(i) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
            match sock.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(n) => req.extend_from_slice(&buf[..n]),
            }
        };
        let head = String::from_utf8(req[..head_end].to_vec()).unwrap();
        let mut lines = head.lines();
        let mut words = lines.next().unwrap().split_whitespace();
        let (method, target) = (words.next().unwrap().to_owned(), words.next().unwrap().to_owned());
        let headers: HashMap<String, String> = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
            .collect();
        let length = headers.get("content-length").map_or(0, |v| v.parse::<usize>().unwrap());
        while req.len() < head_end + length {
            match sock.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(n) => req.extend_from_slice(&buf[..n]),
            }
        }
        let body = String::from_utf8(req[head_end..].to_vec()).unwrap();
        let signature = headers.get("poly_builder_signature").cloned().unwrap_or_default();
        seen.lock().unwrap().push(Seen { method, target, headers, body });
        let Reply { status, content_type, body } = reply;
        let body = body.replace(ECHO_SIGNATURE, &signature);
        let reply = format!(
            "HTTP/1.1 {status} Mock\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: \
             close\r\n\r\n{body}",
            body.len()
        );
        let _ = sock.write_all(reply.as_bytes()).await;
    }

    /// A relayer on loopback that accepts connections and never answers.
    async fn silent() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock);
            }
        });
        base
    }

    #[tokio::test]
    async fn the_wallet_nonce_is_read_and_its_request_signed_without_the_query() {
        let mock = Mock::json(200, r#"{"address":"0x6e0c80c90ea6c15917308F820Eac91Ce2724B5b5","nonce":"31"}"#).await;
        assert_eq!(mock.relayer().wallet_nonce(SIGNER).await.unwrap(), U256::from(31u64));
        let seen = mock.only();
        assert_eq!(seen.method, "GET");
        assert_eq!(
            seen.target,
            "/v1/account/transactions/params?address=0x6e0c80c90ea6c15917308F820Eac91Ce2724B5b5&type=WALLET"
        );
        assert_eq!(seen.body, "");
        assert!(!seen.headers.contains_key("content-type"), "{seen:?}");
        seen.assert_signed();
    }

    #[tokio::test]
    async fn the_wallet_nonce_must_be_a_decimal_uint256() {
        let max = "115792089237316195423570985008687907853269984665640564039457584007913129639935";
        let mock = Mock::json(200, &format!(r#"{{"nonce":"{max}"}}"#)).await;
        assert_eq!(mock.relayer().wallet_nonce(SIGNER).await.unwrap(), U256::MAX);
        let too_big = "115792089237316195423570985008687907853269984665640564039457584007913129639936";
        for nonce in [r#""0x1f""#, r#""""#, r#""-1""#, r#""1.5""#, r#"" 31""#, "31", "null", &format!(r#""{too_big}""#)]
        {
            let mock = Mock::json(200, &format!(r#"{{"address":"0x00","nonce":{nonce}}}"#)).await;
            let err = mock.relayer().wallet_nonce(SIGNER).await.expect_err(nonce);
            assert!(matches!(err, RedeemError::Transport(_)), "{nonce}: {err:?}");
        }
        let mock = Mock::json(200, r#"{"address":"0x00"}"#).await;
        assert!(matches!(mock.relayer().wallet_nonce(SIGNER).await, Err(RedeemError::Transport(_))));
    }

    #[tokio::test]
    async fn submit_sends_the_exact_body_with_the_four_builder_headers() {
        let mock = Mock::json(200, &format!(r#"{{"transactionID":"{TX_ID}","state":"STATE_NEW"}}"#)).await;
        let body = submit_body(SIGNER, &body_batch(), &fixed_signature(), METADATA).unwrap();
        let reply = mock.relayer().submit(&body).await.unwrap();
        assert_eq!(reply, SubmitReply { transaction_id: TX_ID.to_owned(), state: RelayerState::New });
        let seen = mock.only();
        assert_eq!(seen.method, "POST");
        assert_eq!(seen.target, "/submit");
        assert_eq!(seen.body, body);
        assert_eq!(seen.header("content-type"), "application/json");
        seen.assert_signed();
    }

    #[tokio::test]
    async fn a_submit_reply_without_a_usable_id_or_state_is_an_error() {
        for reply in [
            r#"{"transactionID":"","state":"STATE_NEW"}"#,
            r#"{"transactionID":"../x","state":"STATE_NEW"}"#,
            r#"{"state":"STATE_NEW"}"#,
            &format!(r#"{{"transactionID":"{TX_ID}","state":"STATE_QUEUED"}}"#),
            &format!(r#"{{"transactionID":"{TX_ID}"}}"#),
            "not json",
        ] {
            let mock = Mock::json(200, reply).await;
            let err = mock.relayer().submit("{}").await.expect_err(reply);
            assert!(matches!(err, RedeemError::Transport(_)), "{reply}: {err:?}");
        }
    }

    #[tokio::test]
    async fn relayer_refusals_map_to_their_errors() {
        let mock = Mock::json(401, r#"{"error":"invalid authorization"}"#).await;
        assert!(matches!(mock.relayer().submit("{}").await, Err(RedeemError::RelayerUnauthorized)));

        let mock = Mock::json(429, r#"{"error":"quota exceeded"}"#).await;
        assert!(matches!(mock.relayer().submit("{}").await, Err(RedeemError::RelayerRateLimited)));

        let mock = Mock::json(400, r#"{"error":"batch nonce 7 does not match on-chain nonce 8"}"#).await;
        match mock.relayer().submit("{}").await {
            Err(RedeemError::RelayerRejected { status: 400, message }) => {
                assert_eq!(message, "batch nonce 7 does not match on-chain nonce 8");
            }
            other => panic!("{other:?}"),
        }

        let mock = Mock::start(404, "text/plain", "transaction not found\n").await;
        match mock.relayer().transaction(TX_ID).await {
            Err(RedeemError::RelayerRejected { status: 404, message }) => assert_eq!(message, "transaction not found"),
            other => panic!("{other:?}"),
        }

        let mock = Mock::json(401, r#"{"error":"invalid authorization"}"#).await;
        assert!(matches!(mock.relayer().wallet_nonce(SIGNER).await, Err(RedeemError::RelayerUnauthorized)));
    }

    #[tokio::test]
    async fn a_rejection_message_is_one_clean_bounded_line() {
        let long = "x".repeat(5000);
        let mock = Mock::json(400, &format!(r#"{{"error":"wallet busy\r\nforged log line {long}"}}"#)).await;
        match mock.relayer().submit("{}").await {
            Err(RedeemError::RelayerRejected { status: 400, message }) => {
                assert!(message.starts_with("wallet busy  forged log line x"), "{message}");
                assert!(!message.chars().any(char::is_control), "{message}");
                assert!(message.chars().count() <= 301, "{}", message.len());
            }
            other => panic!("{other:?}"),
        }
        let mock = Mock::json(400, "").await;
        match mock.relayer().submit("{}").await {
            Err(RedeemError::RelayerRejected { status: 400, message }) => assert!(!message.is_empty()),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn server_errors_are_transport_errors() {
        let mock = Mock::json(500, r#"{"error":"internal error"}"#).await;
        match mock.relayer().submit("{}").await {
            Err(RedeemError::Transport(text)) => {
                assert!(text.contains("500") && text.contains("internal error"), "{text}")
            }
            other => panic!("{other:?}"),
        }
        let mock = Mock::start(503, "text/html", "<html>down</html>").await;
        assert!(matches!(mock.relayer().transaction(TX_ID).await, Err(RedeemError::Transport(_))));
        // Nothing listens on a closed port.
        let closed = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}/", listener.local_addr().unwrap())
        };
        let relayer = loopback(&closed);
        assert!(matches!(relayer.wallet_nonce(SIGNER).await, Err(RedeemError::Transport(_))));
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed() {
        // Following it would send the signed builder headers to another host.
        let elsewhere = Mock::json(200, &format!(r#"{{"transactionID":"{TX_ID}","state":"STATE_NEW"}}"#)).await;
        let redirect = format!("{}submit", elsewhere.base);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let reply = format!(
                    "HTTP/1.1 307 Moved\r\nLocation: {redirect}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = sock.write_all(reply.as_bytes()).await;
            }
        });
        let relayer = loopback(&base);
        assert!(matches!(relayer.submit("{}").await, Err(RedeemError::Transport(_))));
        assert!(elsewhere.seen().is_empty());
    }

    #[tokio::test]
    async fn every_transaction_state_parses() {
        let states = [
            ("STATE_NEW", RelayerState::New),
            ("STATE_EXECUTED", RelayerState::Executed),
            ("STATE_MINED", RelayerState::Mined),
            ("STATE_CONFIRMED", RelayerState::Confirmed),
            ("STATE_INVALID", RelayerState::Invalid),
            ("STATE_FAILED", RelayerState::Failed),
        ];
        for (text, state) in states {
            let mock = Mock::json(
                200,
                &format!(
                    r#"{{"transaction_id":"{TX_ID}","transaction_hash":"{TX_HASH}","state":"{text}","error_msg":null}}"#
                ),
            )
            .await;
            let tx = mock.relayer().transaction(TX_ID).await.unwrap();
            assert_eq!(
                tx,
                RelayerTx {
                    transaction_id: TX_ID.to_owned(),
                    state,
                    tx_hash: Some(TX_HASH.parse().unwrap()),
                    error: None
                }
            );
            assert_eq!(state.to_string(), text);
            let seen = mock.only();
            assert_eq!(seen.method, "GET");
            assert_eq!(seen.target, format!("/v1/account/transactions/{TX_ID}"));
            assert!(!seen.headers.contains_key("content-type"), "{seen:?}");
            seen.assert_signed();
        }
    }

    #[tokio::test]
    async fn an_empty_hash_is_none_and_the_error_text_is_kept() {
        let mock = Mock::json(
            200,
            &format!(
                r#"{{"transaction_id":"{TX_ID}","transaction_hash":"","state":"STATE_FAILED","error_msg":"execution reverted"}}"#
            ),
        )
        .await;
        let tx = mock.relayer().transaction(TX_ID).await.unwrap();
        assert_eq!(tx.tx_hash, None);
        assert_eq!(tx.state, RelayerState::Failed);
        assert_eq!(tx.error.as_deref(), Some("execution reverted"));
        let mock =
            Mock::json(200, &format!(r#"{{"transaction_id":"{TX_ID}","transaction_hash":"","state":"STATE_NEW"}}"#))
                .await;
        assert_eq!(mock.relayer().transaction(TX_ID).await.unwrap().error, None);
    }

    #[tokio::test]
    async fn an_unknown_state_or_a_bad_transaction_reply_is_an_error() {
        for reply in [
            format!(r#"{{"transaction_id":"{TX_ID}","transaction_hash":"","state":"STATE_PENDING"}}"#),
            format!(r#"{{"transaction_id":"{TX_ID}","transaction_hash":""}}"#),
            format!(r#"{{"transaction_id":"{TX_ID}","transaction_hash":"0x1234","state":"STATE_MINED"}}"#),
            format!(r#"{{"transaction_id":"{TX_ID}","state":"STATE_MINED"}}"#),
            r#"{"transaction_id":"0190b317-0000-0000-0000-000000000000","transaction_hash":"","state":"STATE_NEW"}"#
                .to_owned(),
            format!(r#"[{{"transaction_id":"{TX_ID}","transaction_hash":"","state":"STATE_NEW"}}]"#),
        ] {
            let mock = Mock::json(200, &reply).await;
            let err = mock.relayer().transaction(TX_ID).await.expect_err(&reply);
            assert!(matches!(err, RedeemError::Transport(_)), "{reply}: {err:?}");
        }
    }

    #[tokio::test]
    async fn an_unreadable_builder_secret_stops_the_request_before_it_is_sent() {
        let mock = Mock::json(200, r#"{"nonce":"1"}"#).await;
        let creds = BuilderCreds::new(
            KEY_ID.parse().unwrap(),
            SecretString::from("not base64!".to_owned()),
            SecretString::from(PASSPHRASE.to_owned()),
        );
        let relayer = Relayer::with_http(&mock.base, creds, http_builder().no_proxy()).unwrap();
        let err = relayer.wallet_nonce(SIGNER).await.unwrap_err();
        assert!(matches!(err, RedeemError::BuilderKeyUnreadable(_)), "{err:?}");
        assert!(err.to_string().contains("the stored builder secret isn't valid base64"), "{err}");
        assert!(mock.seen().is_empty());
    }

    #[tokio::test]
    async fn an_unreadable_builder_key_stops_a_submit_before_it_is_sent() {
        let mock = Mock::json(200, &format!(r#"{{"transactionID":"{TX_ID}","state":"STATE_NEW"}}"#)).await;
        for (secret, passphrase) in [("not base64!", PASSPHRASE), (SECRET, "line\nbreak")] {
            let creds = BuilderCreds::new(
                KEY_ID.parse().unwrap(),
                SecretString::from(secret.to_owned()),
                SecretString::from(passphrase.to_owned()),
            );
            let relayer = Relayer::with_http(&mock.base, creds, http_builder().no_proxy()).unwrap();
            let err = relayer.submit("{}").await.unwrap_err();
            assert!(matches!(err, RedeemError::BuilderKeyUnreadable(_)), "{err:?}");
        }
        assert!(mock.seen().is_empty(), "nothing reached the relayer");
    }

    #[tokio::test]
    async fn a_malformed_transaction_id_is_refused_before_any_request() {
        let mock = Mock::json(200, "{}").await;
        let relayer = mock.relayer();
        for id in ["", "../submit", "a/b", "a?b=c", "a b", "%2e%2e", &"a".repeat(65)] {
            assert!(matches!(relayer.transaction(id).await, Err(RedeemError::Transport(_))), "{id}");
        }
        assert!(mock.seen().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_relayer_times_out_within_the_limit() {
        let relayer = loopback(&silent().await);
        let body = submit_body(SIGNER, &body_batch(), &fixed_signature(), METADATA).unwrap();
        let limit = REQUEST_TIMEOUT + Duration::from_millis(10);

        let start = tokio::time::Instant::now();
        let r = tokio::time::timeout(HUNG, relayer.wallet_nonce(SIGNER)).await.expect("the nonce read must end");
        assert!(matches!(r, Err(RedeemError::Timeout(_))), "{r:?}");
        assert!(start.elapsed() <= limit, "{:?}", start.elapsed());

        let start = tokio::time::Instant::now();
        let r = tokio::time::timeout(HUNG, relayer.submit(&body)).await.expect("the submit must end");
        assert!(matches!(r, Err(RedeemError::Timeout(_))), "{r:?}");
        assert!(start.elapsed() <= limit, "{:?}", start.elapsed());

        let start = tokio::time::Instant::now();
        let r = tokio::time::timeout(HUNG, relayer.transaction(TX_ID)).await.expect("the status read must end");
        assert!(matches!(r, Err(RedeemError::Timeout(_))), "{r:?}");
        assert!(start.elapsed() <= limit, "{:?}", start.elapsed());
    }

    #[tokio::test]
    async fn debug_output_and_errors_never_show_the_secret_or_passphrase() {
        let relayer = Relayer::new(RELAYER_URL, creds()).unwrap();
        let shown = format!("{relayer:?} {relayer:#?}");
        assert!(shown.contains(KEY_ID), "{shown}");
        assert!(!shown.contains(SECRET) && !shown.contains(PASSPHRASE), "{shown}");
        let mock = Mock::json(400, r#"{"error":"bad request"}"#).await;
        let err = mock.relayer().submit("{}").await.unwrap_err();
        let shown = format!("{err} {err:?}");
        assert!(!shown.contains(SECRET) && !shown.contains(PASSPHRASE), "{shown}");
    }

    // ---- Proxy endpoints -----------------------------------------------------------------------------------------

    fn public(base: &str) -> PublicRelayer {
        PublicRelayer::with_http(base, http_builder().no_proxy()).unwrap()
    }

    /// relayer-openapi.yaml's `RelayPayloadResponse` example.
    const RELAY_PAYLOAD: &str = r#"{"address":"0x4da9395388791c22684e03779c3de10934eb9cfb","nonce":"31"}"#;

    #[tokio::test]
    async fn the_relay_payload_is_asked_for_the_signer_without_builder_headers() {
        let mock = Mock::json(200, RELAY_PAYLOAD).await;
        let payload = public(&mock.base).relay_payload(SIGNER).await.unwrap();
        assert_eq!(
            payload,
            RelayPayload { relay: address!("0x4da9395388791c22684e03779c3de10934eb9cfb"), nonce: U256::from(31u8) }
        );
        let seen = mock.only();
        assert_eq!(seen.method, "GET");
        assert_eq!(seen.target, "/relay-payload?address=0x6e0c80c90ea6c15917308F820Eac91Ce2724B5b5&type=PROXY");
        assert_unsigned(&seen);
        // An EIP-55 address reads too.
        let checksummed = r#"{"address":"0x4Da9395388791C22684e03779C3DE10934Eb9CFB","nonce":"0"}"#;
        assert_eq!(
            address!("0x4da9395388791c22684e03779c3de10934eb9cfb").to_checksum(None),
            "0x4Da9395388791C22684e03779C3DE10934Eb9CFB"
        );
        let mock = Mock::json(200, checksummed).await;
        assert_eq!(public(&mock.base).relay_payload(SIGNER).await.unwrap().nonce, U256::ZERO);
    }

    #[tokio::test]
    async fn the_relay_payload_must_be_one_relay_address_and_a_decimal_nonce() {
        let relay = r#""0x4da9395388791c22684e03779c3de10934eb9cfb""#;
        let mut replies: Vec<String> = Vec::new();
        for nonce in [r#""0x1f""#, r#""""#, r#""-1""#, r#""1.5""#, "31", "null"] {
            replies.push(format!(r#"{{"address":{relay},"nonce":{nonce}}}"#));
        }
        for address in [
            r#""""#,
            r#""0x""#,
            r#""0x4da9395388791c22684e03779c3de10934eb9cf""#,
            r#""0x4da9395388791c22684e03779c3de10934eb9cfb00""#,
            r#""4da9395388791c22684e03779c3de10934eb9cfb""#,
            r#""0x4da9395388791c22684e03779c3de10934eb9cfg""#,
            r#""0x0000000000000000000000000000000000000000""#,
            r#""0x4DA9395388791c22684e03779c3de10934eb9cfb""#,
            "42",
            "null",
        ] {
            replies.push(format!(r#"{{"address":{address},"nonce":"31"}}"#));
        }
        replies.extend(
            [
                r#"{"nonce":"31"}"#,
                &format!(r#"{{"address":{relay}}}"#),
                &format!(r#"[{{"address":{relay},"nonce":"31"}}]"#),
                &format!(r#"[{relay},"31"]"#),
                &format!(r#"{{"address":{relay},"nonce":"31","error":"try later"}}"#),
                "null",
            ]
            .map(str::to_owned),
        );
        for reply in replies {
            let mock = Mock::json(200, &reply).await;
            let err = public(&mock.base).relay_payload(SIGNER).await.expect_err(&reply);
            assert!(matches!(err, RedeemError::Transport(_)), "{reply}: {err:?}");
        }
        let mock = Mock::json(400, r#"{"error":"invalid address"}"#).await;
        let err = public(&mock.base).relay_payload(SIGNER).await.unwrap_err();
        assert!(
            matches!(&err, RedeemError::RelayerRejected { status: 400, message } if message == "invalid address"),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn a_proxy_transaction_s_status_is_read_like_a_safe_s() {
        let reply = safe_transaction_reply("STATE_CONFIRMED", TX_HASH).replace(r#""type":"SAFE""#, r#""type":"PROXY""#);
        assert!(reply.contains(r#""type":"PROXY""#));
        let mock = Mock::json(200, &reply).await;
        let tx = mock.relayer().safe_transaction(TX_ID).await.unwrap();
        assert_eq!((tx.state, tx.tx_hash), (RelayerState::Confirmed, Some(TX_HASH.parse().unwrap())));
        assert_unsigned(&mock.only());
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_relayer_times_out_the_relay_payload_within_the_limit() {
        let relayer = public(&silent().await);
        let start = tokio::time::Instant::now();
        let r = tokio::time::timeout(HUNG, relayer.relay_payload(SIGNER)).await.expect("the read must end");
        assert!(matches!(r, Err(RedeemError::Timeout(_))), "{r:?}");
        assert!(start.elapsed() <= REQUEST_TIMEOUT + Duration::from_millis(10), "{:?}", start.elapsed());
    }

    // ---- Safe endpoints ------------------------------------------------------------------------------------------

    /// No builder header: Polymarket's clients send these reads without them.
    fn assert_unsigned(seen: &Seen) {
        let builder: Vec<&String> = seen.headers.keys().filter(|name| name.starts_with("poly_builder")).collect();
        assert!(builder.is_empty(), "{seen:?}");
        assert_eq!(seen.body, "");
        assert!(!seen.headers.contains_key("content-type"), "{seen:?}");
    }

    /// relayer-openapi.yaml's `GET /transaction` example for `TX_ID`, in `state` with `hash`.
    fn safe_transaction_reply(state: &str, hash: &str) -> String {
        format!(
            r#"[{{"transactionID":"{TX_ID}","transactionHash":"{hash}","from":"0x6e0c80c90ea6c15917308f820eac91ce2724b5b5","to":"0x2791bca1f2de4661ed88a30c99a7a9449aa84174","proxyAddress":"0x6d8c4e9adf5748af82dabe2c6225207770d6b4fa","data":"0x","nonce":"60","value":"","signature":"0x01","state":"{state}","type":"SAFE","owner":"0x6e0c80c90ea6c15917308f820eac91ce2724b5b5","metadata":"","createdAt":"2024-07-14T21:13:08.819782Z","updatedAt":"2024-07-14T21:13:46.576639Z"}}]"#
        )
    }

    #[tokio::test]
    async fn the_safe_nonce_is_asked_for_the_signer_without_builder_headers() {
        let mock = Mock::json(200, r#"{"nonce":"31"}"#).await;
        assert_eq!(mock.relayer().safe_nonce(SIGNER).await.unwrap(), U256::from(31u64));
        let seen = mock.only();
        assert_eq!(seen.method, "GET");
        assert_eq!(seen.target, "/nonce?address=0x6e0c80c90ea6c15917308F820Eac91Ce2724B5b5&type=SAFE");
        assert_unsigned(&seen);
    }

    #[tokio::test]
    async fn the_safe_nonce_must_be_a_decimal_uint256() {
        for nonce in [r#""0x1f""#, r#""""#, r#""-1""#, r#""1.5""#, "31", "null"] {
            let mock = Mock::json(200, &format!(r#"{{"nonce":{nonce}}}"#)).await;
            let err = mock.relayer().safe_nonce(SIGNER).await.expect_err(nonce);
            assert!(matches!(err, RedeemError::Transport(_)), "{nonce}: {err:?}");
        }
        let mock = Mock::json(200, "{}").await;
        assert!(matches!(mock.relayer().safe_nonce(SIGNER).await, Err(RedeemError::Transport(_))));
        let mock = Mock::json(400, r#"{"error":"invalid address"}"#).await;
        let err = mock.relayer().safe_nonce(SIGNER).await.unwrap_err();
        assert!(
            matches!(&err, RedeemError::RelayerRejected { status: 400, message } if message == "invalid address"),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn a_safe_transaction_is_the_one_element_of_its_array() {
        let states = [
            ("STATE_NEW", RelayerState::New),
            ("STATE_EXECUTED", RelayerState::Executed),
            ("STATE_MINED", RelayerState::Mined),
            ("STATE_CONFIRMED", RelayerState::Confirmed),
            ("STATE_INVALID", RelayerState::Invalid),
            ("STATE_FAILED", RelayerState::Failed),
        ];
        for (text, state) in states {
            let mock = Mock::json(200, &safe_transaction_reply(text, TX_HASH)).await;
            let tx = mock.relayer().safe_transaction(TX_ID).await.unwrap();
            assert_eq!(
                tx,
                RelayerTx {
                    transaction_id: TX_ID.to_owned(),
                    state,
                    tx_hash: Some(TX_HASH.parse().unwrap()),
                    error: None
                }
            );
            let seen = mock.only();
            assert_eq!(seen.method, "GET");
            assert_eq!(seen.target, format!("/transaction?id={TX_ID}"));
            assert_unsigned(&seen);
        }
        let mock = Mock::json(200, &safe_transaction_reply("STATE_NEW", "")).await;
        assert_eq!(mock.relayer().safe_transaction(TX_ID).await.unwrap().tx_hash, None);
        let bare = format!(r#"[{{"transactionID":"{TX_ID}","state":"STATE_NEW"}}]"#);
        let mock = Mock::json(200, &bare).await;
        assert_eq!(mock.relayer().safe_transaction(TX_ID).await.unwrap().tx_hash, None);
    }

    #[tokio::test]
    async fn a_safe_transaction_reply_must_hold_exactly_that_transaction() {
        let one = safe_transaction_reply("STATE_MINED", TX_HASH);
        let inner = one.trim_start_matches('[').trim_end_matches(']').to_owned();
        for reply in [
            "[]".to_owned(),
            format!("[{inner},{inner}]"),
            inner.clone(),
            one.replace(TX_ID, "0190b317-0000-0000-0000-000000000000"),
            safe_transaction_reply("STATE_PENDING", TX_HASH),
            safe_transaction_reply("STATE_MINED", "0x1234"),
            format!(r#"[{{"transactionID":"{TX_ID}","transactionHash":""}}]"#),
            format!(r#"[{{"transaction_id":"{TX_ID}","transaction_hash":"","state":"STATE_NEW"}}]"#),
            "null".to_owned(),
        ] {
            let mock = Mock::json(200, &reply).await;
            let err = mock.relayer().safe_transaction(TX_ID).await.expect_err(&reply);
            assert!(matches!(err, RedeemError::Transport(_)), "{reply}: {err:?}");
        }
        let mock = Mock::json(404, r#"{"error":"transaction not found"}"#).await;
        let err = mock.relayer().safe_transaction(TX_ID).await.unwrap_err();
        assert!(matches!(err, RedeemError::RelayerRejected { status: 404, .. }), "{err:?}");
    }

    #[tokio::test]
    async fn a_safe_nonce_reply_is_read_only_from_a_json_object_without_an_error() {
        for reply in [r#"["31"]"#, r#"[{"nonce":"31"}]"#, r#""31""#, r#"{"nonce":"31","error":"try later"}"#] {
            let mock = Mock::json(200, reply).await;
            let err = mock.relayer().safe_nonce(SIGNER).await.expect_err(reply);
            assert!(matches!(err, RedeemError::Transport(_)), "{reply}: {err:?}");
        }
    }

    #[tokio::test]
    async fn a_safe_transaction_reply_is_read_only_from_json_objects_without_an_error() {
        for reply in [
            format!(r#"[["{TX_ID}","{TX_HASH}","STATE_CONFIRMED"]]"#),
            format!(r#"[["{TX_ID}",null,"STATE_NEW"]]"#),
            format!(r#"{{"error":"busy","results":[{{"transactionID":"{TX_ID}","state":"STATE_NEW"}}]}}"#),
            format!(r#"[{{"transactionID":"{TX_ID}","state":"STATE_NEW","error":"busy"}}]"#),
            format!(
                r#"[{{"transactionID":"{TX_ID}","transactionHash":"{TX_HASH}","state":"STATE_MINED","error":null}}]"#
            ),
        ] {
            let mock = Mock::json(200, &reply).await;
            let err = mock.relayer().safe_transaction(TX_ID).await.expect_err(&reply);
            assert!(matches!(err, RedeemError::Transport(_)), "{reply}: {err:?}");
        }
    }

    #[tokio::test]
    async fn a_safe_transaction_s_state_must_be_text() {
        for state in [r#"{"STATE_FAILED":null}"#, r#"["STATE_FAILED"]"#, "7", "null", r#""STATE_failed""#] {
            let reply = format!(r#"[{{"transactionID":"{TX_ID}","state":{state}}}]"#);
            let mock = Mock::json(200, &reply).await;
            let err = mock.relayer().safe_transaction(TX_ID).await.expect_err(&reply);
            assert!(matches!(err, RedeemError::Transport(_)), "{reply}: {err:?}");
        }
    }

    #[tokio::test]
    async fn a_mined_or_confirmed_safe_transaction_must_name_its_transaction() {
        let zero = format!("0x{}", "0".repeat(64));
        let unprefixed = TX_HASH.trim_start_matches("0x");
        for state in ["STATE_MINED", "STATE_CONFIRMED"] {
            let bare = format!(r#"[{{"transactionID":"{TX_ID}","state":"{state}"}}]"#);
            let null = format!(r#"[{{"transactionID":"{TX_ID}","transactionHash":null,"state":"{state}"}}]"#);
            for reply in [
                safe_transaction_reply(state, ""),
                safe_transaction_reply(state, &zero),
                safe_transaction_reply(state, unprefixed),
                safe_transaction_reply(state, &format!("{TX_HASH}00")),
                bare,
                null,
            ] {
                let mock = Mock::json(200, &reply).await;
                let err = mock.relayer().safe_transaction(TX_ID).await.expect_err(&reply);
                assert!(matches!(err, RedeemError::Transport(_)), "{reply}: {err:?}");
            }
        }
        for state in ["STATE_NEW", "STATE_EXECUTED", "STATE_INVALID", "STATE_FAILED"] {
            let mock = Mock::json(200, &safe_transaction_reply(state, "")).await;
            assert_eq!(mock.relayer().safe_transaction(TX_ID).await.unwrap().tx_hash, None, "{state}");
        }
    }

    #[tokio::test]
    async fn a_malformed_safe_transaction_id_is_refused_before_any_request() {
        let mock = Mock::json(200, "[]").await;
        let relayer = mock.relayer();
        for id in ["", "../submit", "a/b", "a?b=c", "a&id=b", "a b", "%2e%2e", &"a".repeat(65)] {
            assert!(matches!(relayer.safe_transaction(id).await, Err(RedeemError::Transport(_))), "{id}");
        }
        assert!(mock.seen().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_relayer_times_out_the_safe_reads_within_the_limit() {
        let relayer = loopback(&silent().await);
        let limit = REQUEST_TIMEOUT + Duration::from_millis(10);

        let start = tokio::time::Instant::now();
        let r = tokio::time::timeout(HUNG, relayer.safe_nonce(SIGNER)).await.expect("the nonce read must end");
        assert!(matches!(r, Err(RedeemError::Timeout(_))), "{r:?}");
        assert!(start.elapsed() <= limit, "{:?}", start.elapsed());

        let start = tokio::time::Instant::now();
        let r = tokio::time::timeout(HUNG, relayer.safe_transaction(TX_ID)).await.expect("the status read must end");
        assert!(matches!(r, Err(RedeemError::Timeout(_))), "{r:?}");
        assert!(start.elapsed() <= limit, "{:?}", start.elapsed());
    }

    #[tokio::test]
    async fn a_safe_submit_goes_to_the_same_signed_submit() {
        use crate::redeem::safe;
        let mock = Mock::json(200, &format!(r#"{{"transactionID":"{TX_ID}","state":"STATE_NEW"}}"#)).await;
        let calls = vec![Call { target: ROUTER, value: U256::ZERO, data: CALL0_DATA }; 2];
        let tx = safe::safe_tx(&calls, U256::from(31u64)).unwrap();
        let body = safe::submit_body(SIGNER, WALLET, &tx, &[7u8; 65], METADATA).unwrap();
        mock.relayer().submit(&body).await.unwrap();
        let seen = mock.only();
        assert_eq!(
            (seen.method.as_str(), seen.target.as_str(), seen.body.as_str()),
            ("POST", "/submit", body.as_str())
        );
        seen.assert_signed();
    }

    #[test]
    fn a_relayer_url_must_parse() {
        assert!(matches!(Relayer::new("not a url", creds()), Err(RedeemError::Transport(_))));
        assert!(Relayer::new(RELAYER_URL, creds()).is_ok());
    }

    /// A plain-text HTTP/2 server on loopback that refuses every request with RST_STREAM(REFUSED_STREAM), the
    /// protocol-level refusal reqwest resends by default, and counts the requests (HEADERS frames) it got.
    async fn refusing_h2() -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&requests);
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                tokio::spawn(refuse_streams(sock, Arc::clone(&counter)));
            }
        });
        (base, requests)
    }

    async fn refuse_streams(mut sock: tokio::net::TcpStream, requests: Arc<AtomicUsize>) {
        // RFC 9113: frame types, the ACK flag and the REFUSED_STREAM error code.
        const HEADERS: u8 = 0x1;
        const RST_STREAM: u8 = 0x3;
        const SETTINGS: u8 = 0x4;
        const PING: u8 = 0x6;
        const ACK: u8 = 0x1;
        const REFUSED_STREAM: u32 = 0x7;
        fn frame(kind: u8, flags: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
            let [_, a, b, c] = u32::try_from(payload.len()).unwrap().to_be_bytes();
            let mut out = vec![a, b, c, kind, flags];
            out.extend_from_slice(&stream.to_be_bytes());
            out.extend_from_slice(payload);
            out
        }
        let mut preface = [0u8; 24];
        if sock.read_exact(&mut preface).await.is_err() {
            return;
        }
        assert_eq!(&preface, b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
        if sock.write_all(&frame(SETTINGS, 0, 0, &[])).await.is_err() {
            return;
        }
        loop {
            let mut head = [0u8; 9];
            if sock.read_exact(&mut head).await.is_err() {
                return;
            }
            let [l0, l1, l2, kind, flags, s0, s1, s2, s3] = head;
            let length = usize::try_from(u32::from_be_bytes([0, l0, l1, l2])).unwrap();
            let stream = u32::from_be_bytes([s0, s1, s2, s3]) & 0x7fff_ffff;
            let mut payload = vec![0u8; length];
            if sock.read_exact(&mut payload).await.is_err() {
                return;
            }
            let reply = match kind {
                SETTINGS if flags & ACK == 0 => frame(SETTINGS, ACK, 0, &[]),
                PING if flags & ACK == 0 => frame(PING, ACK, 0, &payload),
                HEADERS => {
                    requests.fetch_add(1, Ordering::SeqCst);
                    frame(RST_STREAM, 0, stream, &REFUSED_STREAM.to_be_bytes())
                }
                _ => continue,
            };
            if sock.write_all(&reply).await.is_err() {
                return;
            }
        }
    }

    #[tokio::test]
    async fn a_request_refused_at_the_protocol_level_is_sent_once() {
        let (base, requests) = refusing_h2().await;
        let relayer = Relayer::with_http(&base, creds(), http_builder().no_proxy().http2_prior_knowledge()).unwrap();
        let body = submit_body(SIGNER, &body_batch(), &fixed_signature(), METADATA).unwrap();
        let r = tokio::time::timeout(HUNG, relayer.submit(&body)).await.expect("the submit must end");
        assert!(matches!(r, Err(RedeemError::Transport(_))), "{r:?}");
        assert_eq!(requests.load(Ordering::SeqCst), 1, "the signed batch went out more than once");
    }

    #[tokio::test]
    async fn echoed_credentials_never_reach_an_error() {
        let echo = format!("{PASSPHRASE} {SECRET} {ECHO_SIGNATURE}");
        let hidden = |shown: &str, mock: &Mock| {
            let signature = mock.only().header("poly_builder_signature").to_owned();
            assert!(!shown.contains(PASSPHRASE) && !shown.contains(SECRET), "{shown}");
            assert!(!shown.contains(&signature), "{shown}");
            assert!(shown.contains("[redacted] [redacted] [redacted]"), "{shown}");
        };

        let mock = Mock::json(400, &format!(r#"{{"error":"bad headers {echo}"}}"#)).await;
        let err = mock.relayer().submit("{}").await.unwrap_err();
        assert!(matches!(err, RedeemError::RelayerRejected { status: 400, .. }), "{err:?}");
        hidden(&format!("{err} {err:?}"), &mock);

        let mock = Mock::start(502, "text/plain", &format!("upstream saw {echo}")).await;
        let err = mock.relayer().wallet_nonce(SIGNER).await.unwrap_err();
        assert!(matches!(err, RedeemError::Transport(_)), "{err:?}");
        hidden(&format!("{err} {err:?}"), &mock);

        // A decode error quotes the unknown state.
        let mock = Mock::json(200, &format!(r#"{{"transactionID":"{TX_ID}","state":"{echo}"}}"#)).await;
        let err = mock.relayer().submit("{}").await.unwrap_err();
        assert!(matches!(err, RedeemError::Transport(_)), "{err:?}");
        hidden(&format!("{err} {err:?}"), &mock);

        let mock = Mock::json(
            200,
            &format!(
                r#"{{"transaction_id":"{TX_ID}","transaction_hash":"","state":"STATE_FAILED","error_msg":"{echo}"}}"#
            ),
        )
        .await;
        let tx = mock.relayer().transaction(TX_ID).await.unwrap();
        hidden(&format!("{tx:?}"), &mock);
    }

    #[tokio::test]
    async fn a_cut_never_leaves_part_of_a_secret() {
        // Redacted first, then cut: the passphrase sits right where the 300-character cut falls.
        let mock = Mock::json(400, &format!(r#"{{"error":"{}{PASSPHRASE}"}}"#, "x".repeat(290))).await;
        match mock.relayer().submit("{}").await {
            Err(RedeemError::RelayerRejected { status: 400, message }) => {
                assert!(!message.contains(&PASSPHRASE[..8]), "{message}");
                assert!(message.ends_with("[redacted]"), "{message}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn an_oversized_answer_is_not_read_whole() {
        /// A submit reply padded to exactly `size` bytes.
        fn reply_of(size: usize) -> String {
            let head = format!(r#"{{"transactionID":"{TX_ID}","state":"STATE_NEW","pad":""#);
            let reply = format!("{head}{}\"}}", "x".repeat(size - head.len() - 2));
            assert_eq!(reply.len(), size);
            reply
        }
        let mock = Mock::json(200, &reply_of(64 * 1024)).await;
        assert!(mock.relayer().submit("{}").await.is_ok(), "64 KiB is read");

        let mock = Mock::json(200, &reply_of(64 * 1024 + 1)).await;
        match mock.relayer().submit("{}").await {
            Err(RedeemError::Transport(text)) => assert!(text.contains("over 64 KiB"), "{text}"),
            other => panic!("{other:?}"),
        }

        let pad = "x".repeat(70 * 1024);
        let mock = Mock::json(400, &format!(r#"{{"error":"{pad}"}}"#)).await;
        match mock.relayer().submit("{}").await {
            Err(RedeemError::RelayerRejected { status: 400, message }) => {
                assert!(message.contains("over 64 KiB"), "{message}");
            }
            other => panic!("{other:?}"),
        }
        let mock = Mock::json(401, &pad).await;
        assert!(matches!(mock.relayer().submit("{}").await, Err(RedeemError::RelayerUnauthorized)));
    }
}

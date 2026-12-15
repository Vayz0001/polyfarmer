//! The Deposit Wallet `Batch` (EIP-712) and a small client for Polymarket's gasless relayer.
//!
//! The relayer is the only way to run calls from a Deposit Wallet: it hands the signed batch to the wallet factory,
//! which calls `wallet.execute(batch, signature)`. The wallet checks a plain ECDSA signature by its `owner()` over the
//! batch's EIP-712 digest (WalletLib.sol), so the types and the domain here must match the contract's byte for byte.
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
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::builder_auth::{builder_headers, BuilderCreds};
use super::{RedeemError, DEPOSIT_WALLET_FACTORY, POLYGON_CHAIN_ID};

/// Polymarket's relayer.
pub const RELAYER_URL: &str = "https://relayer-v2.polymarket.com";
/// Each relayer request, from connect to the last byte of the answer.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// The most characters kept of a text the relayer sends back.
const REMOTE_TEXT_MAX_CHARS: usize = 300;
/// Relayer transaction ids are UUIDs; this bounds anything else.
const TRANSACTION_ID_MAX_LEN: usize = 64;

const NONCE_PATH: &str = "/v1/account/transactions/params";
const SUBMIT_PATH: &str = "/submit";
const TRANSACTION_PATH: &str = "/v1/account/transactions/";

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
        let base = Url::parse(base).map_err(|e| RedeemError::Transport(format!("bad relayer address: {e}")))?;
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| RedeemError::Transport(format!("HTTP client unavailable: {e}")))?;
        Ok(Self { http, base, creds })
    }

    /// The Deposit Wallet nonce the relayer expects next from `signer` (`GET /v1/account/transactions/params`).
    pub async fn wallet_nonce(&self, signer: Address) -> Result<U256, RedeemError> {
        const WHAT: &str = "the relayer's wallet nonce";
        let mut url = self.url(NONCE_PATH)?;
        url.query_pairs_mut().append_pair("address", &signer.to_checksum(None)).append_pair("type", "WALLET");
        let reply: NonceReply = self.send(WHAT, Method::GET, url, None).await?;
        parse_decimal_u256(&reply.nonce).ok_or_else(|| bad_reply(WHAT, "not a decimal number"))
    }

    /// Sends a body made by [`submit_body`], exactly as given (`POST /submit`). Never retried. Any error other than
    /// a refusal (401, 429, other 4xx) leaves open whether the relayer took the batch.
    pub async fn submit(&self, body: &str) -> Result<SubmitReply, RedeemError> {
        const WHAT: &str = "the relayer's answer to the batch";
        let url = self.url(SUBMIT_PATH)?;
        let reply: SubmitWire = self.send(WHAT, Method::POST, url, Some(body)).await?;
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
        let reply: TransactionWire = self.send(WHAT, Method::GET, url, None).await?;
        if reply.transaction_id != id {
            return Err(bad_reply(WHAT, "another transaction"));
        }
        let tx_hash = match reply.transaction_hash.as_str() {
            "" => None,
            hash => Some(hash.parse::<B256>().map_err(|_| bad_reply(WHAT, "a malformed transaction hash"))?),
        };
        let error = reply.error_msg.map(|text| one_line(&text)).filter(|text| !text.is_empty());
        Ok(RelayerTx { transaction_id: reply.transaction_id, state: reply.state, tx_hash, error })
    }

    fn url(&self, path: &str) -> Result<Url, RedeemError> {
        self.base.join(path).map_err(|e| RedeemError::Transport(format!("bad relayer address: {e}")))
    }

    /// One signed request, time-limited from connect to the last byte, and its 2xx answer decoded. The builder
    /// headers sign the path actually requested and, for a POST, the exact body sent.
    async fn send<T: DeserializeOwned>(
        &self,
        what: &'static str,
        method: Method,
        url: Url,
        body: Option<&str>,
    ) -> Result<T, RedeemError> {
        let timestamp = chrono::Utc::now().timestamp();
        let headers = builder_headers(&self.creds, timestamp, method.as_str(), url.path(), body)?;
        let mut request = self.http.request(method, url).headers(headers);
        if let Some(body) = body {
            request = request.header(CONTENT_TYPE, "application/json").body(body.to_owned());
        }
        let exchange = async {
            let response = request.send().await?;
            let status = response.status();
            Ok::<_, reqwest::Error>((status, response.bytes().await?))
        };
        let (status, answer) = tokio::time::timeout(REQUEST_TIMEOUT, exchange)
            .await
            .map_err(|_| RedeemError::Timeout(what))?
            .map_err(|e| transport_error(what, &e))?;
        check_status(status, &answer)?;
        serde_json::from_slice(&answer).map_err(|e| bad_reply(what, &e.to_string()))
    }
}

/// 2xx passes. 401 is a revoked or invalid builder key, 429 the relayer's quota, any other 4xx a refusal with the
/// relayer's text (e.g. "batch nonce 7 does not match on-chain nonce 8"). Anything else is an outage.
fn check_status(status: StatusCode, answer: &[u8]) -> Result<(), RedeemError> {
    match status.as_u16() {
        200..=299 => Ok(()),
        401 => Err(RedeemError::RelayerUnauthorized),
        429 => Err(RedeemError::RelayerRateLimited),
        code @ 400..=499 => Err(RedeemError::RelayerRejected { status: code, message: reason(answer) }),
        code => Err(RedeemError::Transport(format!("the relayer answered {code}: {}", reason(answer)))),
    }
}

/// The relayer's `{"error": …}` text, else the whole answer, as one bounded line.
fn reason(answer: &[u8]) -> String {
    #[derive(Deserialize)]
    struct ErrorBody {
        error: String,
    }
    let text = match serde_json::from_slice::<ErrorBody>(answer) {
        Ok(body) => one_line(&body.error),
        Err(_) => one_line(&String::from_utf8_lossy(answer)),
    };
    if text.is_empty() {
        "no reason given".to_owned()
    } else {
        text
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

fn bad_reply(what: &str, detail: &str) -> RedeemError {
    RedeemError::Transport(format!("{what} couldn't be read: {}", one_line(detail)))
}

fn transport_error(what: &'static str, error: &reqwest::Error) -> RedeemError {
    if error.is_timeout() {
        return RedeemError::Timeout(what);
    }
    // reqwest's own text is only the top of the chain ("error sending request"); the cause is further down.
    let chain: Vec<String> =
        std::iter::successors(Some(error as &dyn std::error::Error), |e| e.source()).map(ToString::to_string).collect();
    RedeemError::Transport(format!("{what}: {}", chain.join(": ")))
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
        async fn start(status: u16, content_type: &'static str, body: &str) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}/", listener.local_addr().unwrap());
            let seen = Arc::new(Mutex::new(Vec::new()));
            let reply = format!(
                "HTTP/1.1 {status} Mock\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: \
                 close\r\n\r\n{body}",
                body.len()
            );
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
            Relayer::new(&self.base, creds()).unwrap()
        }
    }

    async fn answer(mut sock: tokio::net::TcpStream, reply: String, seen: Arc<Mutex<Vec<Seen>>>) {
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
        seen.lock().unwrap().push(Seen { method, target, headers, body });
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
        let relayer = Relayer::new(&closed, creds()).unwrap();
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
        let relayer = Relayer::new(&base, creds()).unwrap();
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
        let relayer = Relayer::new(&silent().await, creds()).unwrap();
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

    #[test]
    fn a_relayer_url_must_parse() {
        assert!(matches!(Relayer::new("not a url", creds()), Err(RedeemError::Transport(_))));
        assert!(Relayer::new(RELAYER_URL, creds()).is_ok());
    }
}

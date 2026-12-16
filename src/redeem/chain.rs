//! Read-only Polygon calls for a close-out: the wallet's state (a Deposit Wallet's or a Safe's), position balances,
//! payout previews, the Router approval, a simulation of each planned `Router.redeem`, the hash a Safe gives a
//! transaction, a Proxy wallet's code, the relay hub's nonce and check of a signed request, a Proxy batch's test run
//! and gas estimate, and sent transactions and their receipts.
//!
//! Every read is a public `eth_call` (or a transaction or receipt lookup) through [`wallet_detect`]: the configured RPC first, then
//! the public fallbacks, each request limited to 4 s. Nothing here signs or sends a transaction. The caller bounds the
//! whole set of reads.

use std::collections::HashMap;
use std::future::Future;

use alloy::primitives::{Address, Bytes, B256, U256};
use alloy::sol_types::SolCall;
use futures_util::stream::{self, StreamExt, TryStreamExt};

use super::plan::{PlannedCall, PositionId, Simulation};
use super::proxy::{self, RelayRequest, PROXY_FACTORY, RELAY_HUB};
use super::safe::{SafeTx, GUARD_STORAGE_SLOT};
use super::{RedeemError, POSITION_MANAGER, ROUTER};
use crate::wallet_detect::{self, CallOutcome, GasOutcome};
pub use crate::wallet_detect::{Receipt, ReceiptLog, ReceiptStatus, SentTx};

alloy::sol! {
    interface IDepositWallet {
        function owner() external view returns (address);
        /// When the wallet was paused (Unix seconds), 0 if it isn't.
        function paused() external view returns (uint256);
        function nonce() external view returns (uint256);
    }

    /// GnosisSafe.sol v1.3.0: the views a close-out reads.
    interface IGnosisSafe {
        function VERSION() external view returns (string);
        function getOwners() external view returns (address[]);
        function getThreshold() external view returns (uint256);
        function nonce() external view returns (uint256);
        /// StorageAccessible: `length` words of storage from slot `offset`.
        function getStorageAt(uint256 offset, uint256 length) external view returns (bytes);
        function getTransactionHash(
            address to,
            uint256 value,
            bytes data,
            uint8 operation,
            uint256 safeTxGas,
            uint256 baseGas,
            uint256 gasPrice,
            address gasToken,
            address refundReceiver,
            uint256 _nonce
        ) external view returns (bytes32);
    }

    /// GSN v1 RelayHub.sol: the views a Proxy close-out reads.
    interface IRelayHub {
        /// The nonce the next relayed request from `from` must carry.
        function getNonce(address from) external view returns (uint256);
        /// 0 when the hub would relay the request now: the signature recovers to `from` over the request's hash,
        /// `nonce` is the hub's for `from`, and `to` accepts the call. Otherwise its PreconditionCheck (1 wrong
        /// signature, 2 wrong nonce, 3 the recipient reverted, 4 an invalid recipient answer) or the recipient's own
        /// code above 10.
        function canRelay(
            address relay,
            address from,
            address to,
            bytes encodedFunction,
            uint256 transactionFee,
            uint256 gasPrice,
            uint256 gasLimit,
            uint256 nonce,
            bytes signature,
            bytes approvalData
        ) external view returns (uint256 status, bytes recipientContext);
    }

    interface IPositionManager {
        function balanceOfBatch(address[] accounts, uint256[] ids) external view returns (uint256[]);
        function getPayout(uint256 positionId, uint256 amount) external view returns (uint256);
        function isApprovedForAll(address account, address operator) external view returns (bool);
    }
}

/// Position ids per `balanceOfBatch` request.
const BALANCE_CHUNK: usize = 50;
/// Requests in flight at once per read. A burst of 150 at a public RPC gets rate-limited, and every rate-limited
/// request then moves on to the next fallback, so the whole list would be burned in one dry run.
const MAX_IN_FLIGHT: usize = 8;

/// The Deposit Wallet's own view of itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalletState {
    pub owner: Address,
    /// `paused()` is non-zero (it holds the pause time).
    pub paused: bool,
    /// The next relayer batch must carry exactly this nonce.
    pub nonce: U256,
}

/// A Safe's own view of who may act for it and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafeState {
    pub owners: Vec<Address>,
    /// Owner signatures a transaction needs.
    pub threshold: U256,
    /// The transaction guard; zero when none is set.
    pub guard: Address,
    /// The next transaction must carry exactly this nonce.
    pub nonce: U256,
}

/// One `eth_call`: the Polygon RPC list in production, a fake in tests.
trait EthCall: Sync {
    fn eth_call(
        &self,
        from: Option<Address>,
        to: Address,
        data: Vec<u8>,
    ) -> impl Future<Output = eyre::Result<CallOutcome>> + Send;
}

/// The configured RPC (if any), then the public fallbacks.
struct Polygon<'a>(Option<&'a str>);

impl EthCall for Polygon<'_> {
    fn eth_call(
        &self,
        from: Option<Address>,
        to: Address,
        data: Vec<u8>,
    ) -> impl Future<Output = eyre::Result<CallOutcome>> + Send {
        let configured = self.0;
        async move { wallet_detect::eth_call_any(configured, from, to, &data).await }
    }
}

/// `owner()`, `paused()` and `nonce()` of the Deposit Wallet.
pub async fn wallet_state(rpc: Option<&str>, wallet: Address) -> Result<WalletState, RedeemError> {
    wallet_state_via(&Polygon(rpc), wallet).await
}

/// The Safe's `VERSION()`. `None` when the address answers nothing (no contract there yet) or reverts (a contract
/// that isn't a Safe); a reply that isn't exactly an ABI string is an error.
pub async fn safe_version(rpc: Option<&str>, safe: Address) -> Result<Option<String>, RedeemError> {
    safe_version_via(&Polygon(rpc), safe).await
}

/// The Safe's owners, threshold, guard and nonce.
pub async fn safe_state(rpc: Option<&str>, safe: Address) -> Result<SafeState, RedeemError> {
    safe_state_via(&Polygon(rpc), safe).await
}

/// The Safe's `nonce()`.
pub async fn safe_nonce(rpc: Option<&str>, safe: Address) -> Result<U256, RedeemError> {
    read(&Polygon(rpc), safe, IGnosisSafe::nonceCall {}, "the Safe's nonce").await
}

/// `getTransactionHash` of `tx`: the digest the Safe itself checks owner signatures against.
pub async fn safe_transaction_hash(rpc: Option<&str>, safe: Address, tx: &SafeTx) -> Result<B256, RedeemError> {
    safe_transaction_hash_via(&Polygon(rpc), safe, tx).await
}

/// `PositionManager.balanceOfBatch([wallet; n], ids)`, in requests of 50 ids.
pub async fn balances(
    rpc: Option<&str>,
    wallet: Address,
    ids: &[PositionId],
) -> Result<HashMap<PositionId, U256>, RedeemError> {
    balances_via(&Polygon(rpc), wallet, ids).await
}

/// `PositionManager.getPayout(id, amount)` in pUSD base units. A revert is `None` (not resolved); zero is a valid
/// losing payout.
pub async fn payouts(
    rpc: Option<&str>,
    items: &[(PositionId, U256)],
) -> Result<HashMap<PositionId, Option<U256>>, RedeemError> {
    payouts_via(&Polygon(rpc), items).await
}

/// `PositionManager.isApprovedForAll(wallet, ROUTER)`.
pub async fn router_approved(rpc: Option<&str>, wallet: Address) -> Result<bool, RedeemError> {
    router_approved_via(&Polygon(rpc), wallet).await
}

/// Each planned call as an `eth_call` from `wallet`, recorded with the exact target and calldata that ran, for
/// [`ChainFacts::simulation`](super::plan::ChainFacts). A revert is that call's `Err(reason)`; a network failure on
/// any call is the whole read's error, so every call gets a result or none does.
pub async fn simulate(
    rpc: Option<&str>,
    wallet: Address,
    calls: &[PlannedCall],
) -> Result<HashMap<PositionId, Simulation>, RedeemError> {
    simulate_via(&Polygon(rpc), wallet, calls).await
}

/// The code at `address`, exactly; empty where there is no contract.
pub async fn code(rpc: Option<&str>, address: Address) -> Result<Vec<u8>, RedeemError> {
    wallet_detect::eth_get_code_any(rpc, address).await.map_err(|e| read_error("the wallet's code", &e))
}

/// The relay hub's nonce for `signer`.
pub async fn hub_nonce(rpc: Option<&str>, signer: Address) -> Result<U256, RedeemError> {
    hub_nonce_via(&Polygon(rpc), signer).await
}

/// The relay hub's `canRelay` of `request` signed with `signature`: 0 when it would relay it now.
pub async fn can_relay(rpc: Option<&str>, request: &RelayRequest, signature: &[u8; 65]) -> Result<U256, RedeemError> {
    can_relay_via(&Polygon(rpc), request, signature).await
}

/// A Proxy batch (`data`, `calls` calls) as an `eth_call` of the factory from `signer`: the factory runs it from the
/// signer's Proxy wallet, as it does for the hub. `Ok(Err(reason))` when it reverts. Return data that isn't exactly
/// one empty return per call means something else ran, an error.
pub async fn proxy_test_run(
    rpc: Option<&str>,
    signer: Address,
    data: &Bytes,
    calls: usize,
) -> Result<Result<(), String>, RedeemError> {
    proxy_test_run_via(&Polygon(rpc), signer, data, calls).await
}

/// `eth_estimateGas` of `data` from `from` to `to`. `Ok(Err(reason))` when the call reverts.
pub async fn estimate_gas(
    rpc: Option<&str>,
    from: Address,
    to: Address,
    data: &Bytes,
) -> Result<Result<u64, String>, RedeemError> {
    match wallet_detect::eth_estimate_gas_any(rpc, from, to, data).await {
        Ok(GasOutcome::Estimated(gas)) => Ok(Ok(gas)),
        Ok(GasOutcome::Reverted(why)) => Ok(Err(why)),
        Err(e) => Err(read_error("the batch's gas estimate", &e)),
    }
}

/// The receipt of `tx`; `None` while it isn't mined.
pub async fn receipt(rpc: Option<&str>, tx: B256) -> Result<Option<ReceiptStatus>, RedeemError> {
    wallet_detect::eth_get_transaction_receipt(rpc, tx).await.map_err(|e| read_error("the transaction receipt", &e))
}

/// [`receipt`] with the transaction's logs, each read exactly.
pub async fn receipt_with_logs(rpc: Option<&str>, tx: B256) -> Result<Option<Receipt>, RedeemError> {
    wallet_detect::eth_get_transaction_receipt_with_logs(rpc, tx)
        .await
        .map_err(|e| read_error("the transaction receipt", &e))
}

/// Transaction `tx` as it was sent: its sender, recipient and input, each read exactly; `None` while no RPC knows it.
pub async fn transaction(rpc: Option<&str>, tx: B256) -> Result<Option<SentTx>, RedeemError> {
    wallet_detect::eth_get_transaction(rpc, tx).await.map_err(|e| read_error("the transaction", &e))
}

async fn wallet_state_via(t: &impl EthCall, wallet: Address) -> Result<WalletState, RedeemError> {
    let (owner, paused, nonce) = futures_util::try_join!(
        read(t, wallet, IDepositWallet::ownerCall {}, "the wallet's owner"),
        read(t, wallet, IDepositWallet::pausedCall {}, "the wallet's pause state"),
        read(t, wallet, IDepositWallet::nonceCall {}, "the wallet's nonce"),
    )?;
    Ok(WalletState { owner, paused: !paused.is_zero(), nonce })
}

async fn safe_version_via(t: &impl EthCall, safe: Address) -> Result<Option<String>, RedeemError> {
    const WHAT: &str = "the Safe's version";
    let call = IGnosisSafe::VERSIONCall {}.abi_encode();
    match t.eth_call(None, safe, call).await.map_err(|e| read_error(WHAT, &e))? {
        CallOutcome::Returned(reply) if reply.is_empty() => Ok(None),
        CallOutcome::Returned(reply) => decode_exact::<IGnosisSafe::VERSIONCall>(&reply)
            .map(Some)
            .map_err(|why| RedeemError::Transport(format!("{WHAT}: unreadable reply: {why}"))),
        CallOutcome::Reverted(_) => Ok(None),
    }
}

async fn safe_state_via(t: &impl EthCall, safe: Address) -> Result<SafeState, RedeemError> {
    const GUARD: &str = "the Safe's guard";
    let guard_slot = IGnosisSafe::getStorageAtCall { offset: GUARD_STORAGE_SLOT.into(), length: U256::from(1u8) };
    let (owners, threshold, guard, nonce) = futures_util::try_join!(
        read(t, safe, IGnosisSafe::getOwnersCall {}, "the Safe's owners"),
        read(t, safe, IGnosisSafe::getThresholdCall {}, "the Safe's threshold"),
        read(t, safe, guard_slot, GUARD),
        read(t, safe, IGnosisSafe::nonceCall {}, "the Safe's nonce"),
    )?;
    // One storage word holding an address: exactly 32 bytes, the top 12 zero.
    let guard = match <[u8; 32]>::try_from(guard.as_ref()) {
        Ok(word) if word[..12].iter().all(|b| *b == 0) => Address::from_word(word.into()),
        _ => return Err(RedeemError::Transport(format!("{GUARD}: unreadable reply: not one address word"))),
    };
    Ok(SafeState { owners, threshold, guard, nonce })
}

async fn safe_transaction_hash_via(t: &impl EthCall, safe: Address, tx: &SafeTx) -> Result<B256, RedeemError> {
    let call = IGnosisSafe::getTransactionHashCall {
        to: tx.to,
        value: tx.value,
        data: tx.data.clone(),
        operation: tx.operation,
        safeTxGas: tx.safeTxGas,
        baseGas: tx.baseGas,
        gasPrice: tx.gasPrice,
        gasToken: tx.gasToken,
        refundReceiver: tx.refundReceiver,
        _nonce: tx.nonce,
    };
    read(t, safe, call, "the Safe's transaction hash").await
}

async fn hub_nonce_via(t: &impl EthCall, signer: Address) -> Result<U256, RedeemError> {
    read(t, RELAY_HUB, IRelayHub::getNonceCall { from: signer }, "the relay hub's nonce").await
}

async fn can_relay_via(t: &impl EthCall, request: &RelayRequest, signature: &[u8; 65]) -> Result<U256, RedeemError> {
    let call = IRelayHub::canRelayCall {
        relay: request.relay,
        from: request.from,
        to: PROXY_FACTORY,
        encodedFunction: request.data.clone(),
        transactionFee: proxy::TRANSACTION_FEE,
        gasPrice: proxy::GAS_PRICE,
        gasLimit: request.gas_limit,
        nonce: request.nonce,
        signature: Bytes::copy_from_slice(signature),
        approvalData: Bytes::new(),
    };
    read(t, RELAY_HUB, call, "the relay hub's check").await.map(|answer| answer.status)
}

async fn proxy_test_run_via(
    t: &impl EthCall,
    signer: Address,
    data: &Bytes,
    calls: usize,
) -> Result<Result<(), String>, RedeemError> {
    const WHAT: &str = "the batch's test run";
    match t.eth_call(Some(signer), PROXY_FACTORY, data.to_vec()).await.map_err(|e| read_error(WHAT, &e))? {
        CallOutcome::Returned(reply) => {
            let returns = decode_exact::<proxy::proxyCall>(&reply)
                .map_err(|why| RedeemError::Transport(format!("{WHAT}: unreadable reply: {why}")))?;
            // redeem returns nothing: anything else means something else ran.
            if returns.len() == calls && returns.iter().all(|r| r.is_empty()) {
                Ok(Ok(()))
            } else {
                Err(RedeemError::Transport(format!(
                    "{WHAT}: {} return values ({} empty) for {calls} calls",
                    returns.len(),
                    returns.iter().filter(|r| r.is_empty()).count()
                )))
            }
        }
        CallOutcome::Reverted(why) => Ok(Err(why)),
    }
}

async fn balances_via(
    t: &impl EthCall,
    wallet: Address,
    ids: &[PositionId],
) -> Result<HashMap<PositionId, U256>, RedeemError> {
    let requests: Vec<_> = ids
        .chunks(BALANCE_CHUNK)
        .map(|chunk| async move {
            let call = IPositionManager::balanceOfBatchCall {
                accounts: vec![wallet; chunk.len()],
                ids: chunk.iter().map(PositionId::as_u256).collect(),
            };
            let amounts = read(t, POSITION_MANAGER, call, "position balances").await?;
            if amounts.len() != chunk.len() {
                return Err(RedeemError::Transport(format!(
                    "position balances: {} amounts for {} ids",
                    amounts.len(),
                    chunk.len()
                )));
            }
            Ok(chunk.iter().copied().zip(amounts).collect::<Vec<_>>())
        })
        .collect();
    let chunks: Vec<_> = stream::iter(requests).buffered(MAX_IN_FLIGHT).try_collect().await?;
    Ok(chunks.into_iter().flatten().collect())
}

async fn payouts_via(
    t: &impl EthCall,
    items: &[(PositionId, U256)],
) -> Result<HashMap<PositionId, Option<U256>>, RedeemError> {
    let requests: Vec<_> = items
        .iter()
        .map(|&(id, amount)| async move {
            let call = IPositionManager::getPayoutCall { positionId: id.as_u256(), amount };
            // A revert means not resolved yet: an answer (None), not a failure.
            let payout = call_or_revert(t, None, POSITION_MANAGER, call, "payout previews").await?.ok();
            Ok::<_, RedeemError>((id, payout))
        })
        .collect();
    stream::iter(requests).buffered(MAX_IN_FLIGHT).try_collect().await
}

async fn router_approved_via(t: &impl EthCall, wallet: Address) -> Result<bool, RedeemError> {
    let call = IPositionManager::isApprovedForAllCall { account: wallet, operator: ROUTER };
    read(t, POSITION_MANAGER, call, "the Router approval").await
}

async fn simulate_via(
    t: &impl EthCall,
    wallet: Address,
    calls: &[PlannedCall],
) -> Result<HashMap<PositionId, Simulation>, RedeemError> {
    let requests: Vec<_> = calls
        .iter()
        .map(|call| async move {
            let outcome = t.eth_call(Some(wallet), call.target, call.data.to_vec()).await;
            let result = match outcome.map_err(|e| read_error("the close-out test run", &e))? {
                CallOutcome::Returned(reply) if reply.is_empty() => Ok(()),
                // redeem returns nothing: return data means something else ran, so this is no pass.
                CallOutcome::Returned(reply) => {
                    return Err(RedeemError::Transport(format!(
                        "the close-out test run: unexpected return data 0x{}",
                        hex::encode(reply)
                    )))
                }
                CallOutcome::Reverted(why) => Err(why),
            };
            Ok::<_, RedeemError>((call.position, Simulation { target: call.target, data: call.data.clone(), result }))
        })
        .collect();
    stream::iter(requests).buffered(MAX_IN_FLIGHT).try_collect().await
}

/// `call` on `to`: its decoded return, or `Err(reason)` when it reverted. A reply that isn't exactly the encoding of
/// a return value, or no reply at all, is a [`RedeemError`] naming `what`.
async fn call_or_revert<C: SolCall>(
    t: &impl EthCall,
    from: Option<Address>,
    to: Address,
    call: C,
    what: &'static str,
) -> Result<Result<C::Return, String>, RedeemError> {
    match t.eth_call(from, to, call.abi_encode()).await.map_err(|e| read_error(what, &e))? {
        CallOutcome::Returned(reply) => decode_exact::<C>(&reply)
            .map(Ok)
            .map_err(|why| RedeemError::Transport(format!("{what}: unreadable reply: {why}"))),
        CallOutcome::Reverted(why) => Ok(Err(why)),
    }
}

/// The return value `reply` encodes, only if `reply` is exactly its encoding. alloy's validated decode still accepts
/// trailing words, a bool word ending in 02 and an array at an odd offset; re-encoding catches all three.
fn decode_exact<C: SolCall>(reply: &[u8]) -> Result<C::Return, String> {
    let decoded = C::abi_decode_returns_validate(reply).map_err(|e| e.to_string())?;
    if C::abi_encode_returns(&decoded) == reply {
        Ok(decoded)
    } else {
        Err(format!("{} bytes that aren't the exact encoding of the answer", reply.len()))
    }
}

/// A view that must answer: a revert is an error too.
async fn read<C: SolCall>(
    t: &impl EthCall,
    to: Address,
    call: C,
    what: &'static str,
) -> Result<C::Return, RedeemError> {
    call_or_revert(t, None, to, call, what)
        .await?
        .map_err(|why| RedeemError::Transport(format!("{what}: the call reverted: {why}")))
}

/// A failed read as the owner sees it: a timeout names `what`, anything else carries the error and its causes.
fn read_error(what: &'static str, e: &eyre::Report) -> RedeemError {
    let timed_out =
        e.chain().any(|cause| cause.downcast_ref::<reqwest::Error>().is_some_and(reqwest::Error::is_timeout));
    if timed_out {
        RedeemError::Timeout(what)
    } else {
        RedeemError::Transport(format!("{what}: {e:#}"))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use alloy::primitives::{address, keccak256};

    use super::*;
    use crate::redeem::plan::redeem_calldata;

    const WALLET: Address = address!("0x3393b07edc7ba5180db56eb0c64f8eb3ed018537");
    const SIGNER: Address = address!("0xe2d1DB006b8042c99AA8Ae31a0ada8D9b7f11c4E");
    /// The test wallet's "<20 · Yes" token: module 2, outcome 0.
    const ELON_YES: &str = "1354238843633885667946301270183060488702138738987191808289943543684087676928";

    type Reply = Box<dyn Fn(Option<Address>, Address, &[u8]) -> eyre::Result<CallOutcome> + Send + Sync>;
    /// One `eth_call` as sent: from, to, calldata.
    type Request = (Option<Address>, Address, Vec<u8>);

    /// Answers each `eth_call` with `reply` and keeps every request.
    struct Fake {
        reply: Reply,
        seen: Mutex<Vec<Request>>,
    }

    impl Fake {
        fn new(
            reply: impl Fn(Option<Address>, Address, &[u8]) -> eyre::Result<CallOutcome> + Send + Sync + 'static,
        ) -> Self {
            Self { reply: Box::new(reply), seen: Mutex::new(Vec::new()) }
        }

        fn requests(&self) -> Vec<Request> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl EthCall for Fake {
        fn eth_call(
            &self,
            from: Option<Address>,
            to: Address,
            data: Vec<u8>,
        ) -> impl Future<Output = eyre::Result<CallOutcome>> + Send {
            let answer = (self.reply)(from, to, &data);
            self.seen.lock().unwrap().push((from, to, data));
            async move { answer }
        }
    }

    fn word(n: u64) -> String {
        format!("{n:064x}")
    }

    fn returned(hex_words: &str) -> eyre::Result<CallOutcome> {
        Ok(CallOutcome::Returned(hex::decode(hex_words).unwrap()))
    }

    fn selector(signature: &str) -> String {
        hex::encode(&keccak256(signature)[..4])
    }

    fn pid(n: u64) -> PositionId {
        let base = PositionId::parse(ELON_YES).unwrap().as_u256();
        PositionId::parse(&(base + U256::from(n) * U256::from(256)).to_string()).unwrap()
    }

    /// An ABI `uint256[]` return: offset, length, items.
    fn uint_array(items: &[U256]) -> String {
        let mut out = word(32) + &word(items.len() as u64);
        for item in items {
            out += &hex::encode(B256::from(*item));
        }
        out
    }

    #[test]
    fn encoders_match_the_signatures_and_abi_words() {
        assert_eq!(hex::encode(IDepositWallet::ownerCall {}.abi_encode()), selector("owner()"));
        assert_eq!(hex::encode(IDepositWallet::pausedCall {}.abi_encode()), selector("paused()"));
        assert_eq!(hex::encode(IDepositWallet::nonceCall {}.abi_encode()), selector("nonce()"));
        assert_eq!(selector("owner()"), "8da5cb5b");
        assert_eq!(selector("paused()"), "5c975abb");
        assert_eq!(selector("nonce()"), "affed0e0");

        let approved = IPositionManager::isApprovedForAllCall { account: WALLET, operator: ROUTER }.abi_encode();
        assert_eq!(selector("isApprovedForAll(address,address)"), "e985e9c5");
        assert_eq!(
            hex::encode(approved),
            "e985e9c5\
             0000000000000000000000003393b07edc7ba5180db56eb0c64f8eb3ed018537\
             00000000000000000000000012121212006e4cd160d18e3f00711da5c3372600"
        );

        let payout = IPositionManager::getPayoutCall { positionId: U256::from(0x0102), amount: U256::from(10_000_000) }
            .abi_encode();
        assert_eq!(hex::encode(payout), selector("getPayout(uint256,uint256)") + &word(0x0102) + &word(10_000_000));

        let ids = vec![U256::from(7), U256::from(8)];
        let batch = IPositionManager::balanceOfBatchCall { accounts: vec![WALLET; 2], ids }.abi_encode();
        assert_eq!(selector("balanceOfBatch(address[],uint256[])"), "4e1273f4");
        let wallet_word = "0000000000000000000000003393b07edc7ba5180db56eb0c64f8eb3ed018537";
        assert_eq!(
            hex::encode(batch),
            format!(
                "4e1273f4{}{}{}{wallet_word}{wallet_word}{}{}{}",
                word(0x40),
                word(0xa0),
                word(2),
                word(2),
                word(7),
                word(8)
            )
        );
    }

    #[tokio::test]
    async fn wallet_state_decodes_owner_paused_and_nonce() {
        let fake = Fake::new(|_, _, data| match hex::encode(data).as_str() {
            "8da5cb5b" => returned(&format!("000000000000000000000000{}", hex::encode(SIGNER))),
            "5c975abb" => returned(&word(0)),
            "affed0e0" => returned(&word(7)),
            other => Err(eyre::eyre!("unexpected call {other}")),
        });
        let state = wallet_state_via(&fake, WALLET).await.unwrap();
        assert_eq!(state, WalletState { owner: SIGNER, paused: false, nonce: U256::from(7) });
        let asked = fake.requests();
        assert_eq!(asked.len(), 3);
        assert!(asked.iter().all(|(from, to, _)| from.is_none() && *to == WALLET));

        // paused() holds the pause time: any non-zero value is paused.
        let paused = Fake::new(|_, _, data| match hex::encode(data).as_str() {
            "8da5cb5b" => returned(&format!("000000000000000000000000{}", hex::encode(SIGNER))),
            "5c975abb" => returned(&word(1_797_400_000)),
            _ => returned(&word(0)),
        });
        assert!(wallet_state_via(&paused, WALLET).await.unwrap().paused);
    }

    #[tokio::test]
    async fn short_garbage_or_reverted_replies_are_errors_not_answers() {
        let short = Fake::new(|_, _, _| returned("00ff"));
        assert!(matches!(wallet_state_via(&short, WALLET).await, Err(RedeemError::Transport(_))));
        let empty = Fake::new(|_, _, _| Ok(CallOutcome::Returned(Vec::new())));
        assert!(matches!(router_approved_via(&empty, WALLET).await, Err(RedeemError::Transport(_))));
        // An address word with junk in its top 12 bytes.
        let dirty = Fake::new(|_, _, _| returned(&("ff".repeat(12) + &hex::encode(SIGNER))));
        assert!(matches!(wallet_state_via(&dirty, WALLET).await, Err(RedeemError::Transport(_))));
        // A bool word with junk above its last byte.
        let junk = Fake::new(|_, _, _| returned(&("ff".repeat(31) + "01")));
        assert!(matches!(router_approved_via(&junk, WALLET).await, Err(RedeemError::Transport(_))));
        let reverted = Fake::new(|_, _, _| Ok(CallOutcome::Reverted("execution reverted".into())));
        assert!(matches!(router_approved_via(&reverted, WALLET).await, Err(RedeemError::Transport(_))));
        assert!(matches!(balances_via(&reverted, WALLET, &[pid(0)]).await, Err(RedeemError::Transport(_))));
        let down = Fake::new(|_, _, _| Err(eyre::eyre!("connection refused")));
        let err = wallet_state_via(&down, WALLET).await.unwrap_err();
        assert!(matches!(&err, RedeemError::Transport(text) if text.contains("connection refused")), "{err:?}");
    }

    #[tokio::test]
    async fn router_approval_asks_position_manager_about_the_router() {
        for (reply, want) in [(1u64, true), (0, false)] {
            let fake = Fake::new(move |_, _, _| returned(&word(reply)));
            assert_eq!(router_approved_via(&fake, WALLET).await.unwrap(), want);
            let asked = fake.requests();
            let call = IPositionManager::isApprovedForAllCall { account: WALLET, operator: ROUTER }.abi_encode();
            assert_eq!(asked, vec![(None, POSITION_MANAGER, call)]);
        }
    }

    /// Replies to `balanceOfBatch` with balance = 1000 + the id's index in the event.
    fn balance_node() -> Fake {
        Fake::new(|_, _, data| {
            let call = IPositionManager::balanceOfBatchCall::abi_decode(data).unwrap();
            assert!(call.accounts.iter().all(|a| *a == WALLET));
            let base = PositionId::parse(ELON_YES).unwrap().as_u256();
            let amounts: Vec<U256> =
                call.ids.iter().map(|id| U256::from(1000) + (*id - base) / U256::from(256)).collect();
            returned(&uint_array(&amounts))
        })
    }

    #[tokio::test]
    async fn balances_go_in_requests_of_fifty_ids() {
        for (n, requests) in [(0u64, 0usize), (1, 1), (50, 1), (51, 2), (120, 3)] {
            let fake = balance_node();
            let ids: Vec<PositionId> = (0..n).map(pid).collect();
            let got = balances_via(&fake, WALLET, &ids).await.unwrap();
            let asked = fake.requests();
            assert_eq!(asked.len(), requests, "{n} ids");
            assert!(asked.iter().all(|(from, to, _)| from.is_none() && *to == POSITION_MANAGER));
            assert_eq!(got.len(), ids.len());
            for (k, id) in ids.iter().enumerate() {
                assert_eq!(got[id], U256::from(1000 + k), "{n} ids, #{k}");
            }
        }
    }

    #[tokio::test]
    async fn balances_of_another_length_are_an_error() {
        let fake = Fake::new(|_, _, _| returned(&uint_array(&[U256::from(1)])));
        assert!(matches!(balances_via(&fake, WALLET, &[pid(0), pid(1)]).await, Err(RedeemError::Transport(_))));
    }

    #[tokio::test]
    async fn payouts_keep_zero_and_a_revert_is_unresolved() {
        let fake = Fake::new(|_, _, data| {
            let call = IPositionManager::getPayoutCall::abi_decode(data).unwrap();
            match call.positionId {
                id if id == pid(0).as_u256() => returned(&word(0)),
                id if id == pid(1).as_u256() => returned(&word(10_000_000)),
                _ => Ok(CallOutcome::Reverted("execution reverted: not resolved".into())),
            }
        });
        let amount = U256::from(10_000_000);
        let got = payouts_via(&fake, &[(pid(0), amount), (pid(1), amount), (pid(2), amount)]).await.unwrap();
        assert_eq!(got[&pid(0)], Some(U256::ZERO));
        assert_eq!(got[&pid(1)], Some(amount));
        assert_eq!(got[&pid(2)], None);
        let mut asked = fake.requests();
        asked.sort();
        let mut want: Vec<_> = (0..3)
            .map(|k| {
                let call = IPositionManager::getPayoutCall { positionId: pid(k).as_u256(), amount };
                (None, POSITION_MANAGER, call.abi_encode())
            })
            .collect();
        want.sort();
        assert_eq!(asked, want);

        assert!(payouts_via(&fake, &[]).await.unwrap().is_empty());
        let garbage = Fake::new(|_, _, _| returned("01"));
        assert!(payouts_via(&garbage, &[(pid(0), amount)]).await.is_err());
        let down = Fake::new(|_, _, _| Err(eyre::eyre!("connection refused")));
        assert!(payouts_via(&down, &[(pid(0), amount)]).await.is_err());
    }

    fn planned(k: u64) -> PlannedCall {
        let position = pid(k);
        let amount = U256::from(10_000_000);
        PlannedCall {
            position,
            condition: position.condition(),
            outcome_index: position.outcome_index(),
            amount,
            payout: U256::ZERO,
            label: format!("b{k} · Yes"),
            bucket: format!("b{k}"),
            outcome: "Yes".into(),
            event_title: "Elon".into(),
            target: ROUTER,
            data: redeem_calldata(position.condition(), position.outcome_index(), amount),
        }
    }

    #[tokio::test]
    async fn simulations_run_from_the_wallet_and_record_the_exact_call() {
        let failing = planned(1);
        let failing_data = failing.data.to_vec();
        let fake = Fake::new(move |_, _, data| {
            if data == failing_data.as_slice() {
                Ok(CallOutcome::Reverted("execution reverted (0x5d0e2d7b)".into()))
            } else {
                Ok(CallOutcome::Returned(Vec::new()))
            }
        });
        let calls = [planned(0), failing, planned(2)];
        let got = simulate_via(&fake, WALLET, &calls).await.unwrap();
        assert_eq!(got.len(), 3);
        for call in &calls {
            let sim = &got[&call.position];
            assert_eq!((sim.target, &sim.data), (call.target, &call.data));
        }
        assert_eq!(got[&calls[0].position].result, Ok(()));
        assert_eq!(got[&calls[1].position].result, Err("execution reverted (0x5d0e2d7b)".to_string()));
        assert_eq!(got[&calls[2].position].result, Ok(()));
        let mut asked = fake.requests();
        asked.sort();
        let mut want: Vec<_> = calls.iter().map(|c| (Some(WALLET), ROUTER, c.data.to_vec())).collect();
        want.sort();
        assert_eq!(asked, want);

        assert!(simulate_via(&fake, WALLET, &[]).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_simulation_that_cannot_reach_the_chain_fails_the_whole_read() {
        let flaky = Fake::new(|_, _, data| {
            if data == planned(1).data.as_ref() {
                Err(eyre::eyre!("connection refused"))
            } else {
                Ok(CallOutcome::Returned(Vec::new()))
            }
        });
        let calls = [planned(0), planned(1)];
        assert!(matches!(simulate_via(&flaky, WALLET, &calls).await, Err(RedeemError::Transport(_))));
    }

    #[tokio::test]
    async fn simulations_feed_finalize_unchanged() {
        use crate::redeem::plan::{finalize, ChainFacts, Plan};
        let fake = Fake::new(|_, _, data| {
            if data == planned(1).data.as_ref() {
                Ok(CallOutcome::Reverted("execution reverted".into()))
            } else {
                Ok(CallOutcome::Returned(Vec::new()))
            }
        });
        let plan = Plan { wallet: WALLET, calls: vec![planned(0), planned(1)], refused: Vec::new() };
        let mut facts = ChainFacts::new(WALLET);
        facts.simulation = simulate_via(&fake, WALLET, &plan.calls).await.unwrap();
        let done = finalize(plan, &facts).unwrap();
        assert_eq!(done.calls, vec![planned(0)]);
        assert_eq!(done.refused.len(), 1);
        assert_eq!(done.refused[0].token_id, pid(1).to_string());
    }

    #[test]
    fn the_public_reads_can_run_on_a_spawned_task() {
        fn spawnable<T: Send + 'static>(_: &T) {}
        // Built, never polled: no request is sent.
        spawnable(&wallet_state(None, WALLET));
        spawnable(&balances(None, WALLET, &[]));
        spawnable(&payouts(None, &[]));
        spawnable(&router_approved(None, WALLET));
        spawnable(&simulate(None, WALLET, &[]));
        spawnable(&receipt(None, B256::ZERO));
    }

    #[tokio::test]
    async fn a_timed_out_read_names_what_timed_out() {
        // A loopback port that accepts and never answers, and a client that gives up at once.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let held = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock);
            }
        });
        let client = reqwest::Client::builder().timeout(std::time::Duration::from_millis(50)).build().unwrap();
        let timeout = eyre::Report::from(client.post(&url).send().await.unwrap_err());
        held.abort();
        assert!(matches!(read_error("position balances", &timeout), RedeemError::Timeout("position balances")));
        let refused = eyre::eyre!("connection refused").wrap_err("error sending request");
        let err = read_error("position balances", &refused);
        assert!(
            matches!(&err, RedeemError::Transport(text) if text == "position balances: error sending request: connection refused"),
            "{err:?}"
        );
    }

    /// `Router.redeem` returns nothing: return data means the node ran something else, so the read fails.
    #[tokio::test]
    async fn a_simulation_that_returns_data_is_not_a_pass() {
        let odd = planned(1).data.to_vec();
        let fake = Fake::new(move |_, _, data| {
            if data == odd.as_slice() {
                returned("deadbeef")
            } else {
                Ok(CallOutcome::Returned(Vec::new()))
            }
        });
        let err = simulate_via(&fake, WALLET, &[planned(0), planned(1)]).await.unwrap_err();
        assert!(matches!(&err, RedeemError::Transport(text) if text.contains("test run")), "{err:?}");
    }

    #[tokio::test]
    async fn an_approval_is_exactly_one_word_of_zero_or_one() {
        for bad in [word(2), "ff".repeat(32), word(1) + &word(0), word(1)[2..].to_string()] {
            let fake = Fake::new(move |_, _, _| returned(&bad));
            let got = router_approved_via(&fake, WALLET).await;
            assert!(matches!(got, Err(RedeemError::Transport(_))), "{got:?}");
        }
        assert!(router_approved_via(&Fake::new(|_, _, _| returned(&word(1))), WALLET).await.unwrap());
        assert!(!router_approved_via(&Fake::new(|_, _, _| returned(&word(0))), WALLET).await.unwrap());
    }

    /// A reply must be exactly the encoding of what it decodes to: no extra words, no odd offsets.
    #[tokio::test]
    async fn replies_with_extra_or_misplaced_words_are_errors() {
        // One id asked, two amounts sent after a length of 1.
        let extra = format!("{}{}{}{}", word(32), word(1), word(10_000_000), word(20_000_000));
        let fake = Fake::new(move |_, _, _| returned(&extra));
        assert!(matches!(balances_via(&fake, WALLET, &[pid(0)]).await, Err(RedeemError::Transport(_))));
        // The array placed at offset 0x40 instead of 0x20.
        let moved = format!("{}{}{}{}", word(64), word(0), word(1), word(10_000_000));
        let fake = Fake::new(move |_, _, _| returned(&moved));
        assert!(matches!(balances_via(&fake, WALLET, &[pid(0)]).await, Err(RedeemError::Transport(_))));
        // The exact encoding still reads.
        let exact = format!("{}{}{}", word(32), word(1), word(10_000_000));
        let fake = Fake::new(move |_, _, _| returned(&exact));
        assert_eq!(balances_via(&fake, WALLET, &[pid(0)]).await.unwrap()[&pid(0)], U256::from(10_000_000));

        let two_words = word(10_000_000) + &word(5);
        let fake = Fake::new(move |_, _, _| returned(&two_words));
        let amount = U256::from(10_000_000);
        assert!(matches!(payouts_via(&fake, &[(pid(0), amount)]).await, Err(RedeemError::Transport(_))));

        let owner_word = format!("000000000000000000000000{}", hex::encode(SIGNER));
        let fake = Fake::new(move |_, _, data| match hex::encode(data).as_str() {
            "8da5cb5b" => returned(&(owner_word.clone() + &word(0))),
            _ => returned(&word(0)),
        });
        assert!(matches!(wallet_state_via(&fake, WALLET).await, Err(RedeemError::Transport(_))));
        let fake = Fake::new(move |_, _, data| match hex::encode(data).as_str() {
            "affed0e0" => returned(&(word(7) + &word(7))),
            "8da5cb5b" => returned(&format!("000000000000000000000000{}", hex::encode(SIGNER))),
            _ => returned(&word(0)),
        });
        assert!(matches!(wallet_state_via(&fake, WALLET).await, Err(RedeemError::Transport(_))));
    }

    /// Counts the reads running at once; each takes a moment.
    #[derive(Default)]
    struct Slow {
        running: std::sync::atomic::AtomicUsize,
        peak: std::sync::atomic::AtomicUsize,
    }

    impl EthCall for Slow {
        fn eth_call(
            &self,
            _: Option<Address>,
            _: Address,
            _: Vec<u8>,
        ) -> impl Future<Output = eyre::Result<CallOutcome>> + Send {
            use std::sync::atomic::Ordering::SeqCst;
            async move {
                let now = self.running.fetch_add(1, SeqCst) + 1;
                self.peak.fetch_max(now, SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                self.running.fetch_sub(1, SeqCst);
                Ok(CallOutcome::Returned(Vec::new()))
            }
        }
    }

    #[tokio::test]
    async fn at_most_eight_reads_are_in_flight() {
        use std::sync::atomic::Ordering::SeqCst;
        let calls: Vec<PlannedCall> = (0..20).map(planned).collect();
        let slow = Slow::default();
        simulate_via(&slow, WALLET, &calls).await.unwrap();
        assert_eq!(slow.peak.load(SeqCst), MAX_IN_FLIGHT);
        assert_eq!(MAX_IN_FLIGHT, 8);
    }

    // ---- Safe reads ----------------------------------------------------------------------------------------------

    const SAFE: Address = address!("0xd93B25cb943D14d0d34FBaF01Fc93a0f8b5F6E47");
    const GUARD_SLOT_WORD: &str = "4a204f620c8c5ccdca3fd54d003badd85ba500436a431f0cbda4f558c93c34c8";

    /// An ABI `string` or `bytes` return: offset, length, the bytes padded to a word.
    fn abi_bytes(bytes: &[u8]) -> String {
        let mut padded = bytes.to_vec();
        padded.resize(bytes.len().div_ceil(32) * 32, 0);
        word(32) + &word(bytes.len() as u64) + &hex::encode(padded)
    }

    fn address_word(address: Address) -> String {
        format!("000000000000000000000000{}", hex::encode(address))
    }

    /// A healthy Safe: `owners`, threshold 1, `guard`, nonce 8.
    fn safe_node(owners: Vec<Address>, guard: Address) -> Fake {
        Fake::new(move |_, _, data| match hex::encode(&data[..4]).as_str() {
            "ffa1ad74" => returned(&abi_bytes(b"1.3.0")),
            "a0e67e2b" => {
                let mut out = word(32) + &word(owners.len() as u64);
                for owner in &owners {
                    out += &address_word(*owner);
                }
                returned(&out)
            }
            "e75235b8" => returned(&word(1)),
            "affed0e0" => returned(&word(8)),
            "5624b25b" => {
                assert_eq!(hex::encode(&data[4..]), format!("{GUARD_SLOT_WORD}{}", word(1)));
                // `bytes` of one storage word.
                returned(&(word(32) + &word(32) + &address_word(guard)))
            }
            other => Err(eyre::eyre!("unexpected call {other}")),
        })
    }

    #[test]
    fn safe_calls_are_gnosis_safe_1_3_0_s() {
        assert_eq!(selector("VERSION()"), "ffa1ad74");
        assert_eq!(hex::encode(IGnosisSafe::VERSIONCall {}.abi_encode()), "ffa1ad74");
        assert_eq!(hex::encode(IGnosisSafe::getOwnersCall {}.abi_encode()), selector("getOwners()"));
        assert_eq!(hex::encode(IGnosisSafe::getThresholdCall {}.abi_encode()), selector("getThreshold()"));
        assert_eq!(hex::encode(IGnosisSafe::nonceCall {}.abi_encode()), "affed0e0");
        let storage = IGnosisSafe::getStorageAtCall { offset: GUARD_STORAGE_SLOT.into(), length: U256::from(1) };
        assert_eq!(
            hex::encode(storage.abi_encode()),
            selector("getStorageAt(uint256,uint256)") + GUARD_SLOT_WORD + &word(1)
        );
        assert_eq!(
            selector("getTransactionHash(address,uint256,bytes,uint8,uint256,uint256,uint256,address,address,uint256)"),
            hex::encode(IGnosisSafe::getTransactionHashCall::SELECTOR)
        );
    }

    #[tokio::test]
    async fn safe_state_reads_owners_threshold_guard_and_nonce_from_the_safe() {
        let fake = safe_node(vec![SIGNER], Address::ZERO);
        let state = safe_state_via(&fake, SAFE).await.unwrap();
        assert_eq!(
            state,
            SafeState { owners: vec![SIGNER], threshold: U256::from(1), guard: Address::ZERO, nonce: U256::from(8) }
        );
        let asked = fake.requests();
        assert_eq!(asked.len(), 4);
        assert!(asked.iter().all(|(from, to, _)| from.is_none() && *to == SAFE));

        let guard = address!("0x1111111111111111111111111111111111111111");
        let fake = safe_node(vec![SIGNER, WALLET], guard);
        let state = safe_state_via(&fake, SAFE).await.unwrap();
        assert_eq!((state.owners, state.guard), (vec![SIGNER, WALLET], guard));
    }

    #[tokio::test]
    async fn a_safe_version_is_none_where_no_safe_answers_and_an_error_when_unreadable() {
        let fake = safe_node(vec![SIGNER], Address::ZERO);
        assert_eq!(safe_version_via(&fake, SAFE).await.unwrap().as_deref(), Some("1.3.0"));
        assert_eq!(fake.requests(), vec![(None, SAFE, hex::decode("ffa1ad74").unwrap())]);
        // No contract at the address: an empty reply.
        let nothing = Fake::new(|_, _, _| Ok(CallOutcome::Returned(Vec::new())));
        assert_eq!(safe_version_via(&nothing, SAFE).await.unwrap(), None);
        let other = Fake::new(|_, _, _| Ok(CallOutcome::Reverted("execution reverted".into())));
        assert_eq!(safe_version_via(&other, SAFE).await.unwrap(), None);
        let older = Fake::new(|_, _, _| returned(&abi_bytes(b"1.1.1")));
        assert_eq!(safe_version_via(&older, SAFE).await.unwrap().as_deref(), Some("1.1.1"));
        // Not a string, a string with a word too many, and no answer: errors, never "not a Safe".
        for bad in [word(1), abi_bytes(b"1.3.0") + &word(0)] {
            let fake = Fake::new(move |_, _, _| returned(&bad));
            assert!(matches!(safe_version_via(&fake, SAFE).await, Err(RedeemError::Transport(_))));
        }
        let down = Fake::new(|_, _, _| Err(eyre::eyre!("connection refused")));
        assert!(matches!(safe_version_via(&down, SAFE).await, Err(RedeemError::Transport(_))));
    }

    #[tokio::test]
    async fn malformed_safe_replies_are_errors_not_answers() {
        let guard_reply = |reply: String| {
            Fake::new(move |_, _, data| match hex::encode(&data[..4]).as_str() {
                "a0e67e2b" => returned(&(word(32) + &word(1) + &address_word(SIGNER))),
                "5624b25b" => returned(&reply),
                _ => returned(&word(1)),
            })
        };
        let zero = word(0);
        // The guard word: one byte short, two words, junk above the address, and the exact word (which reads).
        for bad in [
            word(32) + &word(31) + &zero,
            word(32) + &word(64) + &zero + &zero,
            word(32) + &word(32) + &"ff".repeat(12) + &hex::encode(SIGNER),
        ] {
            assert!(matches!(safe_state_via(&guard_reply(bad), SAFE).await, Err(RedeemError::Transport(_))));
        }
        let exact = word(32) + &word(32) + &address_word(SIGNER);
        assert_eq!(safe_state_via(&guard_reply(exact), SAFE).await.unwrap().guard, SIGNER);

        // Owners with an extra word; an empty reply (no contract); a revert; no node.
        let extra = Fake::new(|_, _, data| match hex::encode(&data[..4]).as_str() {
            "a0e67e2b" => returned(&(word(32) + &word(1) + &address_word(SIGNER) + &word(0))),
            "5624b25b" => returned(&(word(32) + &word(32) + &word(0))),
            _ => returned(&word(1)),
        });
        assert!(matches!(safe_state_via(&extra, SAFE).await, Err(RedeemError::Transport(_))));
        let empty = Fake::new(|_, _, _| Ok(CallOutcome::Returned(Vec::new())));
        assert!(matches!(safe_state_via(&empty, SAFE).await, Err(RedeemError::Transport(_))));
        let reverted = Fake::new(|_, _, _| Ok(CallOutcome::Reverted("execution reverted".into())));
        assert!(matches!(safe_state_via(&reverted, SAFE).await, Err(RedeemError::Transport(_))));
        let down = Fake::new(|_, _, _| Err(eyre::eyre!("connection refused")));
        assert!(matches!(safe_state_via(&down, SAFE).await, Err(RedeemError::Transport(_))));
    }

    #[tokio::test]
    async fn the_safe_transaction_hash_asks_the_safe_about_every_field() {
        let calls: Vec<crate::redeem::relayer::Call> = (0..2)
            .map(|k| {
                let p = planned(k);
                crate::redeem::relayer::Call { target: p.target, value: U256::ZERO, data: p.data }
            })
            .collect();
        let tx = crate::redeem::safe::safe_tx(&calls, U256::from(8)).unwrap();
        let hash = B256::repeat_byte(0x5a);
        let fake = Fake::new(move |_, _, _| returned(&hex::encode(hash)));
        assert_eq!(safe_transaction_hash_via(&fake, SAFE, &tx).await.unwrap(), hash);
        let [(from, to, data)] = <[Request; 1]>::try_from(fake.requests()).unwrap();
        assert_eq!((from, to), (None, SAFE));
        let asked = IGnosisSafe::getTransactionHashCall::abi_decode(&data).unwrap();
        assert_eq!(
            (asked.to, asked.value, &asked.data, asked.operation, asked._nonce),
            (tx.to, tx.value, &tx.data, tx.operation, tx.nonce)
        );
        assert_eq!((asked.safeTxGas, asked.baseGas, asked.gasPrice), (tx.safeTxGas, tx.baseGas, tx.gasPrice));
        assert_eq!((asked.gasToken, asked.refundReceiver), (tx.gasToken, tx.refundReceiver));

        let long = Fake::new(move |_, _, _| returned(&(hex::encode(hash) + &word(0))));
        assert!(matches!(safe_transaction_hash_via(&long, SAFE, &tx).await, Err(RedeemError::Transport(_))));
        let reverted = Fake::new(|_, _, _| Ok(CallOutcome::Reverted("execution reverted".into())));
        assert!(matches!(safe_transaction_hash_via(&reverted, SAFE, &tx).await, Err(RedeemError::Transport(_))));
    }

    const SIGNER_WORD: &str = "000000000000000000000000e2d1db006b8042c99aa8ae31a0ada8d9b7f11c4e";

    #[tokio::test]
    async fn the_relay_hub_is_asked_for_the_signer_s_nonce() {
        assert_eq!(selector("getNonce(address)"), "2d0335ab");
        let hub = Fake::new(|_, _, _| returned(&word(7)));
        assert_eq!(hub_nonce_via(&hub, SIGNER).await.unwrap(), U256::from(7u8));
        let [(from, to, data)] = <[Request; 1]>::try_from(hub.requests()).unwrap();
        assert_eq!((from, to), (None, RELAY_HUB));
        assert_eq!(hex::encode(data), format!("2d0335ab{SIGNER_WORD}"));

        let long = Fake::new(|_, _, _| returned(&(word(7) + &word(0))));
        assert!(matches!(hub_nonce_via(&long, SIGNER).await, Err(RedeemError::Transport(_))));
        let reverted = Fake::new(|_, _, _| Ok(CallOutcome::Reverted("execution reverted".into())));
        assert!(matches!(hub_nonce_via(&reverted, SIGNER).await, Err(RedeemError::Transport(_))));
    }

    fn relay_request() -> RelayRequest {
        RelayRequest {
            from: SIGNER,
            data: Bytes::from(vec![0x34, 0xee, 0x97, 0x91, 0xaa]),
            gas_limit: U256::from(1_200_000u64),
            nonce: U256::from(9u8),
            relay: address!("0xae700edfd9ab986395f3999fe11177b9903a52f1"),
        }
    }

    /// `canRelay`'s ABI return: the status, then empty recipient context.
    fn can_relay_reply(status: u64) -> String {
        word(status) + &word(0x40) + &word(0)
    }

    #[tokio::test]
    async fn the_relay_hub_checks_exactly_the_signed_request() {
        assert_eq!(
            selector("canRelay(address,address,address,bytes,uint256,uint256,uint256,uint256,bytes,bytes)"),
            "2b601747"
        );
        let request = relay_request();
        let mut signature = [0u8; 65];
        signature[0] = 0x11;
        signature[64] = 0x1b;
        let hub = Fake::new(|_, _, _| returned(&can_relay_reply(0)));
        assert_eq!(can_relay_via(&hub, &request, &signature).await.unwrap(), U256::ZERO);
        let [(from, to, data)] = <[Request; 1]>::try_from(hub.requests()).unwrap();
        assert_eq!((from, to), (None, RELAY_HUB));
        // abi.encode written out: relay, from, to, offset(data), fee, gas price, gas limit, nonce, offset(signature),
        // offset(approvalData), then data, signature (65 bytes in 3 words) and empty approval data.
        let expected = format!(
            "2b601747{}{SIGNER_WORD}{}{}{}{}{}{}{}{}{}{}{}{}{}",
            "000000000000000000000000ae700edfd9ab986395f3999fe11177b9903a52f1",
            "000000000000000000000000ab45c5a4b0c941a2f231c04c3f49182e1a254052",
            word(0x140),
            word(0),
            word(0),
            word(1_200_000),
            word(9),
            word(0x180),
            word(0x200),
            word(5) + "34ee9791aa" + &"00".repeat(27),
            word(65),
            "11".to_owned() + &"00".repeat(63),
            "1b".to_owned() + &"00".repeat(31),
            word(0),
        );
        assert_eq!(hex::encode(data), expected);

        let refused = Fake::new(|_, _, _| returned(&can_relay_reply(2)));
        assert_eq!(can_relay_via(&refused, &request, &signature).await.unwrap(), U256::from(2u8));
        let long = Fake::new(|_, _, _| returned(&(can_relay_reply(0) + &word(0))));
        assert!(matches!(can_relay_via(&long, &request, &signature).await, Err(RedeemError::Transport(_))));
        let bare = Fake::new(|_, _, _| returned(&word(0)));
        assert!(matches!(can_relay_via(&bare, &request, &signature).await, Err(RedeemError::Transport(_))));
        let reverted = Fake::new(|_, _, _| Ok(CallOutcome::Reverted("execution reverted".into())));
        assert!(matches!(can_relay_via(&reverted, &request, &signature).await, Err(RedeemError::Transport(_))));
    }

    /// An ABI `bytes[]` return of `items`.
    fn bytes_array(items: &[&[u8]]) -> String {
        let mut head = word(32) + &word(items.len() as u64);
        let mut tail = String::new();
        let mut at = items.len() * 32;
        for item in items {
            head += &word(at as u64);
            let padded = item.len().div_ceil(32) * 32;
            tail += &(word(item.len() as u64) + &hex::encode(item) + &"00".repeat(padded - item.len()));
            at += 32 + padded;
        }
        head + &tail
    }

    #[tokio::test]
    async fn the_proxy_test_run_goes_to_the_factory_from_the_signer() {
        let data = Bytes::from(vec![0x34, 0xee, 0x97, 0x91, 0x01]);
        let ok = Fake::new(|_, _, _| returned(&bytes_array(&[&[], &[]])));
        assert_eq!(proxy_test_run_via(&ok, SIGNER, &data, 2).await.unwrap(), Ok(()));
        assert_eq!(ok.requests(), vec![(Some(SIGNER), PROXY_FACTORY, data.to_vec())]);

        let reverted = Fake::new(|_, _, _| Ok(CallOutcome::Reverted("execution reverted".into())));
        assert_eq!(proxy_test_run_via(&reverted, SIGNER, &data, 2).await.unwrap(), Err("execution reverted".into()));
        for unexpected in [
            bytes_array(&[&[], &[1]]),
            bytes_array(&[&[]]),
            bytes_array(&[&[], &[], &[]]),
            bytes_array(&[&[], &[]]) + &word(0),
            String::new(),
        ] {
            let fake = Fake::new(move |_, _, _| returned(&unexpected));
            assert!(matches!(proxy_test_run_via(&fake, SIGNER, &data, 2).await, Err(RedeemError::Transport(_))));
        }
    }

    #[test]
    fn the_proxy_reads_can_run_on_a_spawned_task() {
        fn spawnable<T: Send + 'static>(_: &T) {}
        // Built, never polled: no request is sent.
        let request: &'static RelayRequest = Box::leak(Box::new(relay_request()));
        let data: &'static Bytes = Box::leak(Box::new(request.data.clone()));
        spawnable(&code(None, WALLET));
        spawnable(&hub_nonce(None, SIGNER));
        spawnable(&can_relay(None, request, &[0u8; 65]));
        spawnable(&proxy_test_run(None, SIGNER, data, 1));
        spawnable(&estimate_gas(None, SIGNER, PROXY_FACTORY, data));
    }

    #[test]
    fn the_safe_reads_can_run_on_a_spawned_task() {
        fn spawnable<T: Send + 'static>(_: &T) {}
        // Built, never polled: no request is sent.
        let tx = crate::redeem::safe::safe_tx(
            &[crate::redeem::relayer::Call { target: ROUTER, value: U256::ZERO, data: planned(0).data }],
            U256::ZERO,
        )
        .unwrap();
        spawnable(&safe_version(None, SAFE));
        spawnable(&safe_state(None, SAFE));
        spawnable(&safe_nonce(None, SAFE));
        let tx: &'static _ = Box::leak(Box::new(tx));
        spawnable(&safe_transaction_hash(None, SAFE, tx));
    }

    /// Read-only calls to Safe's own public 1.3.0 contracts on Polygon: the singleton answers `getTransactionHash`
    /// for itself as any Safe proxy does for its own address. Run by hand: `cargo test -- --ignored live_`.
    #[tokio::test]
    #[ignore = "reads Polygon"]
    async fn live_the_safe_1_3_0_singleton_hashes_as_we_do() {
        use crate::redeem::{safe, SAFE_MULTISEND};
        const SINGLETON: Address = address!("0xd9Db270c1B5E3Bd161E8c8503c55cEABeE709552");
        // (Its getOwners() hits an invalid opcode: the singleton has no owner list, so safe_state can't read it.)
        assert_eq!(safe_version(None, SINGLETON).await.unwrap().as_deref(), Some(safe::SAFE_VERSION));
        // MultiSend at its address is safe-deployments' MultiSend 1.3.0 (`codeHash`).
        let request = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "eth_getCode", "params": [SAFE_MULTISEND.to_string(), "latest"]
        });
        let reply: serde_json::Value = reqwest::Client::new()
            .post(wallet_detect::DEFAULT_RPC_URLS[0])
            .timeout(std::time::Duration::from_secs(10))
            .json(&request)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let code = hex::decode(reply["result"].as_str().unwrap().trim_start_matches("0x")).unwrap();
        assert_eq!(
            keccak256(code),
            alloy::primitives::b256!("0x0208282bd262360d0320862c5ac70f375f5ed3b9d89a83a615b4d398415bdc83")
        );
        for n in [1u64, 2, 15] {
            let calls: Vec<crate::redeem::relayer::Call> = (0..n)
                .map(|k| crate::redeem::relayer::Call { target: ROUTER, value: U256::ZERO, data: planned(k).data })
                .collect();
            let tx = safe::safe_tx(&calls, U256::from(n)).unwrap();
            assert_eq!(tx.to, if n == 1 { ROUTER } else { SAFE_MULTISEND });
            assert_eq!(safe_transaction_hash(None, SINGLETON, &tx).await.unwrap(), safe::digest(SINGLETON, &tx), "{n}");
        }
    }

    #[test]
    fn nothing_here_sends_a_transaction() {
        // No RPC method that sends a transaction (split so this test's own text doesn't match).
        let send = ["eth_", "send"].concat();
        assert!(!include_str!("chain.rs").contains(&send));
        assert!(!include_str!("../wallet_detect.rs").contains(&send));
    }
}

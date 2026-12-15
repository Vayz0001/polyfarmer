//! Read-only Polygon calls for a close-out: the wallet's state, position balances, payout previews, the Router
//! approval, a simulation of each planned `Router.redeem`, and transaction receipts.
//!
//! Every read is a public `eth_call` (or a receipt lookup) through [`wallet_detect`]: the configured RPC first, then
//! the public fallbacks, each request limited to 4 s. Nothing here signs or sends a transaction. The caller bounds the
//! whole set of reads.

use std::collections::HashMap;
use std::future::Future;

use alloy::primitives::{Address, B256, U256};
use alloy::sol_types::SolCall;
use futures_util::stream::{self, StreamExt, TryStreamExt};

use super::plan::{PlannedCall, PositionId, Simulation};
use super::{RedeemError, POSITION_MANAGER, ROUTER};
pub use crate::wallet_detect::ReceiptStatus;
use crate::wallet_detect::{self, CallOutcome};

alloy::sol! {
    interface IDepositWallet {
        function owner() external view returns (address);
        /// When the wallet was paused (Unix seconds), 0 if it isn't.
        function paused() external view returns (uint256);
        function nonce() external view returns (uint256);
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

/// The receipt of `tx`; `None` while it isn't mined.
pub async fn receipt(rpc: Option<&str>, tx: B256) -> Result<Option<ReceiptStatus>, RedeemError> {
    wallet_detect::eth_get_transaction_receipt(rpc, tx).await.map_err(|e| read_error("the transaction receipt", &e))
}

async fn wallet_state_via(t: &impl EthCall, wallet: Address) -> Result<WalletState, RedeemError> {
    let (owner, paused, nonce) = futures_util::try_join!(
        read(t, wallet, IDepositWallet::ownerCall {}, "the wallet's owner"),
        read(t, wallet, IDepositWallet::pausedCall {}, "the wallet's pause state"),
        read(t, wallet, IDepositWallet::nonceCall {}, "the wallet's nonce"),
    )?;
    Ok(WalletState { owner, paused: !paused.is_zero(), nonce })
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

    #[test]
    fn nothing_here_sends_a_transaction() {
        // No RPC method that sends a transaction (split so this test's own text doesn't match).
        let send = ["eth_", "send"].concat();
        assert!(!include_str!("chain.rs").contains(&send));
        assert!(!include_str!("../wallet_detect.rs").contains(&send));
    }
}

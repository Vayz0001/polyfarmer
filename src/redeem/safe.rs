//! The Gnosis Safe envelope of a close-out batch: what Polymarket's relayer runs from a Polymarket Safe (v1.3.0, the
//! bot's signer its one owner).
//!
//! Written from Polymarket's own clients (builder-relayer-client `src/builder/safe.ts`, `src/encode/safe.ts`,
//! `src/utils/index.ts`; py-builder-relayer-client `builder/safe.py`, `encode/safe.py`, `signer.py`) and
//! GnosisSafe.sol v1.3.0, and tested against their vectors:
//! - one call goes to its own target as a Call; two or more go to MultiSend 1.3.0 as one DelegateCall of
//!   `multiSend(packed calls)`, so they run in order from the Safe and revert together;
//! - the owner signs the `SafeTx` EIP-712 digest (a domain of chainId and the Safe only) with eth_sign: the 32 digest
//!   bytes under the "\x19Ethereum Signed Message:\n32" prefix, then v raised by 4 (27/28 to 31/32), which tells the
//!   Safe's `checkSignatures` to apply that prefix itself. Safe 1.3.0 would also take a plain signature of the digest
//!   (v 27/28); eth_sign is used because Polymarket's clients sign that way, so the relayer sees what it always sees;
//! - no refund: safeTxGas, baseGas and gasPrice 0, gasToken and refundReceiver the zero address. With safeTxGas and
//!   gasPrice both 0 a failing inner call reverts the whole transaction (GS013): a batch runs whole or not at all.

use alloy::primitives::{b256, Address, Bytes, B256, U256};
use alloy::signers::local::PrivateKeySigner;
use alloy::signers::SignerSync as _;
use alloy::sol_types::{Eip712Domain, SolCall as _, SolEvent, SolStruct as _};
use serde::Serialize;

use super::relayer::Call;
use super::{RedeemError, POLYGON_CHAIN_ID, SAFE_MULTISEND};
use crate::wallet_detect::ReceiptLog;

/// `VERSION()` of the one Safe this envelope is written for.
pub const SAFE_VERSION: &str = "1.3.0";
/// GuardManager.sol `GUARD_STORAGE_SLOT`, keccak256("guard_manager.guard.address"): the Safe's transaction guard,
/// zero when none is set.
pub const GUARD_STORAGE_SLOT: B256 = b256!("0x4a204f620c8c5ccdca3fd54d003badd85ba500436a431f0cbda4f558c93c34c8");
/// `Enum.Operation.Call`.
const CALL: u8 = 0;
/// `Enum.Operation.DelegateCall`.
const DELEGATE_CALL: u8 = 1;

alloy::sol! {
    /// What a Safe owner signs (GnosisSafe.sol v1.3.0 `SAFE_TX_TYPEHASH`). `nonce` must equal the Safe's own.
    #[derive(Debug, PartialEq, Eq)]
    struct SafeTx {
        address to;
        uint256 value;
        bytes data;
        uint8 operation;
        uint256 safeTxGas;
        uint256 baseGas;
        uint256 gasPrice;
        address gasToken;
        address refundReceiver;
        uint256 nonce;
    }

    /// MultiSend.sol v1.3.0.
    interface IMultiSend {
        function multiSend(bytes transactions);
    }

    /// GnosisSafe.sol v1.3.0: emitted by `execTransaction` with the hash it checked the signatures against, once the
    /// transaction ran and its calls succeeded or failed.
    event ExecutionSuccess(bytes32 txHash, uint256 payment);
    event ExecutionFailure(bytes32 txHash, uint256 payment);
}

/// Topic 0 of [`ExecutionSuccess`].
pub const EXECUTION_SUCCESS: B256 = <ExecutionSuccess as SolEvent>::SIGNATURE_HASH;
/// Topic 0 of [`ExecutionFailure`].
pub const EXECUTION_FAILURE: B256 = <ExecutionFailure as SolEvent>::SIGNATURE_HASH;

/// What a Safe did with one of its transactions, as the logs of a mined transaction tell it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Execution {
    /// `ExecutionSuccess`: it ran, and its calls succeeded.
    Succeeded,
    /// `ExecutionFailure`: it ran, so its nonce is used, and its calls failed.
    Failed,
    /// Neither: it didn't run in that transaction.
    NotSeen,
}

/// The Safe transaction that makes `calls` at `nonce`, as Polymarket's clients build it. No calls is
/// [`RedeemError::NothingToClose`].
pub fn safe_tx(calls: &[Call], nonce: U256) -> Result<SafeTx, RedeemError> {
    let (to, value, data, operation) = match calls {
        [] => return Err(RedeemError::NothingToClose),
        [one] => (one.target, one.value, one.data.clone(), CALL),
        many => (SAFE_MULTISEND, U256::ZERO, multi_send_data(many), DELEGATE_CALL),
    };
    Ok(SafeTx {
        to,
        value,
        data,
        operation,
        safeTxGas: U256::ZERO,
        baseGas: U256::ZERO,
        gasPrice: U256::ZERO,
        gasToken: Address::ZERO,
        refundReceiver: Address::ZERO,
        nonce,
    })
}

/// What `logs` say `safe` did with its transaction of `digest`. Only the Safe's own event for exactly that hash
/// counts: emitted by `safe`, the event's topic alone (nothing in it is indexed), then the hash and the payment.
pub fn execution(logs: &[ReceiptLog], safe: Address, digest: B256) -> Execution {
    let emitted = |event: B256| {
        logs.iter().any(|log| {
            log.address == safe && log.topics == [event] && log.data.len() == 64 && log.data[..32] == digest[..]
        })
    };
    match (emitted(EXECUTION_SUCCESS), emitted(EXECUTION_FAILURE)) {
        (true, false) => Execution::Succeeded,
        (false, true) => Execution::Failed,
        // Neither, or both, which one Safe can't emit for one hash.
        _ => Execution::NotSeen,
    }
}

/// The log `execTransaction` emits from `emitter`: `topic`, then `hash` and a payment of 0. For tests.
#[cfg(test)]
pub(crate) fn execution_log(emitter: Address, topic: B256, hash: B256) -> ReceiptLog {
    let mut data = hash.to_vec();
    data.extend_from_slice(&[0u8; 32]);
    ReceiptLog { address: emitter, topics: vec![topic], data: data.into() }
}

/// `multiSend(transactions)` calldata, each call packed as MultiSend.sol reads it: operation (1 byte, a Call), target
/// (20), value (32), data length (32), data.
fn multi_send_data(calls: &[Call]) -> Bytes {
    let mut packed = Vec::with_capacity(calls.iter().map(|call| 85 + call.data.len()).sum());
    for call in calls {
        packed.push(CALL);
        packed.extend_from_slice(call.target.as_slice());
        packed.extend_from_slice(&call.value.to_be_bytes::<32>());
        packed.extend_from_slice(&U256::from(call.data.len()).to_be_bytes::<32>());
        packed.extend_from_slice(&call.data);
    }
    IMultiSend::multiSendCall { transactions: packed.into() }.abi_encode().into()
}

/// The Safe's EIP-712 domain: Polygon and the Safe itself, no name or version (GnosisSafe.sol
/// `DOMAIN_SEPARATOR_TYPEHASH`).
pub fn domain(safe: Address) -> Eip712Domain {
    alloy::sol_types::eip712_domain! {
        chain_id: POLYGON_CHAIN_ID,
        verifying_contract: safe,
    }
}

/// What the owner signs: `keccak256(0x1901 ‖ domainSeparator(safe) ‖ hashStruct(tx))`, the Safe's own
/// `getTransactionHash`.
pub fn digest(safe: Address, tx: &SafeTx) -> B256 {
    tx.eip712_signing_hash(&domain(safe))
}

/// The owner's signature over `digest` as the Safe checks it: eth_sign, packed r ‖ s ‖ v with v = 31 or 32. The key
/// never leaves `signer`.
pub fn sign(signer: &PrivateKeySigner, digest: B256) -> Result<[u8; 65], RedeemError> {
    let signature = signer
        .sign_message_sync(digest.as_slice())
        .map_err(|e| RedeemError::Transport(format!("couldn't sign the Safe transaction: {e}")))?;
    let mut packed = signature.as_bytes();
    let [.., v] = &mut packed;
    *v = match *v {
        // Raised by 4: the Safe's mark of an eth_sign signature.
        27 | 28 => *v + 4,
        other => return Err(RedeemError::Transport(format!("couldn't sign the Safe transaction: v = {other}"))),
    };
    Ok(packed)
}

/// The `/submit` body for a signed Safe transaction, in the field order of Polymarket's TypeScript client
/// (`buildSafeTransactionRequest`). Serialized once: these exact bytes are signed for the builder headers and sent.
pub fn submit_body(
    signer: Address,
    safe: Address,
    tx: &SafeTx,
    signature: &[u8; 65],
    metadata: &str,
) -> Result<String, RedeemError> {
    let body = SubmitBody {
        from: signer.to_checksum(None),
        to: tx.to.to_checksum(None),
        proxy_wallet: safe.to_checksum(None),
        data: alloy::hex::encode_prefixed(&tx.data),
        nonce: tx.nonce.to_string(),
        signature: alloy::hex::encode_prefixed(signature),
        signature_params: SignatureParams {
            gas_price: tx.gasPrice.to_string(),
            operation: tx.operation.to_string(),
            safe_txn_gas: tx.safeTxGas.to_string(),
            base_gas: tx.baseGas.to_string(),
            gas_token: tx.gasToken.to_checksum(None),
            refund_receiver: tx.refundReceiver.to_checksum(None),
        },
        kind: "SAFE",
        metadata,
    };
    serde_json::to_string(&body)
        .map_err(|e| RedeemError::Transport(format!("couldn't encode the Safe transaction: {e}")))
}

// Serialized in declaration order, which is the TypeScript client's.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SubmitBody<'a> {
    from: String,
    to: String,
    proxy_wallet: String,
    data: String,
    nonce: String,
    signature: String,
    signature_params: SignatureParams,
    #[serde(rename = "type")]
    kind: &'static str,
    metadata: &'a str,
}

/// `safeTxnGas` is the relayer's spelling.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SignatureParams {
    gas_price: String,
    operation: String,
    safe_txn_gas: String,
    base_gas: String,
    gas_token: String,
    refund_receiver: String,
}

#[cfg(test)]
mod tests {
    use alloy::primitives::{address, bytes, keccak256, Signature};
    use polymarket_client_sdk_v2::{derive_safe_wallet, POLYGON};

    use super::*;
    use crate::redeem::plan::redeem_calldata;
    use crate::redeem::ROUTER;

    // ---- Polymarket's vectors ----------------------------------------------------------------------------------
    // py-builder-relayer-client @ 4968df27 tests/encode/test_encode.py, tests/builder/test_safe.py and
    // tests/model/test_safe_tx.py; builder-relayer-client @ 9fe05143 tests/signatures/index.test.ts:107-135.

    /// Hardhat's account #0: a publicly known key, the one Polymarket's tests sign with.
    const VECTOR_KEY: B256 = b256!("0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80");
    const VECTOR_SIGNER: Address = address!("0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266");
    const VECTOR_SAFE: Address = address!("0xd93B25cb943D14d0d34FBaF01Fc93a0f8b5F6E47");
    const USDC: Address = address!("0x2791Bca1f2de4661ED88A30C99A7a9449Aa84174");
    /// `approve(CTF, max)` on USDC.
    const APPROVE: Bytes = bytes!("095ea7b30000000000000000000000004d97dcd97ec945f40cf65f87097ace5ea0476045ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff");
    /// test_encode.py: the multiSend data of two `APPROVE` calls ("Generated with Typescript client").
    const TWO_APPROVES: Bytes = bytes!("8d80ff0a00000000000000000000000000000000000000000000000000000000000000200000000000000000000000000000000000000000000000000000000000000132002791bca1f2de4661ed88a30c99a7a9449aa8417400000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000044095ea7b30000000000000000000000004d97dcd97ec945f40cf65f87097ace5ea0476045ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff002791bca1f2de4661ed88a30c99a7a9449aa8417400000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000044095ea7b30000000000000000000000004d97dcd97ec945f40cf65f87097ace5ea0476045ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff0000000000000000000000000000");
    /// test_safe.py `test_create_struct_hash`: `TWO_APPROVES` from `VECTOR_SAFE` at nonce 8.
    const TWO_APPROVES_DIGEST: B256 = b256!("0x06d5102c3e356b62a75f8203cd5ce7ab1fa8fdab33875ef621eee102220d90b8");
    /// test_safe.py `test_create_safe_signature`: eth_sign of `TWO_APPROVES_DIGEST` by `VECTOR_KEY`.
    const TWO_APPROVES_SIGNATURE: Bytes = bytes!("ad62657208a0d885f91bba7490de238741bf7c51eb792f00856171aafc9e012373156fb672e55d840733c8bf723ec458545fcd5749aa5e547f808c222e7e11701c");
    /// test_safe.py `test_create_packed_sig`: the same, v raised to 32.
    const TWO_APPROVES_PACKED: Bytes = bytes!("ad62657208a0d885f91bba7490de238741bf7c51eb792f00856171aafc9e012373156fb672e55d840733c8bf723ec458545fcd5749aa5e547f808c222e7e117020");
    /// index.test.ts:109: one `APPROVE` call from `VECTOR_SIGNER`'s Safe at nonce 0, packed.
    const ONE_APPROVE_PACKED: Bytes = bytes!("f368488355b0566e99eff3bccc35e98b77d8f3a6e6866176188488c34f0305b07e4a4c600c7a1592e4ac1e96b5887ebff2cb26987a3ad501006b39944df098c21f");

    fn vector_signer() -> PrivateKeySigner {
        PrivateKeySigner::from_bytes(&VECTOR_KEY).unwrap()
    }

    fn approve() -> Call {
        Call { target: USDC, value: U256::ZERO, data: APPROVE }
    }

    #[test]
    fn the_vector_key_and_safe_are_the_ones_polymarket_s_tests_name() {
        assert_eq!(vector_signer().address(), VECTOR_SIGNER);
        // The Safe of test_safe.py is the one Polymarket's factory makes for that signer.
        assert_eq!(derive_safe_wallet(VECTOR_SIGNER, POLYGON), Some(VECTOR_SAFE));
    }

    #[test]
    fn two_calls_are_one_multi_send_delegate_call_as_in_test_encode() {
        let tx = safe_tx(&[approve(), approve()], U256::from(8u64)).unwrap();
        assert_eq!(tx.to, address!("0xA238CBeb142c10Ef7Ad8442C6D1f9E89e07e7761"));
        assert_eq!(tx.to, SAFE_MULTISEND);
        assert_eq!(tx.value, U256::ZERO);
        assert_eq!(tx.operation, 1);
        assert_eq!(tx.data, TWO_APPROVES);
        assert_eq!(hex::encode(&keccak256("multiSend(bytes)")[..4]), "8d80ff0a");
    }

    #[test]
    fn one_call_goes_to_its_own_target_as_a_call() {
        let call =
            Call { target: ROUTER, value: U256::ZERO, data: redeem_calldata(Default::default(), 1, U256::from(5u8)) };
        let tx = safe_tx(std::slice::from_ref(&call), U256::from(3u8)).unwrap();
        assert_eq!(
            (tx.to, tx.value, &tx.data, tx.operation, tx.nonce),
            (ROUTER, U256::ZERO, &call.data, 0, U256::from(3u8))
        );
        assert!(matches!(safe_tx(&[], U256::ZERO), Err(RedeemError::NothingToClose)));
    }

    #[test]
    fn there_is_no_refund_and_no_gas_limit() {
        for calls in [vec![approve()], vec![approve(); 15]] {
            let tx = safe_tx(&calls, U256::from(8u64)).unwrap();
            assert_eq!((tx.safeTxGas, tx.baseGas, tx.gasPrice), (U256::ZERO, U256::ZERO, U256::ZERO));
            assert_eq!((tx.gasToken, tx.refundReceiver), (Address::ZERO, Address::ZERO));
        }
    }

    #[test]
    fn the_types_are_gnosis_safe_1_3_0_s() {
        // GnosisSafe.sol v1.3.0 SAFE_TX_TYPEHASH and DOMAIN_SEPARATOR_TYPEHASH.
        let safe_tx_type = "SafeTx(address to,uint256 value,bytes data,uint8 operation,uint256 safeTxGas,uint256 \
                            baseGas,uint256 gasPrice,address gasToken,address refundReceiver,uint256 nonce)";
        assert_eq!(SafeTx::eip712_encode_type(), safe_tx_type);
        assert_eq!(
            keccak256(safe_tx_type),
            b256!("0xbb8310d486368db6bd6f849402fdd73ad53d316b5a4b2644ad6efe0f941286d8")
        );
        let domain_type = "EIP712Domain(uint256 chainId,address verifyingContract)";
        assert_eq!(keccak256(domain_type), b256!("0x47e79534a245952e8b16893a336b85a3d9ea9fa8c573f3d803afb92a79469218"));
        // domainSeparator() = keccak256(abi.encode(DOMAIN_SEPARATOR_TYPEHASH, chainId, this)), written out.
        let mut encoded = keccak256(domain_type).to_vec();
        encoded.extend_from_slice(&U256::from(137u64).to_be_bytes::<32>());
        encoded.extend_from_slice(VECTOR_SAFE.into_word().as_slice());
        assert_eq!(domain(VECTOR_SAFE).separator(), keccak256(encoded));
        assert_eq!(keccak256("guard_manager.guard.address"), GUARD_STORAGE_SLOT);
    }

    #[test]
    fn the_execution_events_are_gnosis_safe_1_3_0_s() {
        // GnosisSafe.sol v1.3.0: `event ExecutionSuccess(bytes32 txHash, uint256 payment)` and its failure twin, no
        // field indexed: the hash is the first word of the data.
        let success = keccak256("ExecutionSuccess(bytes32,uint256)");
        let failure = keccak256("ExecutionFailure(bytes32,uint256)");
        assert_eq!(success, b256!("0x442e715f626346e8c54381002da614f62bee8d27386535b2521ec8540898556e"));
        assert_eq!(failure, b256!("0x23428b18acfb3ea64b08dc0c1d296ea9c09702c09083ca5272e64d115b687d23"));
        assert_eq!(EXECUTION_SUCCESS, success);
        assert_eq!(EXECUTION_FAILURE, failure);
    }

    #[test]
    fn only_the_safe_s_own_event_for_the_digest_says_what_it_did() {
        let (safe, digest) = (VECTOR_SAFE, TWO_APPROVES_DIGEST);
        let ran = execution_log(safe, EXECUTION_SUCCESS, digest);
        let failed = execution_log(safe, EXECUTION_FAILURE, digest);
        let noise = ReceiptLog { address: USDC, topics: vec![B256::repeat_byte(1)], data: Bytes::new() };
        assert_eq!(execution(&[noise.clone(), ran.clone()], safe, digest), Execution::Succeeded);
        assert_eq!(execution(&[failed.clone(), noise.clone()], safe, digest), Execution::Failed);
        assert_eq!(execution(&[], safe, digest), Execution::NotSeen);
        assert_eq!(execution(&[noise], safe, digest), Execution::NotSeen);

        let mut extra_topic = ran.clone();
        extra_topic.topics.push(digest);
        let mut short = ran.clone();
        short.data = Bytes::copy_from_slice(&ran.data[..63]);
        let mut long = ran.clone();
        long.data = [ran.data.as_ref(), &[0u8; 32]].concat().into();
        for other in [
            execution_log(USDC, EXECUTION_SUCCESS, digest),
            execution_log(safe, EXECUTION_SUCCESS, B256::repeat_byte(0x06)),
            execution_log(safe, keccak256("ExecutionFromModuleSuccess(address)"), digest),
            ReceiptLog { address: safe, topics: Vec::new(), data: ran.data.clone() },
            extra_topic,
            short,
            long,
        ] {
            assert_eq!(execution(std::slice::from_ref(&other), safe, digest), Execution::NotSeen, "{other:?}");
        }
        // Both for one digest can't come from one Safe: neither is believed.
        assert_eq!(execution(&[ran, failed], safe, digest), Execution::NotSeen);
    }

    #[test]
    fn the_digest_is_test_safe_py_s() {
        let tx = safe_tx(&[approve(), approve()], U256::from(8u64)).unwrap();
        assert_eq!(digest(VECTOR_SAFE, &tx), TWO_APPROVES_DIGEST);
    }

    #[test]
    fn the_signature_is_test_safe_py_s_with_v_raised_by_4() {
        let signer = vector_signer();
        // The eth_sign signature itself, then the packed form the Safe reads.
        let plain = signer.sign_message_sync(TWO_APPROVES_DIGEST.as_slice()).unwrap();
        assert_eq!(plain.as_bytes().as_slice(), TWO_APPROVES_SIGNATURE.as_ref());
        assert_eq!(sign(&signer, TWO_APPROVES_DIGEST).unwrap().as_slice(), TWO_APPROVES_PACKED.as_ref());
    }

    /// Read-only, on Polygon: Polymarket's vector Safe hashes test_safe.py's transaction as the vector and the bot do,
    /// and the singleton Polymarket's Safe factory clones is Safe 1.3.0 and hashes batches as the bot does. (The
    /// vector Safe itself now runs Safe 1.4.1, whose `SafeTx` hash is the same: its owner key is public, and someone
    /// moved it to another singleton.) Run by hand: `cargo test -- --ignored live_`.
    #[tokio::test]
    #[ignore = "reads Polygon"]
    async fn live_the_vector_safe_and_polymarket_s_safe_singleton_hash_as_we_do() {
        use crate::redeem::chain;
        use crate::wallet_detect::{eth_call_any, CallOutcome};
        const SAFE_FACTORY: Address = address!("0xaacFeEa03eb1561C4e67d661e40682Bd20E3541b");
        const FACTORY_SINGLETON: Address = address!("0xE51abdf814f8854941b9Fe8e3A4F65CAB4e7A4a8");

        let tx = safe_tx(&[approve(), approve()], U256::from(8u64)).unwrap();
        let theirs = chain::safe_transaction_hash(None, VECTOR_SAFE, &tx).await.unwrap();
        assert_eq!(theirs, TWO_APPROVES_DIGEST);
        assert_eq!(theirs, digest(VECTOR_SAFE, &tx));

        let master_copy = eth_call_any(None, None, SAFE_FACTORY, &keccak256("masterCopy()")[..4]).await.unwrap();
        let CallOutcome::Returned(word) = master_copy else { panic!("masterCopy() reverted: {master_copy:?}") };
        assert_eq!(word, FACTORY_SINGLETON.into_word().to_vec());
        assert_eq!(chain::safe_version(None, FACTORY_SINGLETON).await.unwrap().as_deref(), Some(SAFE_VERSION));
        for calls in [vec![approve()], vec![approve(), approve()], vec![approve(); 15]] {
            let tx = safe_tx(&calls, U256::from(calls.len())).unwrap();
            let theirs = chain::safe_transaction_hash(None, FACTORY_SINGLETON, &tx).await.unwrap();
            assert_eq!(theirs, digest(FACTORY_SINGLETON, &tx), "{} calls", calls.len());
        }
    }

    #[test]
    fn one_call_from_the_derived_safe_signs_as_index_test_ts() {
        let safe = derive_safe_wallet(VECTOR_SIGNER, POLYGON).unwrap();
        let tx = safe_tx(&[approve()], U256::ZERO).unwrap();
        assert_eq!(sign(&vector_signer(), digest(safe, &tx)).unwrap().as_slice(), ONE_APPROVE_PACKED.as_ref());
    }

    /// GnosisSafe.sol `checkNSignatures` for v > 30: ecrecover(keccak256("\x19Ethereum Signed Message:\n32" ‖ dataHash),
    /// v - 4, r, s) must be the owner.
    #[test]
    fn the_safe_recovers_the_owner_from_the_packed_signature() {
        for _ in 0..4 {
            let signer = PrivateKeySigner::random();
            let tx = safe_tx(&[approve(), approve()], U256::from(8u64)).unwrap();
            let hash = digest(VECTOR_SAFE, &tx);
            let packed = sign(&signer, hash).unwrap();
            let [.., v] = packed;
            assert!(matches!(v, 31 | 32), "v = {v}");
            let mut prefixed = b"\x19Ethereum Signed Message:\n32".to_vec();
            prefixed.extend_from_slice(hash.as_slice());
            let mut as_signed = packed;
            let [.., last] = &mut as_signed;
            *last -= 4;
            let recovered = Signature::try_from(as_signed.as_slice()).unwrap();
            assert_eq!(recovered.recover_address_from_prehash(&keccak256(prefixed)).unwrap(), signer.address());
            // A plain signature of the digest is not what the Safe checks.
            assert_ne!(recovered.recover_address_from_prehash(&hash).ok(), Some(signer.address()));
        }
    }

    #[test]
    fn every_field_of_the_safe_tx_is_signed() {
        let base_tx = safe_tx(&[approve(), approve()], U256::from(8u64)).unwrap();
        let base = digest(VECTOR_SAFE, &base_tx);
        let changes: [fn(&mut SafeTx); 10] = [
            |t| t.to = ROUTER,
            |t| t.value = U256::from(1u8),
            |t| t.data = APPROVE,
            |t| t.operation = 0,
            |t| t.safeTxGas = U256::from(1u8),
            |t| t.baseGas = U256::from(1u8),
            |t| t.gasPrice = U256::from(1u8),
            |t| t.gasToken = USDC,
            |t| t.refundReceiver = USDC,
            |t| t.nonce = U256::from(9u8),
        ];
        for change in changes {
            let mut tx = safe_tx(&[approve(), approve()], U256::from(8u64)).unwrap();
            change(&mut tx);
            assert_ne!(digest(VECTOR_SAFE, &tx), base, "{tx:?}");
        }
        assert_ne!(digest(ROUTER, &base_tx), base, "another Safe");
    }

    // ---- Submit body ---------------------------------------------------------------------------------------------
    const METADATA: &str = "Redeem resolved positions";

    /// The 15 redeem calls of a full batch: condition byte `k`, outcome `k % 2`, (k + 1) shares.
    fn redeems(n: u8) -> Vec<Call> {
        (0..n)
            .map(|k| {
                let mut condition = alloy::primitives::FixedBytes::<31>::repeat_byte(0xab);
                condition.0[30] = k;
                Call {
                    target: ROUTER,
                    value: U256::ZERO,
                    data: redeem_calldata(condition, k % 2, U256::from(1_000_000u64 * u64::from(k + 1))),
                }
            })
            .collect()
    }

    /// r = 1, s = 2, v = 32.
    fn fixed_signature() -> [u8; 65] {
        let mut sig = [0u8; 65];
        sig[31] = 1;
        sig[63] = 2;
        sig[64] = 32;
        sig
    }

    #[test]
    fn a_one_call_submit_body_matches_the_typescript_client_byte_for_byte() {
        // buildSafeTransactionRequest: from, to, proxyWallet, data, nonce, signature, signatureParams (gasPrice,
        // operation, safeTxnGas, baseGas, gasToken, refundReceiver), type, metadata.
        let calls = redeems(1);
        let tx = safe_tx(&calls, U256::from(42u64)).unwrap();
        let expected = concat!(
            r#"{"from":"0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266","#,
            r#""to":"0x12121212006e4CD160D18e3f00711DA5c3372600","#,
            r#""proxyWallet":"0xd93B25cb943D14d0d34FBaF01Fc93a0f8b5F6E47","#,
            r#""data":"0xd217a3cc"#,
            "abababababababababababababababababababababababababababababab0000",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "00000000000000000000000000000000000000000000000000000000000f4240",
            r#"","nonce":"42","#,
            r#""signature":"0x"#,
            "0000000000000000000000000000000000000000000000000000000000000001",
            "0000000000000000000000000000000000000000000000000000000000000002",
            r#"20","#,
            r#""signatureParams":{"gasPrice":"0","operation":"0","safeTxnGas":"0","baseGas":"0","#,
            r#""gasToken":"0x0000000000000000000000000000000000000000","#,
            r#""refundReceiver":"0x0000000000000000000000000000000000000000"},"#,
            r#""type":"SAFE","metadata":"Redeem resolved positions"}"#,
        );
        let body = submit_body(VECTOR_SIGNER, VECTOR_SAFE, &tx, &fixed_signature(), METADATA).unwrap();
        assert_eq!(body, expected);
    }

    #[test]
    fn a_full_batch_submit_body_is_one_multi_send_byte_for_byte() {
        let calls = redeems(15);
        let tx = safe_tx(&calls, U256::from(42u64)).unwrap();
        // MultiSend.sol's packing written out per call, then abi.encode(bytes) after the selector.
        let mut packed = String::new();
        for (k, call) in calls.iter().enumerate() {
            assert_eq!(call.data.len(), 100);
            packed += &format!("0012121212006e4cd160d18e3f00711da5c3372600{:064x}{:064x}", 0, 100);
            packed += &format!("d217a3cc{}{k:02x}00{:064x}{:064x}", "ab".repeat(30), k % 2, 1_000_000 * (k + 1));
        }
        let packed_len = 15 * (85 + 100);
        assert_eq!(packed.len(), packed_len * 2);
        let padding = "00".repeat((32 - packed_len % 32) % 32);
        let data = format!("0x8d80ff0a{:064x}{:064x}{packed}{padding}", 32, packed_len);
        let expected = format!(
            concat!(
                r#"{{"from":"0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266","#,
                r#""to":"0xA238CBeb142c10Ef7Ad8442C6D1f9E89e07e7761","#,
                r#""proxyWallet":"0xd93B25cb943D14d0d34FBaF01Fc93a0f8b5F6E47","#,
                r#""data":"{data}","nonce":"42","#,
                r#""signature":"0x"#,
                "0000000000000000000000000000000000000000000000000000000000000001",
                "0000000000000000000000000000000000000000000000000000000000000002",
                r#"20","#,
                r#""signatureParams":{{"gasPrice":"0","operation":"1","safeTxnGas":"0","baseGas":"0","#,
                r#""gasToken":"0x0000000000000000000000000000000000000000","#,
                r#""refundReceiver":"0x0000000000000000000000000000000000000000"}},"#,
                r#""type":"SAFE","metadata":"Redeem resolved positions"}}"#,
            ),
            data = data
        );
        let body = submit_body(VECTOR_SIGNER, VECTOR_SAFE, &tx, &fixed_signature(), METADATA).unwrap();
        assert_eq!(body, expected);
    }

    #[test]
    fn the_metadata_is_escaped() {
        let tx = safe_tx(&redeems(2), U256::ZERO).unwrap();
        let metadata = "a \"quoted\"\nline";
        let body = submit_body(VECTOR_SIGNER, VECTOR_SAFE, &tx, &fixed_signature(), metadata).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["metadata"], metadata);
        assert_eq!(parsed["signatureParams"]["operation"], "1");
    }
}

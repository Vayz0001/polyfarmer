//! The Polymarket Proxy wallet envelope of a close-out batch: what Polymarket's relayer runs from the Proxy wallet
//! ("email / Magic" accounts) that Polymarket's proxy factory made for the bot's signer.
//!
//! Written from Polymarket's own clients (builder-relayer-client `src/builder/proxy.ts`, `src/encode/proxy.ts`,
//! `src/client.ts`; py-builder-relayer-client `builder/proxy.py`, `encode/proxy.py`), the contracts they call
//! (ProxyWalletFactory and ProxyWallet of Polymarket's proxy-factories, the GSN v1 RelayHub), and tested against
//! their vectors:
//! - a batch is one call to the factory, `proxy(calls)`, each call a CALL (type code 1) to the Router with no value.
//!   The factory runs them from the signer's Proxy wallet, in order, and one failing call reverts them all;
//! - the signer signs the relay hub's request hash, keccak256("rlx:" ‖ from ‖ to ‖ data ‖ fee ‖ gas price ‖ gas
//!   limit ‖ nonce ‖ hub ‖ relay), with personal_sign: the 32 hash bytes under the "\x19Ethereum Signed
//!   Message:\n32" prefix, v 27/28. Fee and gas price are 0 (Polymarket pays), the nonce is the hub's for the signer,
//!   and the relay is the one Polymarket's relayer names for this request. Nothing in it expires;
//! - a relayed call can fail inside a mined transaction that succeeded, so only the hub's own `TransactionRelayed`
//!   with status OK, together with the position transfers of exactly the batch's calls, proves the batch ran; and
//!   only in a transaction in which a relay asks the hub to run the batch's calls for the signer at the batch's
//!   nonce, signed with the signer's key ([`relays`]).

use alloy::primitives::{address, keccak256, Address, Bytes, Signature, B256, U256};
use alloy::signers::local::PrivateKeySigner;
use alloy::signers::SignerSync as _;
use alloy::sol_types::{SolCall as _, SolEvent};
use serde::Serialize;

use super::relayer::Call;
use super::{RedeemError, POSITION_MANAGER, ROUTER};
use crate::wallet_detect::{ReceiptLog, SentTx};

/// Polymarket's ProxyWalletFactory on Polygon: the `to` of every Proxy relayer request.
pub const PROXY_FACTORY: Address = address!("0xaB45c5A4B0c941a2F231C04C3f49182e1A254052");
/// The GSN v1 RelayHub the factory takes relayed calls from (its `getHubAddr()`).
pub const RELAY_HUB: Address = address!("0xD216153c06E857cD7f72665E0aF1d7D82172F494");
/// The runtime code of every Proxy wallet the factory makes: the EIP-1167 minimal proxy of its wallet
/// implementation 0x44e999d5c2f66ef0861317f9a4805ac2e90aeb4f (the factory's `getImplementation()`).
pub const PROXY_RUNTIME: [u8; 45] = alloy::primitives::hex!(
    "363d3d373d3d3d363d7344e999d5c2f66ef0861317f9a4805ac2e90aeb4f5af43d82803e903d91602b57fd5bf3"
);
/// The most gas the bot signs for one relayed batch. A full batch of 15 redeems needs about 1.3M with the margin
/// ([`gas_limit`]): relayed 15-redeem batches through this hub and factory have used 1.17M gas in all. Polymarket's
/// relayer has been seen to relay limits of 6.25M.
pub const GAS_LIMIT_CEILING: u64 = 3_000_000;
/// The relay hub's fee and gas price for the request: 0, Polymarket pays.
pub const TRANSACTION_FEE: U256 = U256::ZERO;
pub const GAS_PRICE: U256 = U256::ZERO;
/// No transaction costs less than this; an estimate below it isn't one.
const MIN_GAS: u64 = 21_000;
/// ProxyWalletLib.sol `CallType.CALL`.
const CALL: u8 = 1;

alloy::sol! {
    /// ProxyWalletLib.sol: one call the Proxy wallet makes.
    #[derive(Debug, PartialEq, Eq)]
    struct ProxyCall {
        uint8 typeCode;
        address to;
        uint256 value;
        bytes data;
    }

    /// ProxyWalletFactory.sol: runs `calls` from the caller's Proxy wallet (the signer's, when the relay hub calls it
    /// for the signer), with each call's return data.
    function proxy(ProxyCall[] calls) payable returns (bytes[] returnValues);

    /// GSN v1 RelayHub.sol (IRelayHub): emitted by `relayCall` once it ran the call, the request's nonce used, with
    /// the call's `RelayCallStatus` (0 OK; 1 RelayedCallFailed, 2 PreRelayedFailed, 3 PostRelayedFailed and
    /// 4 RecipientBalanceChanged all undo the call).
    event TransactionRelayed(
        address indexed relay,
        address indexed from,
        address indexed to,
        bytes4 selector,
        uint8 status,
        uint256 charge
    );

    /// GSN v1 RelayHub.sol: emitted by `relayCall` instead when `canRelay` refused the request. Nothing ran and the
    /// nonce is unused.
    event CanRelayFailed(address indexed relay, address indexed from, address indexed to, bytes4 selector, uint256 reason);

    /// ERC-1155, as the PositionManager emits it: `Router.redeem` moves the redeemed position out of the wallet.
    event TransferSingle(address indexed operator, address indexed from, address indexed to, uint256 id, uint256 value);

    /// GSN v1 RelayHub.sol: what a relay (the transaction's sender) calls to have the hub relay `from`'s signed call
    /// of `encodedFunction` on `recipient`.
    #[derive(Debug, PartialEq, Eq)]
    function relayCall(
        address from,
        address recipient,
        bytes encodedFunction,
        uint256 transactionFee,
        uint256 gasPrice,
        uint256 gasLimit,
        uint256 nonce,
        bytes signature,
        bytes approvalData
    );
}

/// Topic 0 of [`TransactionRelayed`].
pub const TRANSACTION_RELAYED: B256 = <TransactionRelayed as SolEvent>::SIGNATURE_HASH;
/// Topic 0 of [`CanRelayFailed`].
pub const CAN_RELAY_FAILED: B256 = <CanRelayFailed as SolEvent>::SIGNATURE_HASH;
/// Topic 0 of [`TransferSingle`].
pub const TRANSFER_SINGLE: B256 = <TransferSingle as SolEvent>::SIGNATURE_HASH;

/// The factory's `proxy(calls)` calldata for a batch, as Polymarket's clients encode it. No calls is
/// [`RedeemError::NothingToClose`].
pub fn proxy_data(calls: &[Call]) -> Result<Bytes, RedeemError> {
    if calls.is_empty() {
        return Err(RedeemError::NothingToClose);
    }
    let calls = calls
        .iter()
        .map(|call| ProxyCall { typeCode: CALL, to: call.target, value: call.value, data: call.data.clone() })
        .collect();
    Ok(proxyCall { calls }.abi_encode().into())
}

/// The gas limit the bot signs for a batch Polygon estimates at `estimate`: a fifth more, for state that moves
/// before the batch runs. (The estimate is of the signer calling the factory itself, which also pays for the
/// transaction's own base cost and calldata; the hub gives the call the gas limit alone.) Refused over
/// [`GAS_LIMIT_CEILING`], and for an estimate no transaction could have.
pub fn gas_limit(estimate: u64) -> Result<U256, RedeemError> {
    if estimate < MIN_GAS {
        return Err(RedeemError::Transport(format!(
            "Polygon's gas estimate for the batch is {estimate}, too low to be one"
        )));
    }
    let needed = estimate.saturating_add(estimate / 5);
    if needed > GAS_LIMIT_CEILING {
        return Err(RedeemError::ProxyGasOverCeiling { needed, ceiling: GAS_LIMIT_CEILING });
    }
    Ok(U256::from(needed))
}

/// What the signer signs for one relayed batch, field for field what the relay hub checks the signature against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayRequest {
    /// The signer.
    pub from: Address,
    /// [`proxy_data`] of the batch, to [`PROXY_FACTORY`].
    pub data: Bytes,
    pub gas_limit: U256,
    /// The hub's nonce for `from`.
    pub nonce: U256,
    /// The relay Polymarket's relayer named for this request.
    pub relay: Address,
}

impl RelayRequest {
    /// RelayHub.sol `canRelay`'s hash: keccak256 of "rlx:", from, the factory, the data, the fee, the gas price,
    /// the gas limit and the nonce (32 bytes each), the hub and the relay, packed.
    pub fn hash(&self) -> B256 {
        let mut packed = Vec::with_capacity(4 + 20 + 20 + self.data.len() + 4 * 32 + 20 + 20);
        packed.extend_from_slice(b"rlx:");
        packed.extend_from_slice(self.from.as_slice());
        packed.extend_from_slice(PROXY_FACTORY.as_slice());
        packed.extend_from_slice(&self.data);
        packed.extend_from_slice(&TRANSACTION_FEE.to_be_bytes::<32>());
        packed.extend_from_slice(&GAS_PRICE.to_be_bytes::<32>());
        packed.extend_from_slice(&self.gas_limit.to_be_bytes::<32>());
        packed.extend_from_slice(&self.nonce.to_be_bytes::<32>());
        packed.extend_from_slice(RELAY_HUB.as_slice());
        packed.extend_from_slice(self.relay.as_slice());
        keccak256(packed)
    }
}

/// The signer's signature of `request` as the relay hub checks it: personal_sign of the 32-byte hash, packed
/// r ‖ s ‖ v with v = 27 or 28. The key never leaves `signer`.
pub fn sign(signer: &PrivateKeySigner, request: &RelayRequest) -> Result<[u8; 65], RedeemError> {
    let signature = signer
        .sign_message_sync(request.hash().as_slice())
        .map_err(|e| RedeemError::Transport(format!("couldn't sign the relayed batch: {e}")))?;
    let packed = signature.as_bytes();
    match packed {
        [.., 27 | 28] => Ok(packed),
        [.., other] => Err(RedeemError::Transport(format!("couldn't sign the relayed batch: v = {other}"))),
    }
}

/// The `/submit` body for a signed relayed batch, in the field order of Polymarket's TypeScript client
/// (`buildProxyTransactionRequest`). Serialized once: these exact bytes are signed for the builder headers and sent.
pub fn submit_body(
    request: &RelayRequest,
    proxy_wallet: Address,
    signature: &[u8; 65],
    metadata: &str,
) -> Result<String, RedeemError> {
    let body = SubmitBody {
        from: request.from.to_checksum(None),
        to: PROXY_FACTORY.to_checksum(None),
        proxy_wallet: proxy_wallet.to_checksum(None),
        data: alloy::hex::encode_prefixed(&request.data),
        nonce: request.nonce.to_string(),
        signature: alloy::hex::encode_prefixed(signature),
        signature_params: SignatureParams {
            gas_price: GAS_PRICE.to_string(),
            gas_limit: request.gas_limit.to_string(),
            relayer_fee: TRANSACTION_FEE.to_string(),
            relay_hub: RELAY_HUB.to_checksum(None),
            // As the relayer gives it and Polymarket's clients pass it on: lower-case.
            relay: alloy::hex::encode_prefixed(request.relay),
        },
        kind: "PROXY",
        metadata,
    };
    serde_json::to_string(&body).map_err(|e| RedeemError::Transport(format!("couldn't encode the relayed batch: {e}")))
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

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SignatureParams {
    gas_price: String,
    gas_limit: String,
    relayer_fee: String,
    relay_hub: String,
    relay: String,
}

/// Whether `tx` is a relay asking the hub to run `data` on the factory for `signer` at hub nonce `nonce`, signed with
/// `signer`'s key: a call of the hub's `relayCall`, its input exactly that call's encoding, from `signer` to the
/// factory with `data`, no fee, no gas price and `nonce`, and a signature that recovers to `signer` over that request
/// with the call's gas limit and the transaction's sender as the relay. The job file keeps neither the gas limit nor
/// the relay, so of those only that `signer`'s key signed them is proven. The approval data is the relay's, not
/// signed, and the factory doesn't read it.
pub fn relays(tx: &SentTx, signer: Address, data: &Bytes, nonce: U256) -> bool {
    if tx.to != Some(RELAY_HUB) {
        return false;
    }
    let Ok(call) = relayCallCall::abi_decode_validate(&tx.input) else { return false };
    if call.abi_encode() != tx.input.as_ref() {
        return false;
    }
    let request = RelayRequest { from: signer, data: data.clone(), gas_limit: call.gasLimit, nonce, relay: tx.from };
    call.from == signer
        && call.recipient == PROXY_FACTORY
        && call.encodedFunction == *data
        && call.transactionFee == TRANSACTION_FEE
        && call.gasPrice == GAS_PRICE
        && call.nonce == nonce
        && signed_by(&call.signature, &request, signer)
}

/// `signature` is `signer`'s of `request`, packed r ‖ s ‖ v with v 27 or 28 as [`sign`] makes it.
fn signed_by(signature: &[u8], request: &RelayRequest, signer: Address) -> bool {
    let Ok(packed) = <[u8; 65]>::try_from(signature) else { return false };
    if !matches!(packed, [.., 27 | 28]) {
        return false;
    }
    let recovered = Signature::try_from(packed.as_slice())
        .ok()
        .and_then(|signature| signature.recover_address_from_msg(request.hash().as_slice()).ok());
    recovered == Some(signer)
}

/// What the relay hub did with a relayed batch, as the logs of a mined transaction tell it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relayed {
    /// `TransactionRelayed` with status OK for the signer's call to the factory, and every call of the batch moved
    /// its position out of the wallet.
    Ran,
    /// `TransactionRelayed` with another status: the hub used the nonce and the calls were undone.
    CallsFailed,
    /// `CanRelayFailed`: the hub refused the request, so nothing ran and the nonce is unused.
    Refused,
    /// No hub event for the signer's call to the factory, more than one, one that doesn't read, or a run without
    /// exactly the batch's position transfers.
    NotSeen,
}

/// What `logs` say the relay hub did with `signer`'s relayed batch from `wallet` that redeems `positions` (position
/// id, amount).
pub fn relayed(logs: &[ReceiptLog], signer: Address, wallet: Address, positions: &[(U256, U256)]) -> Relayed {
    let events: Vec<HubEvent> = logs.iter().filter_map(|log| hub_event(log, signer)).collect();
    match events.as_slice() {
        [HubEvent::Relayed { status: 0 }] if moved(logs, wallet, positions) => Relayed::Ran,
        [HubEvent::Relayed { status: 0 }] => Relayed::NotSeen,
        [HubEvent::Relayed { .. }] => Relayed::CallsFailed,
        [HubEvent::Refused] => Relayed::Refused,
        // None, more than one (one relayed call per transaction), or one that doesn't read.
        _ => Relayed::NotSeen,
    }
}

/// A relay hub log about `signer`'s call to the factory.
enum HubEvent {
    Relayed {
        status: u8,
    },
    Refused,
    /// Its topics say it is about that call, but the rest isn't the hub's event for a `proxy` call.
    Unreadable,
}

/// `log` as the relay hub's event for `signer`'s call to the factory: emitted by the hub, its topic, any relay, the
/// signer and the factory, then data of the event's exact length that names the `proxy` function. `None` for any
/// other log.
fn hub_event(log: &ReceiptLog, signer: Address) -> Option<HubEvent> {
    let [topic, relay, from, to] = log.topics.as_slice() else { return None };
    let about_this_call = log.address == RELAY_HUB
        && [TRANSACTION_RELAYED, CAN_RELAY_FAILED].contains(topic)
        && *from == signer.into_word()
        && *to == PROXY_FACTORY.into_word();
    if !about_this_call {
        return None;
    }
    let relay_ok = relay[..12].iter().all(|b| *b == 0);
    // A bytes4 is one word, left-aligned.
    let names_proxy =
        |word: &[u8]| word.get(..4) == Some(&proxyCall::SELECTOR[..]) && word[4..].iter().all(|b| *b == 0);
    let event = match (*topic == TRANSACTION_RELAYED, log.data.as_ref()) {
        (true, data) if data.len() == 96 && relay_ok && names_proxy(&data[..32]) => {
            // RelayCallStatus, an enum: one byte in its word.
            match data[32..64].split_last() {
                Some((status, high)) if high.iter().all(|b| *b == 0) => HubEvent::Relayed { status: *status },
                _ => HubEvent::Unreadable,
            }
        }
        (false, data) if data.len() == 64 && relay_ok && names_proxy(&data[..32]) => HubEvent::Refused,
        _ => HubEvent::Unreadable,
    };
    Some(event)
}

/// The Router moved exactly `positions` (id, amount) out of `wallet`, each once, and nothing else of it: the
/// PositionManager's `TransferSingle` with the Router as operator and `wallet` as sender, per redeemed position.
fn moved(logs: &[ReceiptLog], wallet: Address, positions: &[(U256, U256)]) -> bool {
    let mut seen: Vec<(U256, U256)> = logs
        .iter()
        .filter(|log| {
            log.address == POSITION_MANAGER
                && log.topics.len() == 4
                && log.topics.first() == Some(&TRANSFER_SINGLE)
                && log.topics.get(1) == Some(&ROUTER.into_word())
                && log.topics.get(2) == Some(&wallet.into_word())
        })
        .map(|log| match log.data.as_ref() {
            data if data.len() == 64 => Some((U256::from_be_slice(&data[..32]), U256::from_be_slice(&data[32..]))),
            // The Router's transfer out of the wallet, unreadable: it can't be matched to the batch.
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default();
    let mut expected = positions.to_vec();
    seen.sort_unstable();
    expected.sort_unstable();
    !expected.is_empty() && seen == expected
}

/// The logs a relayed run of `signer`'s batch from `wallet` leaves when the hub's status for it is `status`: with
/// status 0, the Router's transfer of each of `positions` (id, amount) out of the wallet; then the hub's
/// `TransactionRelayed`. For tests.
#[cfg(test)]
pub(crate) fn relayed_run_logs(
    signer: Address,
    wallet: Address,
    positions: &[(U256, U256)],
    status: u8,
) -> Vec<ReceiptLog> {
    let transfer = |(id, amount): &(U256, U256)| ReceiptLog {
        address: POSITION_MANAGER,
        topics: vec![TRANSFER_SINGLE, ROUTER.into_word(), wallet.into_word(), Address::repeat_byte(0x10).into_word()],
        data: [id.to_be_bytes::<32>(), amount.to_be_bytes::<32>()].concat().into(),
    };
    let mut logs: Vec<ReceiptLog> = if status == 0 { positions.iter().map(transfer).collect() } else { Vec::new() };
    let mut data = proxyCall::SELECTOR.to_vec();
    data.extend_from_slice(&[0u8; 28]);
    data.extend_from_slice(&U256::from(status).to_be_bytes::<32>());
    data.extend_from_slice(&[0u8; 32]);
    logs.push(test_hub_log(TRANSACTION_RELAYED, signer, data));
    logs
}

/// The hub's `relayCall` of `request` signed with `signature`, as Polymarket's relay sends it. For tests.
#[cfg(test)]
pub(crate) fn relay_call(request: &RelayRequest, signature: &[u8; 65]) -> relayCallCall {
    relayCallCall {
        from: request.from,
        recipient: PROXY_FACTORY,
        encodedFunction: request.data.clone(),
        transactionFee: TRANSACTION_FEE,
        gasPrice: GAS_PRICE,
        gasLimit: request.gas_limit,
        nonce: request.nonce,
        signature: Bytes::copy_from_slice(signature),
        approvalData: Bytes::new(),
    }
}

/// `call` sent to the hub by `relay`. For tests.
#[cfg(test)]
pub(crate) fn sent_to_hub(relay: Address, call: &relayCallCall) -> SentTx {
    SentTx { from: relay, to: Some(RELAY_HUB), input: call.abi_encode().into() }
}

/// The hub's `CanRelayFailed` for `signer`'s batch, reason 2 (wrong nonce). For tests.
#[cfg(test)]
pub(crate) fn relay_refused_log(signer: Address) -> ReceiptLog {
    let mut data = proxyCall::SELECTOR.to_vec();
    data.extend_from_slice(&[0u8; 28]);
    data.extend_from_slice(&U256::from(2u8).to_be_bytes::<32>());
    test_hub_log(CAN_RELAY_FAILED, signer, data)
}

#[cfg(test)]
fn test_hub_log(topic: B256, signer: Address, data: Vec<u8>) -> ReceiptLog {
    let relay = Address::repeat_byte(0x4d);
    ReceiptLog {
        address: RELAY_HUB,
        topics: vec![topic, relay.into_word(), signer.into_word(), PROXY_FACTORY.into_word()],
        data: data.into(),
    }
}

#[cfg(test)]
mod tests {
    use alloy::primitives::{b256, bytes, eip191_hash_message, Signature};
    use polymarket_client_sdk_v2::{derive_proxy_wallet, wallet_contract_config, POLYGON};

    use super::*;
    use crate::redeem::plan::redeem_calldata;

    // ---- Polymarket's vectors ----------------------------------------------------------------------------------
    // builder-relayer-client @ 9fe05143 tests/signatures/index.test.ts:60-105, py-builder-relayer-client @ 4968df27
    // tests/builder/test_proxy.py, and polymarket_client_sdk_v2 0.9.1 `derive_proxy_wallet_polygon`.

    /// Hardhat's account #0: a publicly known key, the one Polymarket's tests sign with.
    const VECTOR_KEY: B256 = b256!("0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80");
    const VECTOR_SIGNER: Address = address!("0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266");
    /// The SDK's `derive_proxy_wallet_polygon`: the Proxy wallet Polymarket's factory makes for `VECTOR_SIGNER`.
    const VECTOR_PROXY: Address = address!("0x365f0cA36ae1F641E02Fe3b7743673DA42A13a70");
    const USDC: Address = address!("0x2791Bca1f2de4661ED88A30C99A7a9449Aa84174");
    /// `approve(CTF, max)` on USDC.
    const APPROVE: Bytes = bytes!("095ea7b30000000000000000000000004d97dcd97ec945f40cf65f87097ace5ea0476045ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff");
    /// The relay both tests sign for, lower-case as the relayer gives it.
    const VECTOR_RELAY: Address = address!("0xae700edfd9ab986395f3999fe11177b9903a52f1");
    const VECTOR_GAS_LIMIT: u64 = 85_338;
    /// index.test.ts `expectedProxyTxnSig` and test_proxy.py `expected_sig`: `APPROVE` on USDC through the factory,
    /// gas limit 85338, gas price 0, nonce 0, `VECTOR_RELAY`, signed by `VECTOR_KEY`.
    const VECTOR_SIGNATURE: Bytes = bytes!("4c18e2d2294a00d686714aff8e7936ab657cb4655dfccb2b556efadcb7e835f800dc2fecec69c501e29bb36ecb54b4da6b7c410c4dc740a33af2afde2b77297e1b");
    /// The request hash behind `VECTOR_SIGNATURE`, and the EIP-191 digest of it that is signed.
    const VECTOR_HASH: B256 = b256!("0xeebbc25c502ac6eb1318ef486214e9fdf91d79d7c3b3d325144d54479ec07f96");
    const VECTOR_DIGEST: B256 = b256!("0x32442f46979baf46ade1c929794e9b5e21b59150d3e50ec5601c1ba2eeba6a39");

    fn vector_signer() -> PrivateKeySigner {
        PrivateKeySigner::from_bytes(&VECTOR_KEY).unwrap()
    }

    fn approve() -> Call {
        Call { target: USDC, value: U256::ZERO, data: APPROVE }
    }

    fn vector_request() -> RelayRequest {
        RelayRequest {
            from: VECTOR_SIGNER,
            data: proxy_data(&[approve()]).unwrap(),
            gas_limit: U256::from(VECTOR_GAS_LIMIT),
            nonce: U256::ZERO,
            relay: VECTOR_RELAY,
        }
    }

    fn word(n: usize) -> String {
        format!("{n:064x}")
    }

    fn address_word(address: Address) -> String {
        format!("{:0>64}", hex::encode(address))
    }

    #[test]
    fn the_contracts_are_the_ones_polymarket_s_clients_and_sdk_name() {
        // builder-relayer-client src/config: ProxyFactory and RelayHub on Polygon, checksummed.
        assert_eq!(PROXY_FACTORY.to_string(), "0xaB45c5A4B0c941a2F231C04C3f49182e1A254052");
        assert_eq!(RELAY_HUB.to_string(), "0xD216153c06E857cD7f72665E0aF1d7D82172F494");
        assert_eq!(wallet_contract_config(POLYGON).unwrap().proxy_factory, Some(PROXY_FACTORY));
        assert_eq!(vector_signer().address(), VECTOR_SIGNER);
        assert_eq!(derive_proxy_wallet(VECTOR_SIGNER, POLYGON), Some(VECTOR_PROXY));
        // The SDK writes that address in another case than EIP-55's; the bot sends the EIP-55 form, as viem's
        // `getCreate2Address` gives it to the TypeScript client.
        assert_eq!(VECTOR_PROXY.to_checksum(None), "0x365f0CA36Ae1f641E02fE3B7743673da42A13A70");
        assert!(Address::parse_checksummed("0x365f0CA36Ae1f641E02fE3B7743673da42A13A70", None).is_ok());
        assert!(Address::parse_checksummed("0x365f0cA36ae1F641E02Fe3b7743673DA42A13a70", None).is_err());
    }

    /// The runtime the bot requires is what the factory's clone code deploys, and that clone code is the one the SDK
    /// derives Proxy wallet addresses from: a wallet with this code at the signer's derived address is the factory's.
    #[test]
    fn the_runtime_is_the_clone_the_factory_deploys_at_the_derived_address() {
        let implementation = address!("0x44e999d5c2f66ef0861317f9a4805ac2e90aeb4f");
        // FactoryLib.sol `create2Clone`: EIP-1167 runtime, the implementation in the middle.
        let runtime = [
            alloy::primitives::hex!("363d3d373d3d3d363d73").as_slice(),
            implementation.as_slice(),
            alloy::primitives::hex!("5af43d82803e903d91602b57fd5bf3").as_slice(),
        ]
        .concat();
        assert_eq!(runtime, PROXY_RUNTIME);
        // Its creation code: the deployer-bound constructor, then that runtime, then
        // abi.encodeWithSignature("cloneConstructor(bytes)", "").
        let mut creation = alloy::primitives::hex!("3d3d606380380380913d393d73").to_vec();
        creation.extend_from_slice(PROXY_FACTORY.as_slice());
        creation.extend_from_slice(&alloy::primitives::hex!("5af4602a57600080fd5b602d8060366000396000f3"));
        creation.extend_from_slice(&PROXY_RUNTIME);
        creation.extend_from_slice(&keccak256("cloneConstructor(bytes)")[..4]);
        creation.extend_from_slice(&U256::from(32u8).to_be_bytes::<32>());
        creation.extend_from_slice(&U256::ZERO.to_be_bytes::<32>());
        let init_code_hash = b256!("0xd21df8dc65880a8606f09fe0ce3df9b8869287ab0b058be05aa9e8af6330a00b");
        assert_eq!(keccak256(&creation), init_code_hash, "the SDK's PROXY_INIT_CODE_HASH");
        assert_eq!(PROXY_FACTORY.create2(keccak256(VECTOR_SIGNER), init_code_hash), VECTOR_PROXY);
    }

    #[test]
    fn one_call_is_the_factory_s_proxy_call_as_encode_proxy_writes_it() {
        assert_eq!(hex::encode(&keccak256("proxy((uint8,address,uint256,bytes)[])")[..4]), "34ee9791");
        // abi.encode of one (typeCode 1, USDC, 0, APPROVE) tuple in a dynamic array, written out word by word.
        let expected = format!(
            "34ee9791{}{}{}{}{}{}{}{}{}{}",
            word(0x20),
            word(1),
            word(0x20),
            word(1),
            address_word(USDC),
            word(0),
            word(0x80),
            word(APPROVE.len()),
            hex::encode(&APPROVE),
            "00".repeat(28),
        );
        assert_eq!(hex::encode(proxy_data(&[approve()]).unwrap()), expected);
        assert!(matches!(proxy_data(&[]), Err(RedeemError::NothingToClose)));
    }

    #[test]
    fn the_request_hash_and_signature_are_index_test_ts_and_test_proxy_py_s() {
        let request = vector_request();
        assert_eq!(request.hash(), VECTOR_HASH);
        assert_eq!(eip191_hash_message(VECTOR_HASH), VECTOR_DIGEST);
        assert_eq!(sign(&vector_signer(), &request).unwrap().as_slice(), VECTOR_SIGNATURE.as_ref());
    }

    /// Read-only, on Polygon: the factory's implementation, hub and wallet code are the ones the bot requires, and
    /// the relay hub itself accepts the vector's signature over the bot's request hash (`canRelay` checks the
    /// signature first, so a wrong-nonce answer already proves it), then a fresh request at the hub's nonce signed by
    /// the public vector key outright. Nothing is submitted. Run by hand: `cargo test -- --ignored live_`.
    #[tokio::test]
    #[ignore = "reads Polygon"]
    async fn live_the_relay_hub_accepts_what_the_bot_signs() {
        use crate::redeem::chain;
        use crate::wallet_detect::{eth_call_any, CallOutcome};
        alloy::sol! {
            function version() returns (string);
            function getImplementation() returns (address);
            function getHubAddr() returns (address);
        }
        let ask = |to: Address, data: Vec<u8>| async move {
            match eth_call_any(None, None, to, &data).await.unwrap() {
                CallOutcome::Returned(reply) => reply,
                CallOutcome::Reverted(why) => panic!("reverted: {why}"),
            }
        };
        let version = ask(RELAY_HUB, versionCall {}.abi_encode()).await;
        assert_eq!(versionCall::abi_decode_returns(&version).unwrap(), "1.0.0");
        let implementation = ask(PROXY_FACTORY, getImplementationCall {}.abi_encode()).await;
        assert_eq!(
            getImplementationCall::abi_decode_returns(&implementation).unwrap(),
            address!("0x44e999d5c2f66ef0861317f9a4805ac2e90aeb4f")
        );
        let hub = ask(PROXY_FACTORY, getHubAddrCall {}.abi_encode()).await;
        assert_eq!(getHubAddrCall::abi_decode_returns(&hub).unwrap(), RELAY_HUB);

        let nonce = chain::hub_nonce(None, VECTOR_SIGNER).await.unwrap();
        let mut vector = [0u8; 65];
        vector.copy_from_slice(&VECTOR_SIGNATURE);
        let status = chain::can_relay(None, &vector_request(), &vector).await.unwrap();
        let expected = if nonce.is_zero() { 0u8 } else { 2 };
        assert_eq!(status, U256::from(expected), "hub nonce {nonce}: 1 would be a wrong signature");

        let fresh = RelayRequest { nonce, ..vector_request() };
        let signature = sign(&vector_signer(), &fresh).unwrap();
        assert_eq!(chain::can_relay(None, &fresh, &signature).await.unwrap(), U256::ZERO);
        // Another relay than the one signed for is a wrong signature.
        let mut elsewhere = fresh.clone();
        elsewhere.relay = USDC;
        assert_eq!(chain::can_relay(None, &elsewhere, &signature).await.unwrap(), U256::from(1u8));
    }

    #[test]
    fn the_request_hash_is_rlx_and_every_field_packed() {
        let request = vector_request();
        // RelayHub.sol: abi.encodePacked("rlx:", from, to, encodedFunction, transactionFee, gasPrice, gasLimit,
        // nonce, address(this)), then abi.encodePacked(that, relay), hashed.
        let mut packed = b"rlx:".to_vec();
        packed.extend_from_slice(VECTOR_SIGNER.as_slice());
        packed.extend_from_slice(PROXY_FACTORY.as_slice());
        packed.extend_from_slice(&request.data);
        packed.extend_from_slice(&[0u8; 32]);
        packed.extend_from_slice(&[0u8; 32]);
        packed.extend_from_slice(&U256::from(VECTOR_GAS_LIMIT).to_be_bytes::<32>());
        packed.extend_from_slice(&[0u8; 32]);
        packed.extend_from_slice(RELAY_HUB.as_slice());
        packed.extend_from_slice(VECTOR_RELAY.as_slice());
        assert_eq!(request.hash(), keccak256(packed));

        let changes: [fn(&mut RelayRequest); 5] = [
            |r| r.from = USDC,
            |r| r.data = proxy_data(&[approve(), approve()]).unwrap(),
            |r| r.gas_limit = U256::from(85_339u64),
            |r| r.nonce = U256::from(1u8),
            |r| r.relay = USDC,
        ];
        for change in changes {
            let mut other = vector_request();
            change(&mut other);
            assert_ne!(other.hash(), request.hash(), "{other:?}");
        }
    }

    /// RelayHub.sol `canRelay`: `keccak256(...).toEthSignedMessageHash().recover(signature)` must be `from`.
    #[test]
    fn the_hub_recovers_the_signer_from_the_signature() {
        for _ in 0..4 {
            let signer = PrivateKeySigner::random();
            let request = RelayRequest { from: signer.address(), ..vector_request() };
            let packed = sign(&signer, &request).unwrap();
            let [.., v] = packed;
            assert!(matches!(v, 27 | 28), "v = {v}");
            let recovered = Signature::try_from(packed.as_slice()).unwrap();
            let digest = eip191_hash_message(request.hash());
            assert_eq!(recovered.recover_address_from_prehash(&digest).unwrap(), signer.address());
            // The bare hash is not what the hub checks.
            assert_ne!(recovered.recover_address_from_prehash(&request.hash()).ok(), Some(signer.address()));
        }
    }

    #[test]
    fn the_gas_limit_is_the_estimate_and_a_fifth_up_to_the_ceiling() {
        assert_eq!(gas_limit(1_000_000).unwrap(), U256::from(1_200_000u64));
        assert_eq!(gas_limit(85_338).unwrap(), U256::from(102_405u64));
        assert_eq!(gas_limit(2_500_000).unwrap(), U256::from(GAS_LIMIT_CEILING));
        assert!(matches!(
            gas_limit(2_500_001),
            Err(RedeemError::ProxyGasOverCeiling { needed: 3_000_001, ceiling: GAS_LIMIT_CEILING })
        ));
        assert!(matches!(gas_limit(u64::MAX), Err(RedeemError::ProxyGasOverCeiling { .. })));
        assert!(matches!(gas_limit(0), Err(RedeemError::Transport(_))));
        assert!(matches!(gas_limit(20_999), Err(RedeemError::Transport(_))));
        assert_eq!(gas_limit(21_000).unwrap(), U256::from(25_200u64));
    }

    // ---- Submit body ---------------------------------------------------------------------------------------------
    const METADATA: &str = "Redeem resolved positions";

    /// `n` redeem calls: condition byte `k`, outcome `k % 2`, (k + 1) shares.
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

    /// r = 1, s = 2, v = 27.
    fn fixed_signature() -> [u8; 65] {
        let mut sig = [0u8; 65];
        sig[31] = 1;
        sig[63] = 2;
        sig[64] = 27;
        sig
    }

    fn request_for(calls: &[Call]) -> RelayRequest {
        RelayRequest {
            from: VECTOR_SIGNER,
            data: proxy_data(calls).unwrap(),
            gas_limit: U256::from(1_234_567u64),
            nonce: U256::from(42u8),
            relay: VECTOR_RELAY,
        }
    }

    /// `proxy(calls)` written out: the array's offset and length, each element's offset, then each element.
    fn written_out(calls: &[Call]) -> String {
        let element_words = |call: &Call| 5 + call.data.len().div_ceil(32);
        let mut offsets = String::new();
        let mut elements = String::new();
        let mut at = calls.len() * 32;
        for call in calls {
            offsets += &word(at);
            at += element_words(call) * 32;
            elements +=
                &format!("{}{}{}{}{}", word(1), address_word(call.target), word(0), word(0x80), word(call.data.len()));
            elements += &hex::encode(&call.data);
            elements += &"00".repeat(call.data.len().div_ceil(32) * 32 - call.data.len());
        }
        format!("0x34ee9791{}{}{offsets}{elements}", word(0x20), word(calls.len()))
    }

    fn expected_body(data: &str) -> String {
        // buildProxyTransactionRequest: from, to, proxyWallet, data, nonce, signature, signatureParams (gasPrice,
        // gasLimit, relayerFee, relayHub, relay), type, metadata.
        format!(
            concat!(
                r#"{{"from":"0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266","#,
                r#""to":"0xaB45c5A4B0c941a2F231C04C3f49182e1A254052","#,
                r#""proxyWallet":"0x365f0CA36Ae1f641E02fE3B7743673da42A13A70","#,
                r#""data":"{data}","nonce":"42","#,
                r#""signature":"0x"#,
                "0000000000000000000000000000000000000000000000000000000000000001",
                "0000000000000000000000000000000000000000000000000000000000000002",
                r#"1b","#,
                r#""signatureParams":{{"gasPrice":"0","gasLimit":"1234567","relayerFee":"0","#,
                r#""relayHub":"0xD216153c06E857cD7f72665E0aF1d7D82172F494","#,
                r#""relay":"0xae700edfd9ab986395f3999fe11177b9903a52f1"}},"#,
                r#""type":"PROXY","metadata":"Redeem resolved positions"}}"#,
            ),
            data = data
        )
    }

    #[test]
    fn a_one_call_submit_body_matches_the_typescript_client_byte_for_byte() {
        let calls = redeems(1);
        assert_eq!(calls[0].data.len(), 100);
        let data = written_out(&calls);
        let body = submit_body(&request_for(&calls), VECTOR_PROXY, &fixed_signature(), METADATA).unwrap();
        assert_eq!(body, expected_body(&data));
    }

    #[test]
    fn a_full_batch_submit_body_is_one_proxy_call_byte_for_byte() {
        let calls = redeems(15);
        let data = written_out(&calls);
        // 4 + 2 words + 15 offsets + 15 elements of 9 words (100 data bytes in 4 words).
        assert_eq!(data.len(), 2 + 2 * (4 + 32 * (2 + 15 + 15 * 9)));
        let body = submit_body(&request_for(&calls), VECTOR_PROXY, &fixed_signature(), METADATA).unwrap();
        assert_eq!(body, expected_body(&data));
    }

    #[test]
    fn the_metadata_is_escaped() {
        let metadata = "a \"quoted\"\nline";
        let body = submit_body(&request_for(&redeems(2)), VECTOR_PROXY, &fixed_signature(), metadata).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["metadata"], metadata);
        assert_eq!(parsed["signatureParams"]["gasLimit"], "1234567");
    }

    // ---- What the relay hub did ------------------------------------------------------------------------------------

    #[test]
    fn the_events_are_the_relay_hub_s_and_erc_1155_s() {
        // IRelayHub.sol: the RelayCallStatus enum is a uint8 in the event's signature.
        let relayed = keccak256("TransactionRelayed(address,address,address,bytes4,uint8,uint256)");
        let refused = keccak256("CanRelayFailed(address,address,address,bytes4,uint256)");
        let transfer = keccak256("TransferSingle(address,address,address,uint256,uint256)");
        assert_eq!(relayed, b256!("0xab74390d395916d9e0006298d47938a5def5d367054dcca78fa6ec84381f3f22"));
        assert_eq!(refused, b256!("0xafb5afd6d1c2e8ffbfb480e674a169f493ece0b22658d4f4484e7334f0241e22"));
        assert_eq!(transfer, b256!("0xc3d58168c5ae7397731d063d5bbf3d657854427343f4c083240f7aacaa2d0f62"));
        assert_eq!((TRANSACTION_RELAYED, CAN_RELAY_FAILED, TRANSFER_SINGLE), (relayed, refused, transfer));
    }

    const WALLET: Address = VECTOR_PROXY;
    /// Where the Router sends a binary position it redeems (seen on Polygon).
    const ADAPTER: Address = address!("0x1000008dd9001b968442c1000017eae6e0da00ba");

    fn positions() -> Vec<(U256, U256)> {
        vec![(U256::from(0x0101u64), U256::from(5_000_000u64)), (U256::from(0x0200u64), U256::from(7u8))]
    }

    /// The hub's `TransactionRelayed` for the signer's `proxy` call to the factory, with `status`.
    fn relayed_log(status: u8) -> ReceiptLog {
        let mut data = proxyCall::SELECTOR.to_vec();
        data.extend_from_slice(&[0u8; 28]);
        data.extend_from_slice(&U256::from(status).to_be_bytes::<32>());
        data.extend_from_slice(&U256::ZERO.to_be_bytes::<32>());
        hub_log(TRANSACTION_RELAYED, VECTOR_SIGNER, PROXY_FACTORY, data)
    }

    /// The hub's `CanRelayFailed` for the signer's `proxy` call, reason 2 (wrong nonce).
    fn refused_log() -> ReceiptLog {
        let mut data = proxyCall::SELECTOR.to_vec();
        data.extend_from_slice(&[0u8; 28]);
        data.extend_from_slice(&U256::from(2u8).to_be_bytes::<32>());
        hub_log(CAN_RELAY_FAILED, VECTOR_SIGNER, PROXY_FACTORY, data)
    }

    fn hub_log(topic: B256, from: Address, to: Address, data: Vec<u8>) -> ReceiptLog {
        ReceiptLog {
            address: RELAY_HUB,
            topics: vec![topic, VECTOR_RELAY.into_word(), from.into_word(), to.into_word()],
            data: data.into(),
        }
    }

    /// The PositionManager's transfer of `amount` of `id` out of `from` by `operator`.
    fn transfer_log(operator: Address, from: Address, id: U256, amount: U256) -> ReceiptLog {
        let mut data = id.to_be_bytes::<32>().to_vec();
        data.extend_from_slice(&amount.to_be_bytes::<32>());
        ReceiptLog {
            address: POSITION_MANAGER,
            topics: vec![TRANSFER_SINGLE, operator.into_word(), from.into_word(), ADAPTER.into_word()],
            data: data.into(),
        }
    }

    /// The transfers a run of `positions()` from `WALLET` shows, with the adapter's own burns beside them.
    fn transfers() -> Vec<ReceiptLog> {
        positions()
            .into_iter()
            .flat_map(|(id, amount)| {
                let burn = ReceiptLog {
                    address: POSITION_MANAGER,
                    topics: vec![TRANSFER_SINGLE, ADAPTER.into_word(), ADAPTER.into_word(), B256::ZERO],
                    data: [id.to_be_bytes::<32>(), amount.to_be_bytes::<32>()].concat().into(),
                };
                [transfer_log(ROUTER, WALLET, id, amount), burn]
            })
            .collect()
    }

    fn outcome(logs: &[ReceiptLog]) -> Relayed {
        relayed(logs, VECTOR_SIGNER, WALLET, &positions())
    }

    #[test]
    fn the_test_log_builders_read_as_the_hub_s_events() {
        let logs = |status| relayed_run_logs(VECTOR_SIGNER, WALLET, &positions(), status);
        assert_eq!(outcome(&logs(0)), Relayed::Ran);
        assert_eq!(outcome(&logs(1)), Relayed::CallsFailed);
        assert_eq!(outcome(&[relay_refused_log(VECTOR_SIGNER)]), Relayed::Refused);
        assert_eq!(relayed(&logs(0), WALLET, WALLET, &positions()), Relayed::NotSeen, "another signer's");
    }

    #[test]
    fn a_relayed_run_with_the_batch_s_transfers_ran() {
        let mut logs = transfers();
        logs.push(relayed_log(0));
        assert_eq!(outcome(&logs), Relayed::Ran);
        // In any order.
        logs.reverse();
        assert_eq!(outcome(&logs), Relayed::Ran);
    }

    #[test]
    fn a_relayed_call_that_failed_used_the_nonce() {
        for status in [1u8, 2, 3, 4] {
            assert_eq!(outcome(&[relayed_log(status)]), Relayed::CallsFailed, "status {status}");
        }
    }

    #[test]
    fn a_refused_request_did_not_run() {
        assert_eq!(outcome(&[refused_log()]), Relayed::Refused);
    }

    #[test]
    fn no_hub_event_for_this_call_proves_nothing() {
        assert_eq!(outcome(&[]), Relayed::NotSeen);
        assert_eq!(outcome(&transfers()), Relayed::NotSeen, "transfers alone");
        let ok = relayed_log(0);
        let elsewhere = ReceiptLog { address: USDC, ..ok.clone() };
        let from_another = hub_log(TRANSACTION_RELAYED, USDC, PROXY_FACTORY, ok.data.to_vec());
        let to_another = hub_log(TRANSACTION_RELAYED, VECTOR_SIGNER, USDC, ok.data.to_vec());
        let mut other_selector = ok.clone();
        other_selector.data = [&[0xaa, 0xbb, 0xcc, 0xdd][..], &ok.data[4..]].concat().into();
        let mut dirty_selector_word = ok.clone();
        dirty_selector_word.data = [&ok.data[..31], &[1u8][..], &ok.data[32..]].concat().into();
        let mut short = ok.clone();
        short.data = Bytes::copy_from_slice(&ok.data[..95]);
        let mut long = ok.clone();
        long.data = [ok.data.as_ref(), &[0u8; 32]].concat().into();
        let mut status_overflow = ok.clone();
        status_overflow.data = [&ok.data[..32], &[1u8][..], &ok.data[33..]].concat().into();
        let mut three_topics = ok.clone();
        three_topics.topics.pop();
        let mut other_topic = ok.clone();
        other_topic.topics[0] = keccak256("TransactionRelayed(address,address,address,bytes4,uint256,uint256)");
        for log in [
            elsewhere,
            from_another,
            to_another,
            other_selector,
            dirty_selector_word,
            short,
            long,
            status_overflow,
            three_topics,
            other_topic,
        ] {
            let mut logs = transfers();
            logs.push(log.clone());
            assert_eq!(outcome(&logs), Relayed::NotSeen, "{log:?}");
        }
    }

    #[test]
    fn more_than_one_hub_event_for_this_call_proves_nothing() {
        let mut logs = transfers();
        logs.extend([relayed_log(0), relayed_log(0)]);
        assert_eq!(outcome(&logs), Relayed::NotSeen);
        let mut logs = transfers();
        logs.extend([relayed_log(0), refused_log()]);
        assert_eq!(outcome(&logs), Relayed::NotSeen);
        // An unreadable one beside a good one leaves the good one in doubt.
        let mut broken = relayed_log(0);
        broken.data = Bytes::copy_from_slice(&broken.data[..64]);
        let mut logs = transfers();
        logs.extend([relayed_log(0), broken]);
        assert_eq!(outcome(&logs), Relayed::NotSeen);
    }

    #[test]
    fn a_relayed_run_must_move_exactly_the_batch_s_positions() {
        let ran = |transfers: Vec<ReceiptLog>| {
            let mut logs = transfers;
            logs.push(relayed_log(0));
            outcome(&logs)
        };
        let [(id0, amount0), (id1, amount1)] = <[(U256, U256); 2]>::try_from(positions()).unwrap();
        let other_operator = vec![transfer_log(ROUTER, WALLET, id0, amount0), transfer_log(USDC, WALLET, id1, amount1)];
        let other_wallet = vec![transfer_log(ROUTER, WALLET, id0, amount0), transfer_log(ROUTER, USDC, id1, amount1)];
        let other_amount = vec![
            transfer_log(ROUTER, WALLET, id0, amount0),
            transfer_log(ROUTER, WALLET, id1, amount1 + U256::from(1)),
        ];
        let missing = vec![transfer_log(ROUTER, WALLET, id0, amount0)];
        let extra = vec![
            transfer_log(ROUTER, WALLET, id0, amount0),
            transfer_log(ROUTER, WALLET, id1, amount1),
            transfer_log(ROUTER, WALLET, U256::from(9u8), U256::from(1u8)),
        ];
        let twice = vec![
            transfer_log(ROUTER, WALLET, id0, amount0),
            transfer_log(ROUTER, WALLET, id0, amount0),
            transfer_log(ROUTER, WALLET, id1, amount1),
        ];
        let mut other_emitter = transfer_log(ROUTER, WALLET, id1, amount1);
        other_emitter.address = USDC;
        let mut short = transfer_log(ROUTER, WALLET, id1, amount1);
        short.data = Bytes::copy_from_slice(&short.data[..63]);
        for transfers in [
            other_operator,
            other_wallet,
            other_amount,
            missing,
            extra,
            twice,
            vec![transfer_log(ROUTER, WALLET, id0, amount0), other_emitter],
            vec![transfer_log(ROUTER, WALLET, id0, amount0), short],
        ] {
            assert_eq!(ran(transfers.clone()), Relayed::NotSeen, "{transfers:?}");
        }
        // No positions to prove is no proof.
        let mut logs = transfers();
        logs.push(relayed_log(0));
        assert_eq!(relayed(&logs, VECTOR_SIGNER, WALLET, &[]), Relayed::NotSeen);
    }

    // ---- The transaction that relays a batch ---------------------------------------------------------------------

    /// Hardhat's account #1: another publicly known key.
    const OTHER_KEY: B256 = b256!("0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d");

    /// A three-redeem batch at nonce 42 for `VECTOR_RELAY`, signed by `VECTOR_KEY`, as the relay sends it.
    fn relayed_batch() -> (RelayRequest, relayCallCall) {
        let request = request_for(&redeems(3));
        let signature = sign(&vector_signer(), &request).unwrap();
        let call = relay_call(&request, &signature);
        (request, call)
    }

    #[test]
    fn relay_call_is_the_hub_s_function_as_relays_send_it() {
        let selector = keccak256("relayCall(address,address,bytes,uint256,uint256,uint256,uint256,bytes,bytes)");
        assert_eq!(relayCallCall::SELECTOR, selector[..4]);
        // Every Proxy transaction relayed through this hub that the bot was checked against starts so.
        assert_eq!(hex::encode(relayCallCall::SELECTOR), "405cec67");
    }

    #[test]
    fn the_relay_sending_the_bot_s_own_request_relays_it() {
        let (request, call) = relayed_batch();
        let sent = sent_to_hub(VECTOR_RELAY, &call);
        assert!(relays(&sent, VECTOR_SIGNER, &request.data, request.nonce));
        // The approval data is the relay's own: the hub hands it to the factory, which doesn't read it.
        let approved = relayCallCall { approvalData: Bytes::from(vec![1, 2]), ..call };
        assert!(relays(&sent_to_hub(VECTOR_RELAY, &approved), VECTOR_SIGNER, &request.data, request.nonce));
    }

    #[test]
    fn any_other_transaction_does_not_relay_the_batch() {
        let (request, call) = relayed_batch();
        let ours = |sent: &SentTx| relays(sent, VECTOR_SIGNER, &request.data, request.nonce);
        // A field changed and the request signed again by the bot's key: only the field itself tells it apart.
        let signed_again = |change: fn(&mut RelayRequest)| {
            let mut other = request.clone();
            change(&mut other);
            sent_to_hub(other.relay, &relay_call(&other, &sign(&vector_signer(), &other).unwrap()))
        };
        // A field of the call changed, the signature kept.
        let changed = |change: fn(&mut relayCallCall)| {
            let mut other = call.clone();
            change(&mut other);
            sent_to_hub(VECTOR_RELAY, &other)
        };
        let input = |input: Vec<u8>| SentTx { input: input.into(), ..sent_to_hub(VECTOR_RELAY, &call) };
        let encoded = call.abi_encode();
        let other_signer = PrivateKeySigner::from_bytes(&OTHER_KEY).unwrap();

        let cases: Vec<(&str, SentTx)> = vec![
            ("sent to the factory", SentTx { to: Some(PROXY_FACTORY), ..sent_to_hub(VECTOR_RELAY, &call) }),
            ("a creation", SentTx { to: None, ..sent_to_hub(VECTOR_RELAY, &call) }),
            ("another function", input(request.data.to_vec())),
            ("no input", input(Vec::new())),
            ("a byte more", input([encoded.as_slice(), &[0]].concat())),
            ("a byte less", input(encoded[..encoded.len() - 1].to_vec())),
            ("another batch", signed_again(|r| r.data = proxy_data(&redeems(4)).unwrap())),
            ("the nonce before", signed_again(|r| r.nonce -= U256::from(1u8))),
            ("another relay", SentTx { from: USDC, ..sent_to_hub(VECTOR_RELAY, &call) }),
            ("another gas limit", changed(|c| c.gasLimit += U256::from(1u8))),
            ("another sender", changed(|c| c.from = USDC)),
            ("another recipient", changed(|c| c.recipient = USDC)),
            ("a fee", changed(|c| c.transactionFee = U256::from(1u8))),
            ("a gas price", changed(|c| c.gasPrice = U256::from(1u8))),
            ("no signature", changed(|c| c.signature = Bytes::new())),
            ("a short signature", changed(|c| c.signature = Bytes::copy_from_slice(&c.signature[..64]))),
            ("a long signature", changed(|c| c.signature = [c.signature.as_ref(), &[0]].concat().into())),
            ("v 0 or 1", changed(|c| c.signature = [&c.signature[..64], &[c.signature[64] - 27]].concat().into())),
            ("another key", sent_to_hub(VECTOR_RELAY, &relay_call(&request, &sign(&other_signer, &request).unwrap()))),
        ];
        for (what, sent) in cases {
            assert!(!ours(&sent), "{what}");
        }
        // The same transaction for another signer, batch or nonce isn't theirs either.
        let sent = sent_to_hub(VECTOR_RELAY, &call);
        assert!(!relays(&sent, other_signer.address(), &request.data, request.nonce));
        assert!(!relays(&sent, VECTOR_SIGNER, &proxy_data(&redeems(4)).unwrap(), request.nonce));
        assert!(!relays(&sent, VECTOR_SIGNER, &request.data, request.nonce + U256::from(1u8)));
    }

    /// Live, read-only: Proxy transactions Polymarket's relays sent through the hub in Polygon's latest blocks,
    /// read through the bot's own transaction read, each relay the bot's binding of its signer's request: the input is
    /// exactly one `relayCall`, and its signature recovers to its `from` with the relay that sent it and the gas limit
    /// in it. Run by hand: `cargo test -- --ignored live_`.
    #[tokio::test]
    #[ignore = "reads Polygon"]
    async fn live_relayed_proxy_transactions_relay_their_signer_s_request() {
        use crate::redeem::chain;
        let url = crate::wallet_detect::DEFAULT_RPC_URLS[0];
        let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(20)).build().unwrap();
        let ask = |method: &'static str, params: serde_json::Value| {
            let request = client.post(url).json(&serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": method,
                "params": params}));
            async move { request.send().await.unwrap().json::<serde_json::Value>().await.unwrap()["result"].clone() }
        };
        let latest = ask("eth_blockNumber", serde_json::json!([])).await;
        let latest = u64::from_str_radix(latest.as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
        let logs = ask(
            "eth_getLogs",
            serde_json::json!([{
                "address": RELAY_HUB,
                "fromBlock": format!("0x{:x}", latest - 500),
                "toBlock": format!("0x{latest:x}"),
                "topics": [TRANSACTION_RELAYED, null, null, PROXY_FACTORY.into_word()],
            }]),
        )
        .await;
        let mut hashes: Vec<B256> = logs
            .as_array()
            .unwrap()
            .iter()
            .map(|log| log["transactionHash"].as_str().unwrap().parse().unwrap())
            .collect();
        hashes.dedup();
        hashes.truncate(10);
        assert!(!hashes.is_empty(), "no relayed Proxy transaction in the last 500 blocks");
        for hash in hashes {
            let sent = chain::transaction(None, hash).await.unwrap().unwrap();
            let call = relayCallCall::abi_decode_validate(&sent.input).unwrap();
            assert!(relays(&sent, call.from, &call.encodedFunction, call.nonce), "{hash}");
            assert_eq!(call.signature.len(), 65, "{hash}");
        }
    }
}

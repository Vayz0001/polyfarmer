//! Closing out resolved Polymarket V2 positions from a Deposit Wallet, a Polymarket Gnosis Safe or a Polymarket
//! Proxy wallet, gasless.
//!
//! The owner ticks resolved rows on the Positions tab; only their position ids come from the browser. The server
//! re-reads the rows (Data API) and the chain, plans one `Router.redeem` call per row ([`plan`]), shows that plan as
//! a dry run, and on confirmation sends it in batches through Polymarket's relayer, signed by the wallet's owner.
//! A redeem burns the tokens and mints their payout (0 for a losing outcome) as pUSD to the wallet itself.
//!
//! Deposit Wallets, Polymarket's Gnosis Safes (v1.3.0, the bot's signer the one owner) and Polymarket's Proxy
//! wallets (the signer's own, relayed through the relay hub) are handled, and V2 binary / neg-risk positions only;
//! everything else is refused with a reason. Nothing here touches orders or the engine.

use alloy::primitives::{address, keccak256, Address, B256, U256};
use polymarket_client_sdk_v2::clob::types::SignatureType;
use polymarket_client_sdk_v2::{derive_proxy_wallet, derive_safe_wallet, POLYGON};

use plan::Plan;

pub mod builder_auth;
pub mod builder_key;
pub mod chain;
pub mod job;
pub mod plan;
pub mod proxy;
pub mod relayer;
pub mod safe;

/// Polygon mainnet.
pub const POLYGON_CHAIN_ID: u64 = 137;
/// V2 position operations: `redeem(bytes31 conditionId, uint256 outcomeIndex, uint256 amount)`.
pub const ROUTER: Address = address!("0x12121212006e4CD160D18e3f00711DA5c3372600");
/// The V2 ERC-1155 ledger: balances, approvals and `getPayout`.
pub const POSITION_MANAGER: Address = address!("0x006F54F7f9A22e0000CC2AB60031000000ae9fEF");
/// The `to` of every Deposit Wallet relayer request; only the relayer may call it.
pub const DEPOSIT_WALLET_FACTORY: Address = address!("0x00000000000Fb5C9ADea0298D729A0CB3823Cc07");
/// Safe's MultiSend 1.3.0 (canonical deployment), Polymarket's `SafeMultisend`: a Safe batch of two or more calls is
/// one DelegateCall to it.
pub const SAFE_MULTISEND: Address = address!("0xA238CBeb142c10Ef7Ad8442C6D1f9E89e07e7761");
/// Calls per relayer batch. A batch is atomic: one failing call reverts all of them.
pub const MAX_CALLS_PER_BATCH: usize = 15;
/// Position ids per request (10 batches). The Positions tab lists at most 200 rows, and an unverified builder gets
/// 100 relayer transactions a day.
pub const MAX_SELECTED: usize = 150;

/// Whether closing out works for the wallet the bot signs orders for as `kind`, the engine's choice at sign-in: a
/// Deposit Wallet, a Gnosis Safe or a Proxy wallet. Which Safe or Proxy, and every other condition, the dry run
/// checks.
pub fn closeout_supported(kind: SignatureType) -> bool {
    matches!(kind, SignatureType::Poly1271 | SignatureType::GnosisSafe | SignatureType::Proxy)
}

/// The kind of wallet a close-out runs from: how its batches are signed and sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseoutWallet {
    /// A Polymarket Deposit Wallet: the relayer's `WALLET` batches ([`relayer`]).
    DepositWallet,
    /// The Gnosis Safe Polymarket's factory deploys for the signer: the relayer's `SAFE` transactions ([`safe`]).
    Safe,
    /// The Proxy wallet Polymarket's proxy factory deploys for the signer: the relayer's `PROXY` transactions, run
    /// through the relay hub ([`proxy`]).
    Proxy,
}

impl CloseoutWallet {
    /// A Safe exactly when `wallet` is the one Polymarket's Safe factory makes for `signer`, a Proxy exactly when it
    /// is the one Polymarket's proxy factory makes for it ([`verified_kind`]). Anything else takes the Deposit Wallet
    /// path, whose on-chain check refuses what isn't one. Pure, so a job file needs no field for it.
    pub fn of(wallet: Address, signer: Address) -> Self {
        if verified_kind(SignatureType::GnosisSafe, wallet, signer).is_some() {
            Self::Safe
        } else if verified_kind(SignatureType::Proxy, wallet, signer).is_some() {
            Self::Proxy
        } else {
            Self::DepositWallet
        }
    }

    /// The digest the owner confirms. A Deposit Wallet's is the plan's own; a Safe's is keccak256("SAFE" ‖ that) and a
    /// Proxy's keccak256("PROXY" ‖ that), so a confirmation never starts a plan for another kind of wallet.
    pub fn plan_digest(self, plan: &Plan) -> B256 {
        let tagged = |tag: &[u8]| keccak256([tag, plan.digest().as_slice()].concat());
        match self {
            Self::DepositWallet => plan.digest(),
            Self::Safe => tagged(b"SAFE"),
            Self::Proxy => tagged(b"PROXY"),
        }
    }
}

/// The kind the bot signed in as, `kind` for orders made by `wallet` and signed by `signer`, if it proves what the
/// wallet is; `None` if not. A Deposit Wallet was checked on-chain at sign-in. Every other kind counts only at the
/// address it implies: the signer itself, or the Proxy wallet or Safe derived from it. Sign-in also signs as a Gnosis
/// Safe for any address it can't place (a wrong address, a Deposit Wallet not yet deployed), so a Safe anywhere else
/// proves nothing. Pure: no network.
pub fn verified_kind(kind: SignatureType, wallet: Address, signer: Address) -> Option<SignatureType> {
    let at = match kind {
        SignatureType::Poly1271 => return Some(kind),
        SignatureType::Eoa => Some(signer),
        SignatureType::Proxy => derive_proxy_wallet(signer, POLYGON),
        SignatureType::GnosisSafe => derive_safe_wallet(signer, POLYGON),
        _ => None,
    };
    (at == Some(wallet)).then_some(kind)
}

/// What the wallet the bot signs orders for as `kind` is, completing "This wallet is …". The kinds read as
/// [`WalletKind::label`](crate::wallet_detect::WalletKind::label) does.
pub fn wallet_is(kind: SignatureType) -> &'static str {
    match kind {
        SignatureType::Poly1271 => "a Deposit Wallet",
        SignatureType::GnosisSafe => "a Gnosis Safe (browser wallet)",
        SignatureType::Proxy => "a Proxy wallet (email/Magic)",
        SignatureType::Eoa => "a plain wallet (EOA)",
        // A kind added to the order library after this was written.
        _ => "not a Deposit Wallet",
    }
}

/// "This wallet is …" for the signer's Safe address when no Gnosis Safe 1.3.0 answers there.
pub const NOT_A_SAFE_1_3_0: &str = "not a deployed Gnosis Safe 1.3.0";
/// "This wallet is …" for the signer's Proxy address when its code isn't Polymarket's Proxy wallet's.
pub const NOT_A_POLYMARKET_PROXY: &str = "not a deployed Polymarket Proxy wallet";

/// Why a row is not in the plan. Shown to the owner next to the row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// A selected id is not among the wallet's resolved rows (already closed, or not resolved).
    NotInPositions,
    /// The Data API doesn't list it as redeemable, or `getPayout` reverted.
    NotResolved,
    /// Module 0, a pre-V2 CTF position: not supported in v1.
    LegacyCtf,
    /// Module 3.
    Combo,
    /// Module 4.
    Directional,
    /// Any other module id; 255 when the Data API gives none.
    UnknownModule(u8),
    /// The Data API's outcome index is missing, or neither 0 (Yes) nor 1 (No).
    UnlabeledOutcome,
    /// The token id, condition id, module and outcome index don't agree.
    IdMismatch,
    /// The on-chain balance is 0 (already redeemed).
    ZeroBalance,
    /// A farming leg still targets this condition.
    TrackedMarket,
    /// `Router.redeem` simulated from the wallet reverted, with the reason.
    SimulationFailed(String),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::NotInPositions => {
                f.write_str("Not in your resolved positions any more (already closed, or not resolved yet)")
            }
            Refusal::NotResolved => f.write_str("Not resolved on-chain yet"),
            Refusal::LegacyCtf => f.write_str("Not supported yet: a legacy (pre-V2) position"),
            Refusal::Combo => f.write_str("Not supported yet: a combo position"),
            Refusal::Directional => f.write_str("Not supported yet: a directional position"),
            Refusal::UnknownModule(id) => write!(f, "Not supported yet: unknown position type {id}"),
            Refusal::UnlabeledOutcome => f.write_str("Its outcome isn't Yes or No"),
            Refusal::IdMismatch => f.write_str("Polymarket's ids for this position don't agree, so it is left alone"),
            Refusal::ZeroBalance => f.write_str("The wallet holds none of it any more (already closed)"),
            Refusal::TrackedMarket => f.write_str("A farm still targets this market. Remove the farm first"),
            Refusal::SimulationFailed(why) => write!(f, "The test run of this close-out failed: {why}"),
        }
    }
}

/// Why the whole action cannot run. Each variant has a fixed owner-facing message ([`Display`](std::fmt::Display)).
#[derive(Debug)]
pub enum RedeemError {
    EngineNotRunning,
    /// What the wallet is, completing "This wallet is …": [`wallet_is`], "not a Deposit Wallet",
    /// [`NOT_A_SAFE_1_3_0`] or [`NOT_A_POLYMARKET_PROXY`].
    UnsupportedWallet(&'static str),
    /// `wallet.owner()` is not this bot's signer.
    OwnerMismatch,
    WalletPaused,
    /// The Safe's owners aren't exactly this bot's signer, or it needs more than one signature.
    SafeOwners,
    /// The Safe has a transaction guard.
    SafeGuardSet,
    /// The Safe's `getTransactionHash` differs from the digest the bot would sign.
    SafeHashMismatch {
        safe: B256,
        ours: B256,
    },
    /// `PositionManager.isApprovedForAll(wallet, Router)` is false.
    RouterNotApproved,
    NothingSelected,
    /// More than [`MAX_SELECTED`] ids in one request.
    TooManySelected {
        max: usize,
    },
    /// A posted id is not a decimal uint256.
    BadPositionId,
    /// Every selected row was refused.
    NothingToClose,
    /// The chain facts were read for another wallet than the one being planned for.
    WalletMismatch {
        planned: Address,
        read: Address,
    },
    /// The confirmed plan digest differs from a fresh plan's.
    PlanChanged,
    /// A close-out is unfinished: running here, or left by an earlier run. `other_wallet` when it belongs to
    /// another wallet or signer than the bot's current one, which can't finish it.
    JobInProgress {
        other_wallet: Option<Address>,
    },
    NonceMismatch {
        relayer: U256,
        chain: U256,
    },
    /// Creating a builder key failed (eligibility etc.), with Polymarket's text.
    BuilderKeyRefused(String),
    /// A builder key was created but not stored.
    BuilderKeyStoreFailed {
        key_id: String,
    },
    /// `data/builder.enc` exists but can't be read, decrypted or parsed (the reason).
    BuilderKeyUnreadable(String),
    /// Creating a builder key failed without a clear refusal (5xx, no reply, unreadable reply), so one may exist.
    BuilderKeyMaybeCreated(String),
    /// 401 from the CLOB on a builder key call: it didn't accept the bot's sign-in.
    ClobSignInRejected,
    /// 429 from the CLOB on a builder key call.
    ClobRateLimited,
    /// A 4xx other than 401 and 429.
    RelayerRejected {
        status: u16,
        message: String,
    },
    /// 401: the builder key was revoked or is invalid.
    RelayerUnauthorized,
    /// 429: quota exceeded.
    RelayerRateLimited,
    /// `STATE_FAILED` or `STATE_INVALID`. `batch` is the 0-based batch index.
    BatchFailed {
        batch: usize,
        state: String,
        message: String,
    },
    ReceiptReverted {
        tx: B256,
    },
    /// The Safe ran the batch's transaction in `tx` (`ExecutionFailure`), so its nonce is used, and its calls failed.
    SafeCallsFailed {
        tx: B256,
    },
    /// `tx` succeeded without the Safe's `ExecutionSuccess` of the batch's transaction.
    SafeTxNotRun {
        tx: B256,
    },
    /// The Safe's state, read just before signing, carries another nonce than the one the batch would be signed with.
    SafeNonceMoved {
        signing: U256,
        safe: U256,
    },
    /// An earlier close-out's signed Safe transaction at `nonce` may still run: the Safe hasn't used that nonce yet.
    SafeNonceReserved {
        nonce: U256,
    },
    /// A Proxy batch's gas limit (Polygon's estimate and the margin) is over what the bot signs for one relayed
    /// transaction.
    ProxyGasOverCeiling {
        needed: u64,
        ceiling: u64,
    },
    /// The relay hub's `canRelay` of the signed request answered `status`, not 0: the relay would be refused.
    RelayHubRefused {
        status: U256,
    },
    /// The Proxy batch's call, run from the signer at the latest block, reverted (the reason).
    ProxyTestRunFailed(String),
    /// The relay hub relayed the batch in `tx`, so its nonce is used, and the Proxy's calls failed (status not 0).
    ProxyCallsFailed {
        tx: B256,
    },
    /// The relay hub refused the batch's request in `tx` (`CanRelayFailed`): nothing ran, and its nonce is unused.
    ProxyRelayRefused {
        tx: B256,
    },
    /// `tx` succeeded without the relay hub's record of relaying the batch's request.
    ProxyTxNotRelayed {
        tx: B256,
    },
    /// An earlier close-out's signed relayed request at relay hub `nonce` may still run: the hub hasn't used it yet.
    ProxyNonceReserved {
        nonce: U256,
    },
    /// Which call timed out.
    Timeout(&'static str),
    /// Network, RPC or decode error text.
    Transport(String),
    /// `data/closeout.json` can't be read, parsed or saved (the reason).
    JobFile(String),
}

impl std::fmt::Display for RedeemError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RedeemError::EngineNotRunning => f.write_str("Start the bot first."),
            RedeemError::UnsupportedWallet(what) => write!(
                f,
                "Closing out from here works with a Polymarket Deposit Wallet, Gnosis Safe or Proxy wallet. This \
                 wallet is {what}."
            ),
            RedeemError::OwnerMismatch => {
                f.write_str("This Deposit Wallet's owner isn't this bot's signer, so the bot can't act for it.")
            }
            RedeemError::WalletPaused => f.write_str("This Deposit Wallet is paused. Nothing was sent."),
            RedeemError::SafeOwners => f.write_str(
                "This Safe isn't run by this bot's signer alone (its one owner, 1 signature needed), so the bot \
                 can't act for it. Nothing was sent.",
            ),
            RedeemError::SafeGuardSet => f.write_str(
                "This Safe has a transaction guard, which could refuse or change what the bot sends. Nothing was \
                 sent.",
            ),
            RedeemError::SafeHashMismatch { safe, ours } => write!(
                f,
                "This Safe hashes the close-out as {safe}, not {ours} as the bot would sign it, so nothing was \
                 signed or sent."
            ),
            RedeemError::RouterNotApproved => f.write_str(
                "Polymarket's Router isn't allowed to move this wallet's V2 positions. Open polymarket.com with this \
                 account and accept the approval prompt, then try again.",
            ),
            RedeemError::NothingSelected => f.write_str("Select at least one resolved position first."),
            RedeemError::TooManySelected { max } => write!(f, "Select at most {max} positions at a time."),
            RedeemError::BadPositionId => f.write_str("That selection can't be read. Reload the page."),
            RedeemError::NothingToClose => f.write_str("None of the selected positions can be closed out."),
            RedeemError::WalletMismatch { planned, read } => write!(
                f,
                "The on-chain checks were read for wallet {read}, not {planned}. Nothing was sent; check again."
            ),
            RedeemError::PlanChanged => f.write_str("Your positions changed since the check. Check again."),
            RedeemError::JobInProgress { other_wallet: None } => {
                f.write_str("A close-out is already running. Wait for it to finish.")
            }
            RedeemError::JobInProgress { other_wallet: Some(wallet) } => write!(
                f,
                "An unfinished close-out belongs to another wallet ({wallet}). Switch back to that wallet so the \
                 bot can finish it, or remove data/closeout.json, then try again."
            ),
            RedeemError::NonceMismatch { relayer, chain } => write!(
                f,
                "The relayer's wallet nonce ({relayer}) doesn't match the chain's ({chain}). Nothing was sent; try \
                 again in a minute."
            ),
            RedeemError::BuilderKeyRefused(message) => write!(
                f,
                "Polymarket refused a builder key: {message}. Create a builder profile at \
                 polymarket.com/settings?tab=builder, then try again."
            ),
            RedeemError::BuilderKeyStoreFailed { key_id } => write!(
                f,
                "A builder key ({key_id}) was created but couldn't be saved. Revoke it at \
                 polymarket.com/settings?tab=builder."
            ),
            RedeemError::BuilderKeyUnreadable(why) => {
                write!(f, "The saved builder key (data/builder.enc) can't be read: {why}. Nothing was sent.")
            }
            RedeemError::BuilderKeyMaybeCreated(why) => write!(
                f,
                "Creating a Polymarket builder key failed ({why}), and one may have been created anyway. Check \
                 polymarket.com/settings?tab=builder and revoke any key you don't use. Nothing was sent."
            ),
            RedeemError::ClobSignInRejected => f.write_str(
                "Polymarket didn't accept the bot's sign-in. Restart the bot, then try again. Nothing was sent.",
            ),
            RedeemError::ClobRateLimited => {
                f.write_str("Polymarket is limiting this bot's requests. Try again in a minute. Nothing was sent.")
            }
            RedeemError::RelayerRejected { status, message } => {
                write!(f, "Polymarket's relayer refused the request ({status}): {message}")
            }
            RedeemError::RelayerUnauthorized => f.write_str(
                "Polymarket's relayer refused the builder key: it was revoked or is invalid. The next close-out \
                 creates a new one.",
            ),
            RedeemError::RelayerRateLimited => {
                f.write_str("Polymarket's relayer quota is used up for now. Try again later.")
            }
            RedeemError::BatchFailed { batch, state, message } => {
                write!(f, "Batch {} failed ({state}): {message}", batch.saturating_add(1))
            }
            RedeemError::ReceiptReverted { tx } => write!(f, "The close-out transaction {tx} reverted on-chain."),
            RedeemError::SafeCallsFailed { tx } => {
                write!(
                    f,
                    "The Safe ran the close-out in transaction {tx}, but its calls failed, so nothing was redeemed."
                )
            }
            RedeemError::SafeNonceMoved { signing, safe } => write!(
                f,
                "The Safe's nonce reads {safe}, not {signing} as this batch was about to be signed with, so nothing \
                 was signed or sent."
            ),
            RedeemError::SafeNonceReserved { nonce } => write!(
                f,
                "Earlier close-out: a signed Safe transaction at nonce {nonce} hasn't settled and may still run. \
                 Check polymarket.com before trying again."
            ),
            RedeemError::SafeTxNotRun { tx } => write!(
                f,
                "Transaction {tx} didn't run this close-out's Safe transaction, which may still run. Check \
                 polymarket.com before trying again."
            ),
            RedeemError::ProxyGasOverCeiling { needed, ceiling } => write!(
                f,
                "This batch needs a gas limit of {needed}, over the {ceiling} the bot signs for one relayed \
                 transaction. Nothing was sent."
            ),
            RedeemError::RelayHubRefused { status } => {
                let why = match u64::try_from(*status) {
                    Ok(1) => "wrong signature".to_owned(),
                    Ok(2) => "wrong relay hub nonce".to_owned(),
                    Ok(3) => "the proxy factory refused it".to_owned(),
                    Ok(4) => "the proxy factory's answer was invalid".to_owned(),
                    _ => format!("code {status}"),
                };
                write!(f, "Polymarket's relay hub would refuse this batch as signed ({why}). Nothing was sent.")
            }
            RedeemError::ProxyTestRunFailed(why) => {
                write!(f, "The test run of this batch through the Proxy wallet failed: {why}. Nothing was sent.")
            }
            RedeemError::ProxyCallsFailed { tx } => write!(
                f,
                "The relay hub ran the close-out in transaction {tx}, but its calls failed, so nothing was redeemed."
            ),
            RedeemError::ProxyRelayRefused { tx } => {
                write!(f, "The relay hub refused the close-out in transaction {tx}, so nothing was redeemed.")
            }
            RedeemError::ProxyTxNotRelayed { tx } => write!(
                f,
                "Transaction {tx} didn't relay this close-out's request, which may still run. Check polymarket.com \
                 before trying again."
            ),
            RedeemError::ProxyNonceReserved { nonce } => write!(
                f,
                "Earlier close-out: a signed relayed transaction at relay hub nonce {nonce} hasn't settled and may \
                 still run. Check polymarket.com before trying again."
            ),
            RedeemError::Timeout(what) => write!(f, "Timed out waiting for {what}."),
            RedeemError::Transport(message) => write!(f, "Couldn't reach Polymarket or Polygon: {message}"),
            RedeemError::JobFile(why) => write!(f, "The close-out record (data/closeout.json) can't be used: {why}"),
        }
    }
}

impl std::error::Error for RedeemError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contract_addresses_match_the_docs_checksums() {
        // Display is the EIP-55 checksum form: a typo in a literal shows up as a case difference.
        assert_eq!(ROUTER.to_string(), "0x12121212006e4CD160D18e3f00711DA5c3372600");
        assert_eq!(POSITION_MANAGER.to_string(), "0x006F54F7f9A22e0000CC2AB60031000000ae9fEF");
        assert_eq!(DEPOSIT_WALLET_FACTORY.to_string(), "0x00000000000Fb5C9ADea0298D729A0CB3823Cc07");
    }

    #[test]
    fn the_multisend_address_matches_safe_deployments_checksum() {
        assert_eq!(SAFE_MULTISEND.to_string(), "0xA238CBeb142c10Ef7Ad8442C6D1f9E89e07e7761");
    }

    #[test]
    fn owner_facing_texts() {
        assert_eq!(
            Refusal::NotInPositions.to_string(),
            "Not in your resolved positions any more (already closed, or not resolved yet)"
        );
        assert_eq!(RedeemError::NothingSelected.to_string(), "Select at least one resolved position first.");
        assert_eq!(
            RedeemError::TooManySelected { max: MAX_SELECTED }.to_string(),
            "Select at most 150 positions at a time."
        );
        assert_eq!(RedeemError::BadPositionId.to_string(), "That selection can't be read. Reload the page.");
        assert_eq!(
            Refusal::SimulationFailed("BatchCallFailed".into()).to_string(),
            "The test run of this close-out failed: BatchCallFailed"
        );
        assert_eq!(
            RedeemError::BatchFailed { batch: 1, state: "STATE_FAILED".into(), message: "reverted".into() }.to_string(),
            "Batch 2 failed (STATE_FAILED): reverted"
        );
    }

    #[test]
    fn closeout_is_supported_for_a_deposit_wallet_a_safe_or_a_proxy() {
        assert!(closeout_supported(SignatureType::Poly1271));
        assert!(closeout_supported(SignatureType::GnosisSafe));
        assert!(closeout_supported(SignatureType::Proxy));
        assert!(!closeout_supported(SignatureType::Eoa));
    }

    const SIGNER: Address = Address::repeat_byte(0x44);
    const ELSEWHERE: Address = Address::repeat_byte(0x33);

    #[test]
    fn a_safe_is_known_only_at_the_signers_derived_address() {
        let safe = derive_safe_wallet(SIGNER, POLYGON).unwrap();
        assert_eq!(verified_kind(SignatureType::GnosisSafe, safe, SIGNER), Some(SignatureType::GnosisSafe));
        // Sign-in's fallback for an address it can't place: a wrong address, or a Deposit Wallet not yet deployed.
        assert_eq!(verified_kind(SignatureType::GnosisSafe, ELSEWHERE, SIGNER), None);
    }

    #[test]
    fn a_proxy_wallet_and_an_eoa_are_known_at_their_own_addresses_only() {
        let proxy = derive_proxy_wallet(SIGNER, POLYGON).unwrap();
        assert_eq!(verified_kind(SignatureType::Proxy, proxy, SIGNER), Some(SignatureType::Proxy));
        assert_eq!(verified_kind(SignatureType::Proxy, ELSEWHERE, SIGNER), None);
        assert_eq!(verified_kind(SignatureType::Eoa, SIGNER, SIGNER), Some(SignatureType::Eoa));
        assert_eq!(verified_kind(SignatureType::Eoa, ELSEWHERE, SIGNER), None);
    }

    #[test]
    fn a_deposit_wallet_is_known_from_its_on_chain_check_at_sign_in() {
        assert_eq!(verified_kind(SignatureType::Poly1271, ELSEWHERE, SIGNER), Some(SignatureType::Poly1271));
    }

    #[test]
    fn wallet_kinds_read_as_the_wallet_finder_names_them() {
        use crate::wallet_detect::WalletKind;
        let named = [
            (SignatureType::Poly1271, WalletKind::DepositWallet),
            (SignatureType::GnosisSafe, WalletKind::GnosisSafe),
            (SignatureType::Proxy, WalletKind::ProxyWallet),
        ];
        for (kind, label) in named {
            assert_eq!(wallet_is(kind), format!("a {}", label.label()));
        }
        assert_eq!(wallet_is(SignatureType::Eoa), "a plain wallet (EOA)");
    }

    #[test]
    fn an_unsupported_wallet_says_what_it_is() {
        assert_eq!(
            RedeemError::UnsupportedWallet(wallet_is(SignatureType::Eoa)).to_string(),
            "Closing out from here works with a Polymarket Deposit Wallet, Gnosis Safe or Proxy wallet. This wallet \
             is a plain wallet (EOA)."
        );
        assert_eq!(
            RedeemError::UnsupportedWallet("not a Deposit Wallet").to_string(),
            "Closing out from here works with a Polymarket Deposit Wallet, Gnosis Safe or Proxy wallet. This wallet \
             is not a Deposit Wallet."
        );
    }

    #[test]
    fn a_safe_that_cant_be_used_says_why() {
        assert_eq!(
            RedeemError::UnsupportedWallet(NOT_A_SAFE_1_3_0).to_string(),
            "Closing out from here works with a Polymarket Deposit Wallet, Gnosis Safe or Proxy wallet. This wallet \
             is not a deployed Gnosis Safe 1.3.0."
        );
        assert_eq!(
            RedeemError::SafeOwners.to_string(),
            "This Safe isn't run by this bot's signer alone (its one owner, 1 signature needed), so the bot can't \
             act for it. Nothing was sent."
        );
        assert_eq!(
            RedeemError::SafeGuardSet.to_string(),
            "This Safe has a transaction guard, which could refuse or change what the bot sends. Nothing was sent."
        );
        let text = RedeemError::SafeHashMismatch { safe: B256::repeat_byte(1), ours: B256::repeat_byte(2) }.to_string();
        assert!(text.starts_with("This Safe hashes the close-out as 0x0101"), "{text}");
        assert!(text.ends_with("0202 as the bot would sign it, so nothing was signed or sent."), "{text}");
    }

    /// Hardhat's account #0 and the Safe Polymarket's factory makes for it (py-builder-relayer-client test_safe.py).
    const VECTOR_SIGNER: Address = address!("0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266");
    const VECTOR_SAFE: Address = address!("0xd93B25cb943D14d0d34FBaF01Fc93a0f8b5F6E47");

    #[test]
    fn the_wallet_is_a_safe_only_when_it_is_the_signers_polymarket_safe() {
        assert_eq!(CloseoutWallet::of(VECTOR_SAFE, VECTOR_SIGNER), CloseoutWallet::Safe);
        // Another signer's Safe, the signer itself, and any other wallet take the Deposit Wallet path.
        assert_eq!(CloseoutWallet::of(VECTOR_SAFE, ROUTER), CloseoutWallet::DepositWallet);
        assert_eq!(CloseoutWallet::of(VECTOR_SIGNER, VECTOR_SIGNER), CloseoutWallet::DepositWallet);
        let deposit = address!("0x3393b07edc7ba5180db56eb0c64f8eb3ed018537");
        assert_eq!(CloseoutWallet::of(deposit, VECTOR_SIGNER), CloseoutWallet::DepositWallet);
    }

    #[test]
    fn the_confirmed_digest_commits_to_the_kind_of_wallet() {
        let plan = Plan { wallet: VECTOR_SAFE, calls: Vec::new(), refused: Vec::new() };
        let deposit = CloseoutWallet::DepositWallet.plan_digest(&plan);
        let safe = CloseoutWallet::Safe.plan_digest(&plan);
        assert_eq!(deposit, plan.digest(), "a Deposit Wallet's confirmation is unchanged");
        assert_eq!(safe, keccak256([b"SAFE".as_slice(), plan.digest().as_slice()].concat()));
        assert_ne!(safe, deposit);
    }

    #[test]
    fn the_wallet_is_a_proxy_only_when_it_is_the_signers_polymarket_proxy() {
        let proxy = derive_proxy_wallet(VECTOR_SIGNER, POLYGON).unwrap();
        assert_eq!(CloseoutWallet::of(proxy, VECTOR_SIGNER), CloseoutWallet::Proxy);
        assert_eq!(CloseoutWallet::of(proxy, ROUTER), CloseoutWallet::DepositWallet, "another signer's Proxy");
        assert_eq!(CloseoutWallet::of(VECTOR_SAFE, VECTOR_SIGNER), CloseoutWallet::Safe);
    }

    #[test]
    fn a_proxy_s_confirmed_digest_is_its_own() {
        let plan = Plan { wallet: VECTOR_SAFE, calls: Vec::new(), refused: Vec::new() };
        let proxy = CloseoutWallet::Proxy.plan_digest(&plan);
        assert_eq!(proxy, keccak256([b"PROXY".as_slice(), plan.digest().as_slice()].concat()));
        assert_ne!(proxy, CloseoutWallet::DepositWallet.plan_digest(&plan));
        assert_ne!(proxy, CloseoutWallet::Safe.plan_digest(&plan));
    }

    #[test]
    fn a_proxy_that_cant_be_used_says_why() {
        let tx = B256::repeat_byte(0xcd);
        assert_eq!(
            RedeemError::UnsupportedWallet(NOT_A_POLYMARKET_PROXY).to_string(),
            "Closing out from here works with a Polymarket Deposit Wallet, Gnosis Safe or Proxy wallet. This wallet \
             is not a deployed Polymarket Proxy wallet."
        );
        let refused = |status: u64| RedeemError::RelayHubRefused { status: U256::from(status) }.to_string();
        assert_eq!(
            refused(1),
            "Polymarket's relay hub would refuse this batch as signed (wrong signature). Nothing was sent."
        );
        assert!(refused(2).contains("(wrong relay hub nonce)"), "{}", refused(2));
        assert!(refused(3).contains("(the proxy factory refused it)"), "{}", refused(3));
        assert!(refused(4).contains("(the proxy factory's answer was invalid)"), "{}", refused(4));
        assert!(refused(11).contains("(code 11)"), "{}", refused(11));
        assert_eq!(
            RedeemError::ProxyTestRunFailed("BatchCallFailed".to_owned()).to_string(),
            "The test run of this batch through the Proxy wallet failed: BatchCallFailed. Nothing was sent."
        );
        assert_eq!(
            RedeemError::ProxyCallsFailed { tx }.to_string(),
            format!(
                "The relay hub ran the close-out in transaction {tx}, but its calls failed, so nothing was redeemed."
            )
        );
        assert_eq!(
            RedeemError::ProxyRelayRefused { tx }.to_string(),
            format!("The relay hub refused the close-out in transaction {tx}, so nothing was redeemed.")
        );
        assert_eq!(
            RedeemError::ProxyTxNotRelayed { tx }.to_string(),
            format!(
                "Transaction {tx} didn't relay this close-out's request, which may still run. Check polymarket.com \
                 before trying again."
            )
        );
        assert_eq!(
            RedeemError::ProxyNonceReserved { nonce: U256::from(7u8) }.to_string(),
            "Earlier close-out: a signed relayed transaction at relay hub nonce 7 hasn't settled and may still run. \
             Check polymarket.com before trying again."
        );
        assert_eq!(
            RedeemError::NonceMismatch { relayer: U256::from(8u8), chain: U256::from(7u8) }.to_string(),
            "The relayer's wallet nonce (8) doesn't match the chain's (7). Nothing was sent; try again in a minute."
        );
    }

    #[test]
    fn wallet_mismatch_names_both_wallets() {
        let text = RedeemError::WalletMismatch { planned: ROUTER, read: Address::ZERO }.to_string();
        assert_eq!(
            text,
            "The on-chain checks were read for wallet 0x0000000000000000000000000000000000000000, not \
             0x12121212006e4CD160D18e3f00711DA5c3372600. Nothing was sent; check again."
        );
    }
}

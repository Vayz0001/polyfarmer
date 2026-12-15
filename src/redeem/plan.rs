//! The close-out planner: resolved positions (Data API) plus on-chain facts in, the exact `Router.redeem` calls out,
//! or a typed [`Refusal`] per row. Pure: no I/O, no async.
//!
//! Only position ids come from the browser. Amounts come from the chain, never from the Data API's float sizes.

use std::collections::HashMap;

use alloy::primitives::{Address, Bytes, FixedBytes, Keccak256, B256, U256};
use alloy::sol_types::SolCall;

use super::{RedeemError, Refusal, MAX_CALLS_PER_BATCH, MAX_SELECTED, ROUTER};
use crate::rewards::portfolio;

alloy::sol! {
    interface IRouter {
        function redeem(bytes31 conditionId, uint256 outcomeIndex, uint256 amount);
    }
}

/// A V2 Position ID (ERC-1155 id on PositionManager): module byte, then 30 more condition bytes, then the outcome
/// byte. The first 31 bytes are the condition id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PositionId(U256);

/// The longest decimal uint256 (2^256 - 1 has 78 digits).
const MAX_DECIMAL_DIGITS: usize = 78;
/// The V2 modules v1 closes out: binary and neg-risk markets.
const MODULE_BINARY: u8 = 1;
const MODULE_NEG_RISK: u8 = 2;
/// The refusal text of a call that reached `finalize` without a simulation result: never sent unsimulated.
const NOT_SIMULATED: &str = "not simulated";
/// The refusal text of a call whose simulation was of other calldata (the balance moved in between, say).
const SIMULATED_ANOTHER_CALL: &str = "the simulated call differs from the planned one";

impl PositionId {
    /// A decimal uint256, digits only. Anything else is [`Refusal::IdMismatch`].
    pub fn parse(decimal: &str) -> Result<Self, Refusal> {
        // Plain digits only, checked here rather than left to whatever the radix parser tolerates.
        let digits_only = !decimal.is_empty() && decimal.bytes().all(|b| b.is_ascii_digit());
        if !digits_only || decimal.len() > MAX_DECIMAL_DIGITS {
            return Err(Refusal::IdMismatch);
        }
        U256::from_str_radix(decimal, 10).map(Self).map_err(|_| Refusal::IdMismatch)
    }

    fn be_bytes(&self) -> [u8; 32] {
        B256::from(self.0).0
    }

    /// The top byte: 0 legacy CTF, 1 binary, 2 neg_risk, 3 combo, 4 directional.
    pub fn module_byte(&self) -> u8 {
        let [module, ..] = self.be_bytes();
        module
    }

    /// `id >> 8`, the V2 condition id.
    pub fn condition(&self) -> FixedBytes<31> {
        let [condition @ .., _] = self.be_bytes();
        FixedBytes(condition)
    }

    /// `id & 0xff`: 0 Yes, 1 No.
    pub fn outcome_index(&self) -> u8 {
        let [.., outcome] = self.be_bytes();
        outcome
    }

    pub fn as_u256(&self) -> U256 {
        self.0
    }
}

impl std::fmt::Display for PositionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// What the owner ticked: V2 position ids, parsed at the boundary.
/// De-duplicated, sorted, 1..=[`MAX_SELECTED`]. Only ids come from the browser; amounts never do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection(Vec<PositionId>);

impl Selection {
    pub fn parse(ids: &[String]) -> Result<Self, RedeemError> {
        if ids.is_empty() {
            return Err(RedeemError::NothingSelected);
        }
        let mut parsed = ids
            .iter()
            .map(|id| PositionId::parse(id))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| RedeemError::BadPositionId)?;
        parsed.sort_unstable();
        parsed.dedup();
        if parsed.len() > MAX_SELECTED {
            return Err(RedeemError::TooManySelected { max: MAX_SELECTED });
        }
        Ok(Self(parsed))
    }

    pub fn contains(&self, id: &PositionId) -> bool {
        self.0.binary_search(id).is_ok()
    }

    pub fn ids(&self) -> &[PositionId] {
        &self.0
    }
}

/// Facts read from the chain for the rows of one wallet (filled by U2; plain data here).
#[derive(Debug, Clone)]
pub struct ChainFacts {
    /// The wallet every balance and simulation below was read for.
    pub wallet: Address,
    /// `PositionManager.balanceOf(wallet, id)`.
    pub balances: HashMap<PositionId, U256>,
    /// `getPayout(id, balance)`; `None` = reverted (unresolved).
    pub payouts: HashMap<PositionId, Option<U256>>,
    /// The `eth_call` per call; absent = not simulated yet.
    pub simulation: HashMap<PositionId, Simulation>,
}

impl ChainFacts {
    /// No facts yet, for `wallet`.
    pub fn new(wallet: Address) -> Self {
        Self { wallet, balances: HashMap::new(), payouts: HashMap::new(), simulation: HashMap::new() }
    }
}

/// One `eth_call` from the wallet: the exact call simulated, and how it went. A result only counts for a planned call
/// with the same target and calldata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Simulation {
    pub target: Address,
    pub data: Bytes,
    pub result: Result<(), String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedCall {
    pub position: PositionId,
    pub condition: FixedBytes<31>,
    pub outcome_index: u8,
    /// The on-chain balance, never more.
    pub amount: U256,
    /// Base units of pUSD.
    pub payout: U256,
    /// "<bucket> · <outcome>", stored in closeout.json.
    pub label: String,
    /// `group_item_title`, else the title (dialog column).
    pub bucket: String,
    /// "Yes" / "No" (dialog column).
    pub outcome: String,
    /// Dialog subtitle and grouping; memory only, not stored.
    pub event_title: String,
    /// Always [`ROUTER`].
    pub target: Address,
    /// `redeem(bytes31,uint256,uint256)` calldata.
    pub data: Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedRow {
    pub label: String,
    pub token_id: String,
    pub reason: Refusal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub wallet: Address,
    pub calls: Vec<PlannedCall>,
    pub refused: Vec<RefusedRow>,
}

impl Plan {
    /// The calls in relayer batches of at most [`MAX_CALLS_PER_BATCH`].
    pub fn batches(&self) -> std::slice::Chunks<'_, PlannedCall> {
        self.calls.chunks(MAX_CALLS_PER_BATCH)
    }

    /// pUSD base units the wallet receives.
    pub fn total_payout(&self) -> U256 {
        // Payouts are pUSD base units: their sum can't come near 2^256.
        self.calls.iter().fold(U256::ZERO, |sum, call| sum.saturating_add(call.payout))
    }

    /// keccak256 over wallet ++ for each call (target ++ data), in order.
    pub fn digest(&self) -> B256 {
        // Every call is a fixed-size redeem, so the concatenation needs no length prefixes to be unambiguous.
        let mut hasher = Keccak256::new();
        hasher.update(self.wallet);
        for call in &self.calls {
            hasher.update(call.target);
            hasher.update(&call.data);
        }
        hasher.finalize()
    }
}

/// Steps 1-6 of the routing, from Data API fields only (no chain facts). The Positions table uses it to disable
/// checkboxes up front, so the rule lives in one place. `tracked` = condition ids of farming legs.
pub fn precheck(row: &portfolio::Position, tracked: &[String]) -> Result<PositionId, Refusal> {
    if !row.redeemable || row.status != "REDEEMABLE" {
        return Err(Refusal::NotResolved);
    }
    let module = match row.metadata.module_id {
        Some(module @ (MODULE_BINARY | MODULE_NEG_RISK)) => module,
        Some(0) => return Err(Refusal::LegacyCtf),
        Some(3) => return Err(Refusal::Combo),
        Some(4) => return Err(Refusal::Directional),
        Some(other) => return Err(Refusal::UnknownModule(other)),
        None => return Err(Refusal::UnknownModule(u8::MAX)),
    };
    let id = PositionId::parse(&row.token_id)?;
    if id.module_byte() != module {
        return Err(Refusal::IdMismatch);
    }
    // The Data API pads the 31-byte condition id with a zero outcome byte.
    let condition_id = format!("0x{}00", hex::encode(id.condition()));
    if !row.condition_id.eq_ignore_ascii_case(&condition_id) {
        return Err(Refusal::IdMismatch);
    }
    match row.outcome_index {
        Some(index @ (0 | 1)) if index == u32::from(id.outcome_index()) => {}
        Some(0 | 1) => return Err(Refusal::IdMismatch),
        _ => return Err(Refusal::UnlabeledOutcome),
    }
    if tracked.iter().any(|c| c.eq_ignore_ascii_case(&condition_id)) {
        return Err(Refusal::TrackedMarket);
    }
    Ok(id)
}

/// Rows -> candidate calls (no simulation yet), for exactly the selected ids. `tracked` = condition ids of farming
/// legs. Rows not selected are ignored; a selected id with no row gets [`Refusal::NotInPositions`]. Facts read for
/// another wallet are [`RedeemError::WalletMismatch`].
pub fn candidates(
    wallet: Address,
    selection: &Selection,
    rows: &[portfolio::Position],
    facts: &ChainFacts,
    tracked: &[String],
) -> Result<Plan, RedeemError> {
    same_wallet(wallet, facts)?;
    // The first row per selected id wins, so a row listed twice is planned once.
    let mut by_id: HashMap<PositionId, &portfolio::Position> = HashMap::new();
    for row in rows {
        if let Ok(id) = PositionId::parse(&row.token_id) {
            if selection.contains(&id) {
                by_id.entry(id).or_insert(row);
            }
        }
    }
    let mut calls = Vec::new();
    let mut refused = Vec::new();
    for id in selection.ids() {
        let Some(row) = by_id.get(id) else {
            refused.push(RefusedRow {
                label: unlisted_label(id),
                token_id: id.to_string(),
                reason: Refusal::NotInPositions,
            });
            continue;
        };
        match plan_row(row, facts, tracked) {
            Ok(call) => calls.push(call),
            Err(reason) => {
                refused.push(RefusedRow { label: RowLabels::of(row).label(), token_id: row.token_id.clone(), reason })
            }
        }
    }
    calls.sort_by_key(|call| (call.condition, call.outcome_index));
    Ok(Plan { wallet, calls, refused })
}

/// One selected row through steps 1-8.
fn plan_row(row: &portfolio::Position, facts: &ChainFacts, tracked: &[String]) -> Result<PlannedCall, Refusal> {
    let position = precheck(row, tracked)?;
    let amount = facts.balances.get(&position).copied().filter(|b| !b.is_zero()).ok_or(Refusal::ZeroBalance)?;
    let payout = facts.payouts.get(&position).copied().flatten().ok_or(Refusal::NotResolved)?;
    let condition = position.condition();
    let outcome_index = position.outcome_index();
    let labels = RowLabels::of(row);
    Ok(PlannedCall {
        position,
        condition,
        outcome_index,
        amount,
        payout,
        label: labels.label(),
        bucket: labels.bucket,
        outcome: labels.outcome,
        event_title: row.event_title.clone(),
        target: ROUTER,
        data: redeem_calldata(condition, outcome_index, amount),
    })
}

struct RowLabels {
    bucket: String,
    outcome: String,
}

impl RowLabels {
    fn of(row: &portfolio::Position) -> Self {
        let bucket = if row.group_item_title.is_empty() { &row.title } else { &row.group_item_title };
        Self { bucket: bucket.clone(), outcome: row.outcome.clone() }
    }

    fn label(&self) -> String {
        format!("{} · {}", self.bucket, self.outcome)
    }
}

/// A selected id with no row has no title to show: its id, shortened.
fn unlisted_label(id: &PositionId) -> String {
    let digits = id.to_string();
    match (digits.get(..6), digits.get(digits.len().saturating_sub(4)..)) {
        (Some(head), Some(tail)) if digits.len() > 12 => format!("Position {head}…{tail}"),
        _ => format!("Position {digits}"),
    }
}

/// Drops the calls whose simulation failed, never ran, or was of a different call into `refused` as
/// [`Refusal::SimulationFailed`]. Facts for another wallet than the plan's are refused whole.
pub fn finalize(plan: Plan, facts: &ChainFacts) -> Result<Plan, RedeemError> {
    same_wallet(plan.wallet, facts)?;
    let Plan { wallet, calls, mut refused } = plan;
    let mut kept = Vec::with_capacity(calls.len());
    for call in calls {
        let why = match facts.simulation.get(&call.position) {
            Some(sim) if sim.target != call.target || sim.data != call.data => SIMULATED_ANOTHER_CALL.to_string(),
            Some(Simulation { result: Ok(()), .. }) => {
                kept.push(call);
                continue;
            }
            Some(Simulation { result: Err(why), .. }) => why.clone(),
            None => NOT_SIMULATED.to_string(),
        };
        refused.push(RefusedRow {
            label: call.label,
            token_id: call.position.to_string(),
            reason: Refusal::SimulationFailed(why),
        });
    }
    Ok(Plan { wallet, calls: kept, refused })
}

/// Balances and simulations only count for the wallet they were read for.
fn same_wallet(planned: Address, facts: &ChainFacts) -> Result<(), RedeemError> {
    if facts.wallet == planned {
        Ok(())
    } else {
        Err(RedeemError::WalletMismatch { planned, read: facts.wallet })
    }
}

/// `Router.redeem(conditionId, outcomeIndex, amount)` calldata.
pub fn redeem_calldata(condition: FixedBytes<31>, outcome_index: u8, amount: U256) -> Bytes {
    IRouter::redeemCall { conditionId: condition, outcomeIndex: U256::from(outcome_index), amount }.abi_encode().into()
}

#[cfg(test)]
mod tests {
    use alloy::primitives::keccak256;

    use super::*;

    /// The test wallet's "<20 · Yes" token (Elon Musk # tweets, Dec 8-15 2026): module 2, outcome 0.
    const ELON_YES: &str = "1354238843633885667946301270183060488702138738987191808289943543684087676928";
    const ELON_CONDITION: &str = "02fe78d67baa3ba0288f333ab8e0efaba6001e000000000000000000000000";
    const WALLET: Address = alloy::primitives::address!("0x3393b07edc7ba5180db56eb0c64f8eb3ed018537");
    /// 10 shares in base units (6 decimals).
    const TEN: U256 = U256::from_limbs([10_000_000, 0, 0, 0]);

    fn pid(s: &str) -> PositionId {
        PositionId::parse(s).unwrap()
    }

    /// The `k`-th market of the Elon event (each has its own condition), outcome `outcome`.
    fn elon_id(k: u64, outcome: u8) -> PositionId {
        let base = pid(ELON_YES).as_u256();
        PositionId(base + U256::from(k) * U256::from(256) + U256::from(outcome))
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
            "event_title": "Elon Musk # tweets December 8 - December 15, 2026?",
            "group_item_title": format!("b{k:02}"),
            "outcome": if id.outcome_index() == 0 { "Yes" } else { "No" },
            "outcome_index": id.outcome_index(),
        }))
        .unwrap()
    }

    /// The test wallet's 29 resolved rows: 10 shares each of Yes in 29 buckets.
    fn elon_rows(n: u64) -> Vec<portfolio::Position> {
        (0..n).map(|k| row(elon_id(k, 0))).collect()
    }

    /// Every id holds 10 shares, pays `payout` and simulates fine.
    fn facts(ids: &[PositionId], payout: u64) -> ChainFacts {
        let mut f = ChainFacts::new(WALLET);
        for id in ids {
            f.balances.insert(*id, TEN);
            f.payouts.insert(*id, Some(U256::from(payout)));
            f.simulation.insert(*id, simulated(*id, TEN, Ok(())));
        }
        f
    }

    /// The simulation of redeeming `amount` of `id`.
    fn simulated(id: PositionId, amount: U256, result: Result<(), String>) -> Simulation {
        Simulation { target: ROUTER, data: redeem_calldata(id.condition(), id.outcome_index(), amount), result }
    }

    fn ids_of(rows: &[portfolio::Position]) -> Vec<PositionId> {
        rows.iter().map(|r| pid(&r.token_id)).collect()
    }

    fn select(ids: &[PositionId]) -> Selection {
        Selection::parse(&ids.iter().map(|i| i.to_string()).collect::<Vec<_>>()).unwrap()
    }

    /// Plans every given row, selected, with healthy chain facts.
    fn plan_all(rows: &[portfolio::Position]) -> Plan {
        if rows.is_empty() {
            // An empty selection never gets this far (`NothingSelected`); this is the empty plan it would make.
            return Plan { wallet: WALLET, calls: Vec::new(), refused: Vec::new() };
        }
        let ids = ids_of(rows);
        candidates(WALLET, &select(&ids), rows, &facts(&ids, 0), &[]).unwrap()
    }

    /// The refusal `candidates` gives one selected row, healthy chain facts.
    fn refusal_of(r: &portfolio::Position, f: &ChainFacts, tracked: &[String]) -> Refusal {
        let id = pid(&r.token_id);
        let plan = candidates(WALLET, &select(&[id]), std::slice::from_ref(r), f, tracked).unwrap();
        assert!(plan.calls.is_empty(), "{:?}", plan.calls);
        assert_eq!(plan.refused.len(), 1);
        assert_eq!(plan.refused[0].token_id, r.token_id);
        plan.refused[0].reason.clone()
    }

    #[test]
    fn position_id_splits_into_module_condition_and_outcome() {
        let yes = pid(ELON_YES);
        assert_eq!(yes.module_byte(), 2);
        assert_eq!(yes.outcome_index(), 0);
        assert_eq!(hex::encode(yes.condition()), ELON_CONDITION);
        assert_eq!(yes.to_string(), ELON_YES);

        let no = pid("1354238843633885667946301270183060488702138738987191808289943543684087676929");
        assert_eq!(no.outcome_index(), 1);
        assert_eq!(no.condition(), yes.condition());
        assert_eq!(no.module_byte(), 2);

        // 2^256 - 1 is the largest id; 2^256 is not one.
        let max = "115792089237316195423570985008687907853269984665640564039457584007913129639935";
        assert_eq!(pid(max).as_u256(), U256::MAX);
        assert_eq!(pid(max).module_byte(), 0xff);
        for bad in [
            "115792089237316195423570985008687907853269984665640564039457584007913129639936",
            "12x",
            "-1",
            "+1",
            "",
            " 1",
            "1_0",
            "0x10",
            "1".repeat(79).as_str(),
        ] {
            assert_eq!(PositionId::parse(bad), Err(Refusal::IdMismatch), "{bad:?}");
        }
    }

    #[test]
    fn redeem_calldata_is_selector_then_three_words() {
        // keccak256("redeem(bytes31,uint256,uint256)") = d217a3cc5547e543…, computed outside alloy (a standalone
        // Keccak-256 checked against keccak256("") and transfer(address,uint256) = a9059cbb).
        assert_eq!(&keccak256("redeem(bytes31,uint256,uint256)")[..4], [0xd2, 0x17, 0xa3, 0xcc]);
        let data = redeem_calldata(pid(ELON_YES).condition(), 1, TEN);
        let expected = [
            "d217a3cc",
            // bytes31 is left-aligned in its 32-byte word: the condition, then one zero byte.
            "02fe78d67baa3ba0288f333ab8e0efaba6001e000000000000000000000000",
            "00",
            // outcomeIndex = 1
            "0000000000000000000000000000000000000000000000000000000000000001",
            // amount = 10_000_000 = 0x989680
            "0000000000000000000000000000000000000000000000000000000000989680",
        ]
        .concat();
        assert_eq!(hex::encode(&data), expected);
        assert_eq!(data.len(), 4 + 3 * 32);
    }

    #[test]
    fn selection_is_parsed_at_the_boundary() {
        let s = |ids: &[&str]| Selection::parse(&ids.iter().map(|i| i.to_string()).collect::<Vec<_>>());
        assert!(matches!(s(&[]), Err(RedeemError::NothingSelected)));
        for bad in ["12x", "-1", "", &"9".repeat(79)] {
            assert!(matches!(s(&["1", bad]), Err(RedeemError::BadPositionId)), "{bad:?}");
        }

        let many: Vec<String> = (1..=MAX_SELECTED + 1).map(|i| i.to_string()).collect();
        assert!(matches!(Selection::parse(&many), Err(RedeemError::TooManySelected { max: MAX_SELECTED })));
        assert_eq!(Selection::parse(&many[..MAX_SELECTED]).unwrap().ids().len(), MAX_SELECTED);
        // Duplicates count once, so 150 distinct ids plus a repeat are still allowed.
        let mut repeated = many[..MAX_SELECTED].to_vec();
        repeated.push("1".into());
        assert_eq!(Selection::parse(&repeated).unwrap().ids().len(), MAX_SELECTED);

        let twice = s(&[ELON_YES, ELON_YES]).unwrap();
        assert_eq!(twice.ids(), [pid(ELON_YES)]);
        assert_eq!(s(&["3", "1", "2"]).unwrap(), s(&["2", "3", "1"]).unwrap());
        assert_eq!(s(&["3", "1", "2"]).unwrap().ids(), [pid("1"), pid("2"), pid("3")]);
        assert!(twice.contains(&pid(ELON_YES)));
        assert!(!twice.contains(&pid("1")));
    }

    #[test]
    fn only_the_selected_rows_are_planned() {
        let rows = elon_rows(29);
        let chosen = elon_id(7, 0);
        let plan = candidates(WALLET, &select(&[chosen]), &rows, &facts(&ids_of(&rows), 0), &[]).unwrap();
        assert_eq!(plan.wallet, WALLET);
        assert_eq!(plan.calls.len(), 1);
        assert!(plan.refused.is_empty(), "unselected rows are not refused, just left out");
        let call = &plan.calls[0];
        assert_eq!(call.position, chosen);
        assert_eq!(call.condition, chosen.condition());
        assert_eq!(call.outcome_index, 0);
        assert_eq!(call.amount, TEN);
        assert_eq!(call.payout, U256::ZERO);
        assert_eq!(call.target, ROUTER);
        assert_eq!(call.data, redeem_calldata(chosen.condition(), 0, TEN));
        assert_eq!(call.bucket, "b07");
        assert_eq!(call.outcome, "Yes");
        assert_eq!(call.label, "b07 · Yes");
        assert_eq!(call.event_title, "Elon Musk # tweets December 8 - December 15, 2026?");

        let all = plan_all(&rows);
        assert_eq!(all.calls.len(), 29);
        assert!(all.refused.is_empty());
    }

    #[test]
    fn a_selected_id_without_a_row_is_not_in_positions() {
        let rows = elon_rows(3);
        let gone = elon_id(40, 1);
        let plan = candidates(WALLET, &select(&[elon_id(1, 0), gone]), &rows, &facts(&ids_of(&rows), 0), &[]).unwrap();
        assert_eq!(plan.calls.len(), 1);
        assert_eq!(plan.refused.len(), 1);
        assert_eq!(plan.refused[0].reason, Refusal::NotInPositions);
        assert_eq!(plan.refused[0].token_id, gone.to_string());
        assert!(!plan.refused[0].label.is_empty());

        let empty = candidates(WALLET, &select(&[gone]), &[], &ChainFacts::new(WALLET), &[]).unwrap();
        assert!(empty.calls.is_empty());
        assert_eq!(empty.refused.iter().map(|r| &r.reason).collect::<Vec<_>>(), [&Refusal::NotInPositions]);
    }

    #[test]
    fn duplicate_rows_give_one_call_and_yes_plus_no_give_two() {
        let r = row(elon_id(2, 0));
        let plan = plan_all(&[r.clone(), r]);
        assert_eq!(plan.calls.len(), 1);
        assert!(plan.refused.is_empty());

        let pair = plan_all(&[row(elon_id(2, 1)), row(elon_id(2, 0))]);
        assert_eq!(pair.calls.iter().map(|c| c.outcome_index).collect::<Vec<_>>(), [0, 1]);
        assert_eq!(pair.calls[0].condition, pair.calls[1].condition);
        assert_eq!(pair.calls[1].label, "b02 · No");
    }

    #[test]
    fn the_amount_is_the_on_chain_balance_not_the_data_api_size() {
        let r = row(elon_id(0, 0));
        assert_eq!(r.current_size.to_string(), "10");
        let id = pid(&r.token_id);
        let mut f = facts(&[id], 0);
        let held = U256::from(9_999_999u64);
        f.balances.insert(id, held);
        f.payouts.insert(id, Some(held));
        let plan = candidates(WALLET, &select(&[id]), &[r], &f, &[]).unwrap();
        assert_eq!(plan.calls[0].amount, held);
        assert_eq!(plan.calls[0].payout, held);
        assert_eq!(plan.calls[0].data, redeem_calldata(id.condition(), 0, held));
    }

    #[test]
    fn each_refusal_from_the_data_api() {
        let id = elon_id(3, 0);
        let healthy = facts(&[id], 0);
        let with = |edit: &dyn Fn(&mut portfolio::Position)| {
            let mut r = row(id);
            edit(&mut r);
            refusal_of(&r, &healthy, &[])
        };
        assert_eq!(with(&|r| r.redeemable = false), Refusal::NotResolved);
        assert_eq!(with(&|r| r.status = "OPEN".into()), Refusal::NotResolved);
        assert_eq!(with(&|r| r.metadata.module_id = Some(0)), Refusal::LegacyCtf);
        assert_eq!(with(&|r| r.metadata.module_id = Some(3)), Refusal::Combo);
        assert_eq!(with(&|r| r.metadata.module_id = Some(4)), Refusal::Directional);
        assert_eq!(with(&|r| r.metadata.module_id = Some(9)), Refusal::UnknownModule(9));
        assert_eq!(with(&|r| r.metadata.module_id = None), Refusal::UnknownModule(255));
        // Module 1 (binary) is routed like 2, so a 2-byte id under module 1 disagrees.
        assert_eq!(with(&|r| r.metadata.module_id = Some(1)), Refusal::IdMismatch);
        assert_eq!(with(&|r| r.outcome_index = Some(999)), Refusal::UnlabeledOutcome);
        assert_eq!(with(&|r| r.outcome_index = Some(2)), Refusal::UnlabeledOutcome);
        assert_eq!(with(&|r| r.outcome_index = None), Refusal::UnlabeledOutcome);
        assert_eq!(with(&|r| r.outcome_index = Some(1)), Refusal::IdMismatch);
        assert_eq!(with(&|r| r.condition_id = format!("0x{}01", ELON_CONDITION)), Refusal::IdMismatch);
        assert_eq!(with(&|r| r.condition_id = format!("0x{}", ELON_CONDITION)), Refusal::IdMismatch);
        assert_eq!(with(&|r| r.condition_id = String::new()), Refusal::IdMismatch);

        let tracked = row(id).condition_id.to_uppercase().replace("0X", "0x");
        assert_eq!(refusal_of(&row(id), &healthy, &[tracked]), Refusal::TrackedMarket);
    }

    #[test]
    fn a_binary_module_row_is_planned() {
        // Module 1: the same layout with a 0x01 top byte.
        let binary = PositionId(pid(ELON_YES).as_u256() ^ (U256::from(3u8) << 248));
        assert_eq!(binary.module_byte(), 1);
        let mut r = row(binary);
        r.outcome = "Northwestern".into();
        r.group_item_title = String::new();
        r.title = "Penn State vs. Northwestern".into();
        let plan = plan_all(&[r]);
        assert_eq!(plan.calls.len(), 1);
        assert_eq!(plan.calls[0].label, "Penn State vs. Northwestern · Northwestern");
        assert_eq!(plan.calls[0].bucket, "Penn State vs. Northwestern");
    }

    #[test]
    fn a_row_whose_token_id_is_not_a_number_is_refused() {
        let mut r = row(elon_id(0, 0));
        r.token_id = "not-a-number".into();
        assert_eq!(precheck(&r, &[]), Err(Refusal::IdMismatch));
    }

    #[test]
    fn each_refusal_from_the_chain() {
        let id = elon_id(5, 1);
        let r = row(id);

        let mut zero = facts(&[id], 0);
        zero.balances.insert(id, U256::ZERO);
        assert_eq!(refusal_of(&r, &zero, &[]), Refusal::ZeroBalance);
        let mut unread = facts(&[id], 0);
        unread.balances.clear();
        assert_eq!(refusal_of(&r, &unread, &[]), Refusal::ZeroBalance);

        let mut reverted = facts(&[id], 0);
        reverted.payouts.insert(id, None);
        assert_eq!(refusal_of(&r, &reverted, &[]), Refusal::NotResolved);
        let mut no_payout = facts(&[id], 0);
        no_payout.payouts.clear();
        assert_eq!(refusal_of(&r, &no_payout, &[]), Refusal::NotResolved);
    }

    #[test]
    fn precheck_agrees_with_candidates_on_data_api_refusals() {
        let mut rows = Vec::new();
        let edits: [&dyn Fn(&mut portfolio::Position); 8] = [
            &|r| r.redeemable = false,
            &|r| r.metadata.module_id = Some(0),
            &|r| r.metadata.module_id = Some(3),
            &|r| r.metadata.module_id = Some(4),
            &|r| r.metadata.module_id = Some(7),
            &|r| r.outcome_index = Some(999),
            &|r| r.condition_id = "0x00".into(),
            &|_| {},
        ];
        for (k, edit) in (0u64..).zip(edits) {
            let mut r = row(elon_id(k, 0));
            edit(&mut r);
            rows.push(r);
        }
        let tracked = [rows[7].condition_id.clone()];
        let ids = ids_of(&rows);
        let plan = candidates(WALLET, &select(&ids), &rows, &facts(&ids, 0), &tracked).unwrap();
        assert!(plan.calls.is_empty());
        assert_eq!(plan.refused.len(), rows.len());
        for r in &rows {
            let from_plan = plan.refused.iter().find(|x| x.token_id == r.token_id).map(|x| x.reason.clone());
            assert_eq!(precheck(r, &tracked).err(), from_plan, "{}", r.token_id);
        }
        let ok = row(elon_id(20, 1));
        assert_eq!(precheck(&ok, &tracked), Ok(elon_id(20, 1)));
    }

    #[test]
    fn calls_come_in_batches_of_fifteen() {
        let sizes = |n: u64| plan_all(&elon_rows(n)).batches().map(<[PlannedCall]>::len).collect::<Vec<_>>();
        assert!(sizes(0).is_empty());
        assert_eq!(sizes(1), [1]);
        assert_eq!(sizes(15), [15]);
        assert_eq!(sizes(16), [15, 1]);
        assert_eq!(sizes(29), [15, 14]);
    }

    #[test]
    fn total_payout_sums_the_calls() {
        let rows = elon_rows(3);
        let ids = ids_of(&rows);
        let mut f = facts(&ids, 0);
        f.payouts.insert(ids[1], Some(TEN));
        f.payouts.insert(ids[2], Some(U256::from(5u8)));
        let plan = candidates(WALLET, &select(&ids), &rows, &f, &[]).unwrap();
        assert_eq!(plan.total_payout(), TEN + U256::from(5u8));
        assert_eq!(plan_all(&[]).total_payout(), U256::ZERO);
    }

    #[test]
    fn digest_is_stable_and_covers_wallet_targets_and_calldata() {
        let rows = elon_rows(20);
        let ids = ids_of(&rows);
        let plan = plan_all(&rows);

        let mut reversed_rows = rows.clone();
        reversed_rows.reverse();
        let mut reversed_ids = ids.clone();
        reversed_ids.reverse();
        let again = candidates(WALLET, &select(&reversed_ids), &reversed_rows, &facts(&reversed_ids, 0), &[]).unwrap();
        assert_eq!(again.digest(), plan.digest());

        let mut expected = WALLET.to_vec();
        for c in &plan.calls {
            expected.extend_from_slice(c.target.as_slice());
            expected.extend_from_slice(&c.data);
        }
        assert_eq!(plan.digest(), keccak256(&expected));

        let mut f = facts(&ids, 0);
        f.balances.insert(ids[4], TEN - U256::from(1u8));
        let one_less = candidates(WALLET, &select(&ids), &rows, &f, &[]).unwrap();
        assert_ne!(one_less.digest(), plan.digest());

        let mut other_facts = facts(&ids, 0);
        other_facts.wallet = Address::ZERO;
        let other_wallet = candidates(Address::ZERO, &select(&ids), &rows, &other_facts, &[]).unwrap();
        assert_ne!(other_wallet.digest(), plan.digest());
    }

    #[test]
    fn calls_are_sorted_by_condition_then_outcome() {
        let plan = plan_all(&[row(elon_id(3, 1)), row(elon_id(1, 0)), row(elon_id(3, 0)), row(elon_id(2, 1))]);
        let order: Vec<_> = plan.calls.iter().map(|c| c.position).collect();
        assert_eq!(order, [elon_id(1, 0), elon_id(2, 1), elon_id(3, 0), elon_id(3, 1)]);
    }

    #[test]
    fn finalize_moves_failed_or_missing_simulations_to_refused() {
        let rows = elon_rows(4);
        let ids = ids_of(&rows);
        let mut f = facts(&ids, 0);
        let plan = candidates(WALLET, &select(&ids), &rows, &f, &[]).unwrap();
        f.simulation.insert(ids[1], simulated(ids[1], TEN, Err("BatchCallFailed(0)".into())));
        f.simulation.remove(&ids[3]);
        let done = finalize(plan, &f).unwrap();
        assert_eq!(done.calls.iter().map(|c| c.position).collect::<Vec<_>>(), [ids[0], ids[2]]);
        let reasons: Vec<_> = done.refused.iter().map(|r| (r.token_id.clone(), r.reason.clone())).collect();
        assert_eq!(
            reasons,
            [
                (ids[1].to_string(), Refusal::SimulationFailed("BatchCallFailed(0)".into())),
                (ids[3].to_string(), Refusal::SimulationFailed("not simulated".into())),
            ]
        );
        assert_eq!(done.refused[0].label, "b01 · Yes");
    }

    #[test]
    fn finalize_keeps_earlier_refusals() {
        let rows = elon_rows(2);
        let ids = ids_of(&rows);
        let mut f = facts(&ids, 0);
        f.balances.insert(ids[0], U256::ZERO);
        let plan = finalize(candidates(WALLET, &select(&ids), &rows, &f, &[]).unwrap(), &f).unwrap();
        assert_eq!(plan.calls.len(), 1);
        assert_eq!(plan.refused.iter().map(|r| &r.reason).collect::<Vec<_>>(), [&Refusal::ZeroBalance]);
    }

    #[test]
    fn finalize_refuses_a_simulation_of_a_different_call() {
        let rows = elon_rows(3);
        let ids = ids_of(&rows);
        let mut f = facts(&ids, 0);
        // Simulated while the wallet held 10 shares of ids[1]; planned after it dropped to 9.999999.
        f.balances.insert(ids[1], U256::from(9_999_999u64));
        let plan = candidates(WALLET, &select(&ids), &rows, &f, &[]).unwrap();
        assert_eq!(plan.calls[1].amount, U256::from(9_999_999u64));
        // The same calldata sent to another contract is not the planned call either.
        f.simulation.insert(ids[2], Simulation { target: Address::ZERO, ..simulated(ids[2], TEN, Ok(())) });
        let done = finalize(plan, &f).unwrap();
        assert_eq!(done.calls.iter().map(|c| c.position).collect::<Vec<_>>(), [ids[0]]);
        let differs = Refusal::SimulationFailed("the simulated call differs from the planned one".into());
        assert_eq!(
            done.refused.iter().map(|r| (r.token_id.clone(), r.reason.clone())).collect::<Vec<_>>(),
            [(ids[1].to_string(), differs.clone()), (ids[2].to_string(), differs)]
        );
    }

    #[test]
    fn facts_read_for_another_wallet_are_refused() {
        let rows = elon_rows(2);
        let ids = ids_of(&rows);
        let mut other = facts(&ids, 0);
        other.wallet = Address::ZERO;
        assert!(matches!(
            candidates(WALLET, &select(&ids), &rows, &other, &[]),
            Err(RedeemError::WalletMismatch { planned: WALLET, read: Address::ZERO })
        ));

        let plan = candidates(WALLET, &select(&ids), &rows, &facts(&ids, 0), &[]).unwrap();
        assert!(matches!(
            finalize(plan, &other),
            Err(RedeemError::WalletMismatch { planned: WALLET, read: Address::ZERO })
        ));
    }
}

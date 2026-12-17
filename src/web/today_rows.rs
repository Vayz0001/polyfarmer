//! Today's reward rows as last seen, per market, so a market that drops out
//! of Polymarket's `rewards/user/markets` list during the day (it left the
//! rewards program) still counts: Polymarket goes on paying what it earned,
//! but lists only markets that have a rewards config now.
//!
//! The today sampler keeps one [`SeenRows`] per wallet and UTC day, merges
//! every fresh list into it ([`SeenRows::merge`]) and saves it beside the
//! day's samples as `<wallet>/YYYY-MM-DD.rows.json` in the samples folder
//! (see `today_samples`), so a restart during the day keeps it. Pruned with
//! the samples.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use alloy::primitives::{Address, B256};
use chrono::NaiveDate;
use polymarket_client_sdk_v2::clob::types::response::{Earning, RewardsConfig, UserRewardsEarningResponse};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::rewards::earned;

/// A day's rows file name ends in this.
const SUFFIX: &str = ".rows.json";

/// Where [`save`] writes before the file is replaced, after its name.
const TEMP: &str = ".tmp";

/// A larger file is refused unread: a day's paying markets fit in a few KiB.
const MAX_FILE_BYTES: u64 = 1024 * 1024;

/// `wallet`'s rows as last seen on `day`: every market that paid it that day,
/// by condition id, as Polymarket last listed it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct SeenRows {
    wallet: Address,
    day: NaiveDate,
    rows: BTreeMap<B256, UserRewardsEarningResponse>,
    /// Changed since last saved.
    unsaved: bool,
}

/// A fresh list with the markets it no longer lists added back.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Merged {
    /// The fresh rows, then the last seen row of each market missing from them.
    pub entries: Arc<Vec<UserRewardsEarningResponse>>,
    /// The markets added back: no longer listed.
    pub unlisted: Arc<BTreeSet<B256>>,
}

impl SeenRows {
    pub(super) fn new(wallet: Address, day: NaiveDate) -> Self {
        SeenRows { wallet, day, rows: BTreeMap::new(), unsaved: false }
    }

    /// Whether these are `wallet`'s rows of `day`.
    pub(super) fn is_for(&self, wallet: Address, day: NaiveDate) -> bool {
        self.wallet == wallet && self.day == day
    }

    /// `fresh`, the list Polymarket gives now, plus the last seen row of every
    /// market that paid today and is missing from it. A fresh row always wins,
    /// even one that paid less than before; a market listed without pay is
    /// forgotten.
    pub(super) fn merge(&mut self, fresh: &[UserRewardsEarningResponse]) -> Merged {
        for e in fresh {
            let changed = if earned(e) > Decimal::ZERO {
                self.rows.insert(e.condition_id, e.clone()).as_ref() != Some(e)
            } else {
                self.rows.remove(&e.condition_id).is_some()
            };
            self.unsaved |= changed;
        }
        let listed: BTreeSet<B256> = fresh.iter().map(|e| e.condition_id).collect();
        let carried: Vec<&UserRewardsEarningResponse> =
            self.rows.values().filter(|e| !listed.contains(&e.condition_id)).collect();
        let unlisted = carried.iter().map(|e| e.condition_id).collect();
        let entries = fresh.iter().cloned().chain(carried.into_iter().cloned()).collect();
        Merged { entries: Arc::new(entries), unlisted: Arc::new(unlisted) }
    }

    /// Changed since last saved (or read).
    pub(super) fn unsaved(&self) -> bool {
        self.unsaved
    }
}

// ── The file ────────────────────────────────────────────────────────────────

/// The file as written. Money is a string, parsed on read, so nothing passes
/// through a float.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    day: NaiveDate,
    rows: Vec<Row>,
}

/// What a page shows of a market's row; the rest (its tokens) isn't kept.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    condition_id: B256,
    question: String,
    market_slug: String,
    event_slug: String,
    image: String,
    rewards_max_spread: String,
    rewards_min_size: String,
    market_competitiveness: String,
    rewards_config: Vec<Config>,
    maker_address: Address,
    earning_percentage: String,
    earnings: Vec<Paid>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    asset_address: Address,
    start_date: NaiveDate,
    end_date: NaiveDate,
    rate_per_day: String,
    total_rewards: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Paid {
    asset_address: Address,
    earnings: String,
    asset_rate: String,
}

impl Row {
    fn of(e: &UserRewardsEarningResponse) -> Self {
        Row {
            condition_id: e.condition_id,
            question: e.question.clone(),
            market_slug: e.market_slug.clone(),
            event_slug: e.event_slug.clone(),
            image: e.image.clone(),
            rewards_max_spread: e.rewards_max_spread.to_string(),
            rewards_min_size: e.rewards_min_size.to_string(),
            market_competitiveness: e.market_competitiveness.to_string(),
            rewards_config: e
                .rewards_config
                .iter()
                .map(|c| Config {
                    asset_address: c.asset_address,
                    start_date: c.start_date,
                    end_date: c.end_date,
                    rate_per_day: c.rate_per_day.to_string(),
                    total_rewards: c.total_rewards.to_string(),
                })
                .collect(),
            maker_address: e.maker_address,
            earning_percentage: e.earning_percentage.to_string(),
            earnings: e
                .earnings
                .iter()
                .map(|a| Paid {
                    asset_address: a.asset_address,
                    earnings: a.earnings.to_string(),
                    asset_rate: a.asset_rate.to_string(),
                })
                .collect(),
        }
    }

    /// Polymarket's row back, or why it can't be.
    fn parse(self) -> Result<UserRewardsEarningResponse, String> {
        let rewards_config = self
            .rewards_config
            .into_iter()
            .map(|c| {
                Ok(RewardsConfig::builder()
                    .asset_address(c.asset_address)
                    .start_date(c.start_date)
                    .end_date(c.end_date)
                    .rate_per_day(amount(&c.rate_per_day)?)
                    .total_rewards(amount(&c.total_rewards)?)
                    .build())
            })
            .collect::<Result<Vec<_>, String>>()?;
        let earnings = self
            .earnings
            .into_iter()
            .map(|a| {
                Ok(Earning::builder()
                    .asset_address(a.asset_address)
                    .earnings(amount(&a.earnings)?)
                    .asset_rate(amount(&a.asset_rate)?)
                    .build())
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(UserRewardsEarningResponse::builder()
            .condition_id(self.condition_id)
            .question(self.question)
            .market_slug(self.market_slug)
            .event_slug(self.event_slug)
            .image(self.image)
            .rewards_max_spread(amount(&self.rewards_max_spread)?)
            .rewards_min_size(amount(&self.rewards_min_size)?)
            .market_competitiveness(amount(&self.market_competitiveness)?)
            .tokens(Vec::new())
            .rewards_config(rewards_config)
            .maker_address(self.maker_address)
            .earning_percentage(amount(&self.earning_percentage)?)
            .earnings(earnings)
            .build())
    }
}

/// A non-negative exact decimal.
fn amount(s: &str) -> Result<Decimal, String> {
    match Decimal::from_str(s) {
        Ok(v) if v >= Decimal::ZERO => Ok(v),
        _ => Err(format!("{s:?} is not an amount")),
    }
}

/// `wallet`'s rows file of `day` in the samples folder `root`.
pub(super) fn file_for(root: &Path, wallet: Address, day: NaiveDate) -> PathBuf {
    super::today_samples::wallet_dir(root, wallet).join(format!("{day}{SUFFIX}"))
}

/// The day a rows file (or one a crash left half-saved, see [`save`]) holds,
/// from its name; `None` for any other file.
pub(super) fn day_of(name: &str) -> Option<NaiveDate> {
    let file = name.strip_suffix(TEMP).unwrap_or(name);
    let day = NaiveDate::parse_from_str(file.strip_suffix(SUFFIX)?, "%Y-%m-%d").ok()?;
    (format!("{day}{SUFFIX}") == file).then_some(day)
}

/// `wallet`'s rows of `day` as saved in the samples folder `root`: none when
/// there is no file. A file that can't be read or isn't that day's rows is
/// an error.
pub(super) async fn load(root: &Path, wallet: Address, day: NaiveDate) -> eyre::Result<SeenRows> {
    let path = file_for(root, wallet, day);
    let fail = |why: &dyn std::fmt::Display| eyre::eyre!("{}: {why}", path.display());
    let file = match tokio::fs::File::open(&path).await {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(SeenRows::new(wallet, day)),
        Err(e) => return Err(fail(&e)),
    };
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes).await.map_err(|e| fail(&e))?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(fail(&format!("larger than {MAX_FILE_BYTES} bytes")));
    }
    let read: File = serde_json::from_slice(&bytes).map_err(|e| fail(&e))?;
    if read.day != day {
        return Err(fail(&format!("holds {}", read.day)));
    }
    let mut seen = SeenRows::new(wallet, day);
    for row in read.rows {
        let row = row.parse().map_err(|e| fail(&e))?;
        seen.rows.insert(row.condition_id, row);
    }
    Ok(seen)
}

/// Save `seen` in the samples folder `root`, owner-only, replacing the day's
/// file whole (a crash leaves the old file or the new, never half of one).
pub(super) async fn save(root: &Path, seen: &mut SeenRows) -> std::io::Result<()> {
    let path = file_for(root, seen.wallet, seen.day);
    let mut folder = tokio::fs::DirBuilder::new();
    folder.recursive(true);
    #[cfg(unix)]
    folder.mode(0o700);
    if let Some(dir) = path.parent() {
        folder.create(dir).await?;
    }
    let file = File { day: seen.day, rows: seen.rows.values().map(Row::of).collect() };
    let bytes = serde_json::to_vec(&file)?;
    let mut temp = path.clone().into_os_string();
    temp.push(TEMP);
    let temp = PathBuf::from(temp);
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut out = options.open(&temp).await?;
    out.write_all(&bytes).await?;
    out.sync_all().await?;
    drop(out);
    tokio::fs::rename(&temp, &path).await?;
    seen.unsaved = false;
    Ok(())
}

#[cfg(test)]
mod tests {
    use rust_decimal_macros::dec;

    use super::*;

    const WALLET: Address = Address::repeat_byte(0x5A);

    fn day(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }

    fn temp_dir() -> PathBuf {
        std::env::temp_dir().join(format!("polyfarmer-rows-{}", uuid::Uuid::new_v4()))
    }

    fn row(id: u8, amounts: &[&str]) -> UserRewardsEarningResponse {
        let zero = format!("0x{}", "0".repeat(40));
        let earnings: Vec<_> = amounts
            .iter()
            .map(|a| serde_json::json!({ "asset_address": zero, "earnings": a, "asset_rate": "0.998" }))
            .collect();
        serde_json::from_value(serde_json::json!({
            "condition_id": B256::repeat_byte(id).to_string(),
            "question": format!("Market {id}?"), "market_slug": "m", "event_slug": "e", "image": "https://i/x.png",
            "rewards_max_spread": "3.5", "rewards_min_size": "50", "market_competitiveness": "1.25",
            "tokens": [{ "token_id": "1", "outcome": "Yes", "price": "0.5", "winner": false }],
            "rewards_config": [{ "asset_address": zero, "start_date": "2026-12-01", "end_date": "2026-12-31",
                                 "rate_per_day": "25", "total_rewards": "750" }],
            "maker_address": format!("0x{}", "5a".repeat(20)), "earning_percentage": "2.5",
            "earnings": earnings,
        }))
        .unwrap()
    }

    fn ids(merged: &Merged) -> Vec<u8> {
        merged.entries.iter().map(|e| e.condition_id[0]).collect()
    }

    #[test]
    fn a_market_missing_from_the_list_is_added_back_as_last_seen() {
        let mut seen = SeenRows::new(WALLET, day("2026-12-17"));
        let first = seen.merge(&[row(1, &["2"]), row(2, &["3.71"]), row(3, &["0"])]);
        assert_eq!(ids(&first), [1, 2, 3]);
        assert!(first.unlisted.is_empty() && seen.unsaved());

        let later = seen.merge(&[row(1, &["2.5"])]);
        assert_eq!(ids(&later), [1, 2], "the market that paid is added back, the one that didn't isn't");
        assert_eq!(later.entries[1], row(2, &["3.71"]), "its last row as Polymarket listed it");
        assert_eq!(*later.unlisted, BTreeSet::from([B256::repeat_byte(2)]));
    }

    #[test]
    fn a_fresh_row_always_wins() {
        let mut seen = SeenRows::new(WALLET, day("2026-12-17"));
        seen.merge(&[row(2, &["3.71"])]);
        let back = seen.merge(&[row(2, &["1.00"])]);
        assert_eq!(*back.entries, [row(2, &["1.00"])], "paid less: taken as is");
        assert!(back.unlisted.is_empty());
        assert_eq!(seen.merge(&[]).entries[0], row(2, &["1.00"]));
        seen.merge(&[row(2, &["0"])]);
        assert!(seen.merge(&[]).entries.is_empty(), "listed without pay: forgotten");
    }

    #[test]
    fn only_a_change_needs_saving() {
        let mut seen = SeenRows::new(WALLET, day("2026-12-17"));
        assert!(!seen.unsaved());
        seen.merge(&[row(1, &["2"])]);
        seen.unsaved = false;
        seen.merge(&[row(1, &["2"])]);
        seen.merge(&[]);
        seen.merge(&[row(3, &["0"])]);
        assert!(!seen.unsaved(), "same rows, a market gone from the list, or one that never paid");
        seen.merge(&[row(1, &["2.01"])]);
        assert!(seen.unsaved());
    }

    #[tokio::test]
    async fn saved_rows_read_back_owner_only() {
        let root = temp_dir();
        let d = day("2026-12-17");
        assert_eq!(load(&root, WALLET, d).await.unwrap(), SeenRows::new(WALLET, d), "no file: none");
        let mut seen = SeenRows::new(WALLET, d);
        seen.merge(&[row(1, &["2", "0.5"]), row(2, &["3.71"])]);
        save(&root, &mut seen).await.unwrap();
        assert!(!seen.unsaved());
        let back = load(&root, WALLET, d).await.unwrap();
        let without_tokens = |id, amounts: &[&str]| {
            let mut e = row(id, amounts);
            e.tokens = Vec::new();
            e
        };
        let rows: Vec<_> = back.rows.values().cloned().collect();
        assert_eq!(rows, [without_tokens(1, &["2", "0.5"]), without_tokens(2, &["3.71"])]);
        assert_eq!(load(&root, WALLET, day("2026-12-18")).await.unwrap().rows.len(), 0, "another day's file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file = file_for(&root, WALLET, d);
            assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(std::fs::metadata(file.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        }
    }

    #[tokio::test]
    async fn a_file_that_is_not_the_days_rows_is_refused() {
        let root = temp_dir();
        let d = day("2026-12-17");
        let mut seen = SeenRows::new(WALLET, d);
        seen.merge(&[row(1, &["2"])]);
        save(&root, &mut seen).await.unwrap();
        let file = file_for(&root, WALLET, d);
        let good = std::fs::read_to_string(&file).unwrap();
        for bad in [
            good.replace("\"2026-12-17\"", "\"2026-12-16\""),
            good.replace("\"earnings\":\"2\"", "\"earnings\":2.0"),
            good.replace("\"earnings\":\"2\"", "\"earnings\":\"-2\""),
            good.replace("\"question\"", "\"surprise\":1,\"question\""),
            good[..good.len() / 2].to_string(),
            "x".repeat(MAX_FILE_BYTES as usize + 1),
        ] {
            assert_ne!(bad, good);
            std::fs::write(&file, &bad).unwrap();
            let e = load(&root, WALLET, d).await.unwrap_err();
            assert!(e.to_string().contains(".rows.json"), "{e}");
        }
    }

    #[test]
    fn only_a_rows_file_name_has_a_day() {
        assert_eq!(day_of("2026-12-17.rows.json"), Some(day("2026-12-17")));
        assert_eq!(day_of("2026-12-17.rows.json.tmp"), Some(day("2026-12-17")), "left by a crash mid-save");
        for other in
            ["2026-12-17.jsonl", "2026-12-17.tmp", "2026-1-7.rows.json", "x.rows.json", "2026-12-17.rows.json.tmp.tmp"]
        {
            assert_eq!(day_of(other), None, "{other}");
        }
    }

    #[test]
    fn the_unlisted_amount_counts_in_the_total() {
        let mut seen = SeenRows::new(WALLET, day("2026-12-17"));
        seen.merge(&[row(1, &["20.00"]), row(2, &["3.85"]), row(3, &["3.71"])]);
        let merged = seen.merge(&[row(1, &["20.10"]), row(2, &["3.85"])]);
        assert_eq!(super::super::rewards::total_earned(&merged.entries), dec!(27.66));
    }
}

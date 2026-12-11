//! The capital the wallet held, day by day: its pUSD balance sampled every
//! hour (the status strip's Balance read) and kept per UTC day, as the exact
//! sum of the day's samples and their count, in `<data dir>/capital.json`,
//! for the last [`KEEP_DAYS`] days. The file names the wallet it belongs to.
//! The share card's APR divides by it, so a deposit or a withdrawal moves the
//! APR only for the days it was held.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use chrono::{DateTime, Days, NaiveDate, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;

use super::shell::balance_read_for;
use super::state::WebState;

/// The file in the data directory.
pub const FILE: &str = "capital.json";

/// Days kept, counted back from the day of the latest sample.
pub const KEEP_DAYS: u64 = 40;

/// A larger file is refused unread: 40 days take about 3 KiB.
const MAX_FILE_BYTES: u64 = 64 * 1024;

/// How often the balance is sampled.
const SAMPLE_EVERY: Duration = Duration::from_secs(3600);

/// The first sample, shortly after start: the wallet address is known by then.
const FIRST_SAMPLE_AFTER: Duration = Duration::from_secs(60);

/// How long a sample waits for a balance read on its way: the read's own
/// worst case, up to four RPCs at 4 s each, then the CLOB's 8 s fallback.
const SAMPLE_WAIT: Duration = Duration::from_secs(30);

/// A wallet address as the file (and the balance cache) keeps it.
pub(super) fn wallet_key(address: &str) -> String {
    address.trim().to_ascii_lowercase()
}

/// One UTC day's samples: their exact sum and how many there were.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DayCapital {
    pub day: NaiveDate,
    pub sum: Decimal,
    pub samples: u32,
}

impl DayCapital {
    /// The day's average balance.
    pub fn average(&self) -> Option<Decimal> {
        self.sum.checked_div(Decimal::from(self.samples))
    }
}

/// One wallet's days sampled, oldest first, one entry a day.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CapitalHistory {
    wallet: String,
    days: Vec<DayCapital>,
}

/// The file as written. Amounts are strings, parsed here, so nothing passes
/// through a float (a JSON number is refused).
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileRepr {
    wallet: String,
    days: Vec<DayRepr>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DayRepr {
    day: NaiveDate,
    sum: String,
    samples: u32,
}

/// Why a capital file couldn't be read.
#[derive(Debug)]
pub enum LoadError {
    /// The file is there but couldn't be read: it is kept as it is.
    Io(std::io::Error),
    /// The file was read but can't be used: it is replaced at the next sample.
    Malformed(String),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoadError::Io(e) => write!(f, "couldn't read it: {e}"),
            LoadError::Malformed(why) => write!(f, "it is malformed ({why})"),
        }
    }
}

/// What [`CapitalHistory::record`] did with a balance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recorded {
    /// Folded into its day.
    Folded,
    /// Its day held values it couldn't fold into (overflow): the day starts
    /// again from this balance.
    Replaced,
    /// A negative balance: not a sample.
    Refused,
}

impl CapitalHistory {
    /// An empty history for `wallet`.
    pub fn new(wallet: &str) -> Self {
        CapitalHistory { wallet: wallet_key(wallet), days: Vec::new() }
    }

    /// Whether this is `wallet`'s history.
    pub fn is_for(&self, wallet: &str) -> bool {
        !self.wallet.is_empty() && self.wallet == wallet_key(wallet)
    }

    /// Parse the file's text. It must name its wallet, and every day must be
    /// unique, with a positive sample count and a sum that isn't negative;
    /// days come out sorted.
    pub fn parse(text: &str) -> Result<Self, LoadError> {
        let repr: FileRepr = serde_json::from_str(text).map_err(|e| LoadError::Malformed(e.to_string()))?;
        if repr.wallet.trim().is_empty() {
            return Err(LoadError::Malformed("no wallet".into()));
        }
        let mut days: Vec<DayCapital> = Vec::with_capacity(repr.days.len());
        for d in repr.days {
            let sum = Decimal::from_str(&d.sum).map_err(|e| LoadError::Malformed(format!("{}: {e}", d.day)))?;
            if d.samples == 0 || sum < Decimal::ZERO {
                return Err(LoadError::Malformed(format!("bad entry for {}", d.day)));
            }
            days.push(DayCapital { day: d.day, sum, samples: d.samples });
        }
        days.sort_by_key(|d| d.day);
        if days.windows(2).any(|w| w[0].day == w[1].day) {
            return Err(LoadError::Malformed("a day appears twice".into()));
        }
        Ok(CapitalHistory { wallet: wallet_key(&repr.wallet), days })
    }

    pub fn to_json(&self) -> serde_json::Result<String> {
        let repr = FileRepr {
            wallet: self.wallet.clone(),
            days: self
                .days
                .iter()
                .map(|d| DayRepr { day: d.day, sum: d.sum.to_string(), samples: d.samples })
                .collect(),
        };
        serde_json::to_string(&repr)
    }

    /// Fold a balance sampled at `at` into its UTC day, then keep only the
    /// [`KEEP_DAYS`] days up to that day: a day after it can't have been
    /// sampled yet, so it goes too.
    pub fn record(&mut self, at: DateTime<Utc>, balance: Decimal) -> Recorded {
        if balance < Decimal::ZERO {
            return Recorded::Refused;
        }
        let day = at.date_naive();
        let fresh = DayCapital { day, sum: balance, samples: 1 };
        let recorded = match self.days.binary_search_by_key(&day, |d| d.day) {
            Ok(i) => {
                let d = &mut self.days[i];
                match (d.sum.checked_add(balance), d.samples.checked_add(1)) {
                    (Some(sum), Some(samples)) => {
                        *d = DayCapital { day, sum, samples };
                        Recorded::Folded
                    }
                    _ => {
                        *d = fresh;
                        Recorded::Replaced
                    }
                }
            }
            Err(i) => {
                self.days.insert(i, fresh);
                Recorded::Folded
            }
        };
        let oldest = day.checked_sub_days(Days::new(KEEP_DAYS - 1)).unwrap_or(NaiveDate::MIN);
        self.days.retain(|d| d.day >= oldest && d.day <= day);
        recorded
    }

    /// The average balance held on `day`, if it was sampled.
    pub fn on(&self, day: NaiveDate) -> Option<Decimal> {
        let i = self.days.binary_search_by_key(&day, |d| d.day).ok()?;
        self.days[i].average()
    }

    pub fn days(&self) -> &[DayCapital] {
        &self.days
    }
}

/// The file's text, read no further than [`MAX_FILE_BYTES`]: `None` when
/// there is no file.
async fn read_capped(path: &Path) -> Result<Option<String>, LoadError> {
    let file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(LoadError::Io(e)),
    };
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes).await.map_err(LoadError::Io)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(LoadError::Malformed(format!("larger than {MAX_FILE_BYTES} bytes")));
    }
    String::from_utf8(bytes).map(Some).map_err(|_| LoadError::Malformed("not UTF-8".into()))
}

/// The history in `dir`'s capital file: `None` when there is none yet.
pub async fn load(dir: &Path) -> Result<Option<CapitalHistory>, LoadError> {
    match read_capped(&dir.join(FILE)).await? {
        Some(text) => CapitalHistory::parse(&text).map(Some),
        None => Ok(None),
    }
}

/// `wallet`'s history for a reader: no history without a wallet, for a file
/// that is another wallet's, or for one it can't use (the sampler warns
/// about that).
pub async fn read(dir: &Path, wallet: Option<&str>) -> CapitalHistory {
    let Some(wallet) = wallet else { return CapitalHistory::default() };
    match load(dir).await {
        Ok(Some(history)) if history.is_for(wallet) => history,
        Ok(_) => CapitalHistory::default(),
        Err(e) => {
            tracing::debug!("capital history ignored: {e}");
            CapitalHistory::default()
        }
    }
}

/// Write `history` to `dir`'s capital file atomically, owner-only.
async fn save(dir: PathBuf, history: &CapitalHistory) -> eyre::Result<()> {
    let json = history.to_json()?;
    tokio::task::spawn_blocking(move || crate::fsutil::write_private_atomic(&dir.join(FILE), json.as_bytes())).await?
}

/// Start sampling the balance: once shortly after start, then every hour.
/// Like the daily summary's loop it runs until the process exits: it holds
/// nothing to release, and each save is atomic.
pub fn spawn_sampler(state: WebState) {
    tokio::spawn(async move {
        let mut sampler = Sampler::new(state.store.dir().to_path_buf());
        let start = tokio::time::Instant::now() + FIRST_SAMPLE_AFTER;
        let mut ticker = tokio::time::interval_at(start, SAMPLE_EVERY);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            // Read once: the balance is read for, and sampled under, this
            // wallet even if Setup switches wallets meanwhile.
            let Some(wallet) = state.wallet_address() else { continue };
            let balance = super::share_card::settled(SAMPLE_WAIT, || balance_read_for(&state, &wallet)).await;
            sampler.sample(&wallet, Utc::now(), balance).await;
        }
    });
}

/// The sampler's history, read from the file before its first sample.
struct Sampler {
    dir: PathBuf,
    /// `None` until the file has been read: while it can't be, nothing is
    /// sampled, so a history that is there is never overwritten.
    history: Option<CapitalHistory>,
}

impl Sampler {
    fn new(dir: PathBuf) -> Self {
        Sampler { dir, history: None }
    }

    /// `wallet`'s history to fold a sample into: the file's, read first if
    /// it hasn't been, or a new one for a file that is another wallet's or
    /// can't be used (with one warning: the next save replaces it). `None`
    /// while the file is there but can't be read.
    async fn history_for(&mut self, wallet: &str) -> Option<&mut CapitalHistory> {
        if self.history.is_none() {
            self.history = match load(&self.dir).await {
                Ok(history) => Some(history.unwrap_or_default()),
                Err(LoadError::Malformed(why)) => {
                    tracing::warn!("{FILE} ignored and rewritten at the next balance sample: it is malformed ({why})");
                    Some(CapitalHistory::default())
                }
                Err(LoadError::Io(e)) => {
                    tracing::warn!("{FILE} can't be read, so the balance isn't sampled until it can: {e}");
                    None
                }
            };
        }
        let history = self.history.as_mut()?;
        if !history.is_for(wallet) {
            *history = CapitalHistory::new(wallet);
        }
        Some(history)
    }

    /// Fold `wallet`'s balance read at `at` into its history and save it; a
    /// read with no value to show (none yet, or failed) is no sample.
    async fn sample(&mut self, wallet: &str, at: DateTime<Utc>, balance: Option<Decimal>) {
        let Some(balance) = balance else { return };
        let dir = self.dir.clone();
        let Some(history) = self.history_for(wallet).await else { return };
        match history.record(at, balance) {
            Recorded::Folded => {}
            Recorded::Replaced => {
                tracing::warn!("{FILE}: a stored value for {} couldn't be used and was replaced", at.date_naive());
            }
            Recorded::Refused => return,
        }
        if let Err(e) = save(dir, history).await {
            tracing::warn!("{FILE} not saved: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use rust_decimal_macros::dec;

    use super::*;

    const A: &str = "0x00000000000000000000000000000000000000AA";
    const B: &str = "0x00000000000000000000000000000000000000bb";

    fn at(rfc3339: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(rfc3339).unwrap().with_timezone(&Utc)
    }

    fn day(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("polyfarmer-capital-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn saved(dir: &Path) -> CapitalHistory {
        load(dir).await.unwrap().unwrap()
    }

    #[test]
    fn samples_of_a_day_make_its_running_average() {
        let mut h = CapitalHistory::new(A);
        h.record(at("2026-12-10T01:00:00Z"), dec!(100));
        h.record(at("2026-12-10T02:00:00Z"), dec!(200));
        assert_eq!(h.days(), [DayCapital { day: day("2026-12-10"), sum: dec!(300), samples: 2 }]);
        assert_eq!(h.on(day("2026-12-10")), Some(dec!(150)));
        h.record(at("2026-12-10T03:00:00Z"), dec!(0));
        assert_eq!(h.on(day("2026-12-10")), Some(dec!(100)));
        assert_eq!(h.on(day("2026-12-09")), None, "a day never sampled has no average");
    }

    /// Decimal all the way, and exact: the file keeps the sum and the count,
    /// and the average is only worked out when asked for.
    #[test]
    fn the_average_is_exact_and_kept_as_a_sum() {
        let mut h = CapitalHistory::new(A);
        for balance in [dec!(1), dec!(0), dec!(0)] {
            h.record(at("2026-12-10T05:00:00Z"), balance);
        }
        assert_eq!(h.on(day("2026-12-10")), Some(dec!(1) / dec!(3)));
        assert!(h.to_json().unwrap().contains(r#""sum":"1","samples":3"#));
    }

    /// Folding into an average already rounded lost the small samples: the
    /// sum keeps them across a save and a reload.
    #[test]
    fn folding_keeps_full_precision_across_a_reload() {
        let reload = |h: &CapitalHistory| CapitalHistory::parse(&h.to_json().unwrap()).unwrap();
        let mut h = CapitalHistory::new(A);
        h.record(at("2026-12-10T01:00:00Z"), dec!(0));
        let mut h = reload(&h);
        h.record(at("2026-12-10T02:00:00Z"), dec!(0.000001));
        let mut h = reload(&h);
        h.record(at("2026-12-10T03:00:00Z"), dec!(0.000001));
        let h = reload(&h);
        assert_eq!(h.on(day("2026-12-10")), Some(dec!(0.000002) / dec!(3)));
    }

    /// Days are UTC days, whatever the offset the moment was written in.
    #[test]
    fn a_new_utc_day_starts_a_new_average() {
        let mut h = CapitalHistory::new(A);
        h.record(at("2026-12-10T23:59:59Z"), dec!(100));
        h.record(at("2026-12-11T00:00:00Z"), dec!(300));
        // 22:00 in New York on Dec 10 is 03:00 UTC on Dec 11.
        h.record(at("2026-12-10T22:00:00-05:00"), dec!(500));
        assert_eq!(h.on(day("2026-12-10")), Some(dec!(100)));
        assert_eq!(h.on(day("2026-12-11")), Some(dec!(400)));
        let days: Vec<NaiveDate> = h.days().iter().map(|d| d.day).collect();
        assert_eq!(days, [day("2026-12-10"), day("2026-12-11")]);
    }

    #[test]
    fn only_the_40_days_up_to_the_sample_are_kept() {
        let mut h = CapitalHistory::new(A);
        let first = day("2026-10-01");
        for i in 0..45 {
            let d = first + chrono::Duration::days(i);
            h.record(d.and_hms_opt(12, 0, 0).unwrap().and_utc(), Decimal::from(i));
        }
        assert_eq!(h.days().len(), 40);
        assert_eq!(h.days()[0].day, first + chrono::Duration::days(5), "the 40th day back from the sample");
        assert_eq!(h.days()[39].day, first + chrono::Duration::days(44));
        // A long gap drops everything older than 40 days before the sample.
        h.record(at("2027-03-01T00:00:00Z"), dec!(1));
        assert_eq!(h.days().len(), 1);
    }

    /// A day after the sample (a clock that was wrong) is dropped, and never
    /// makes the real samples look too old to keep.
    #[test]
    fn a_future_day_never_trims_real_samples() {
        let mut h = CapitalHistory::new(A);
        h.record(at("2030-01-01T00:00:00Z"), dec!(1));
        h.record(at("2026-12-10T05:00:00Z"), dec!(100));
        h.record(at("2026-12-10T06:00:00Z"), dec!(200));
        assert_eq!(h.on(day("2026-12-10")), Some(dec!(150)));
        assert_eq!(h.on(day("2030-01-01")), None, "a day after the sample is dropped");
    }

    #[test]
    fn the_file_names_its_wallet_keeps_decimals_as_strings_and_reads_back() {
        let mut h = CapitalHistory::new(A);
        h.record(at("2026-12-09T01:00:00Z"), dec!(99));
        h.record(at("2026-12-10T01:00:00Z"), dec!(123.45));
        let json = h.to_json().unwrap();
        assert_eq!(
            json,
            r#"{"wallet":"0x00000000000000000000000000000000000000aa","days":[{"day":"2026-12-09","sum":"99","samples":1},{"day":"2026-12-10","sum":"123.45","samples":1}]}"#
        );
        assert_eq!(CapitalHistory::parse(&json).unwrap(), h);
        assert!(h.is_for(A) && h.is_for(&A.to_ascii_lowercase()) && !h.is_for(B));
    }

    #[test]
    fn a_malformed_file_is_refused() {
        let w = r#""wallet":"0xaa""#;
        let cases = [
            String::new(),
            "not json".into(),
            "[]".into(),
            r#"{"days":[]}"#.into(),
            r#"{"wallet":"","days":[]}"#.into(),
            format!(r#"{{{w},"days":[{{"day":"2026-12-10","sum":123.45,"samples":1}}]}}"#),
            format!(r#"{{{w},"days":[{{"day":"2026-12-10","sum":"lots","samples":1}}]}}"#),
            format!(r#"{{{w},"days":[{{"day":"2026-12-10","sum":"-1","samples":1}}]}}"#),
            format!(r#"{{{w},"days":[{{"day":"2026-12-10","sum":"1","samples":0}}]}}"#),
            format!(r#"{{{w},"days":[{{"day":"2026-13-10","sum":"1","samples":1}}]}}"#),
            format!(r#"{{{w},"days":[{{"day":"2026-12-10","avg":"1","samples":1}}]}}"#),
            format!(
                r#"{{{w},"days":[{{"day":"2026-12-10","sum":"1","samples":1}},{{"day":"2026-12-10","sum":"2","samples":1}}]}}"#
            ),
        ];
        for text in cases {
            assert!(matches!(CapitalHistory::parse(&text), Err(LoadError::Malformed(_))), "{text}");
        }
        assert_eq!(CapitalHistory::parse(&format!(r#"{{{w},"days":[]}}"#)).unwrap(), CapitalHistory::new("0xaa"));
    }

    #[tokio::test]
    async fn a_missing_file_is_no_history() {
        let dir = temp_dir();
        assert!(load(&dir).await.unwrap().is_none());
        assert_eq!(read(&dir, Some(A)).await, CapitalHistory::default());
        let mut sampler = Sampler::new(dir.clone());
        sampler.sample(A, at("2026-12-10T01:00:00Z"), Some(dec!(5))).await;
        assert_eq!(saved(&dir).await.on(day("2026-12-10")), Some(dec!(5)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file it can't use is ignored by readers and the sampler, which
    /// replaces it whole at its next sample.
    #[tokio::test]
    async fn a_malformed_file_is_ignored_then_rewritten_at_the_next_sample() {
        let dir = temp_dir();
        std::fs::write(dir.join(FILE), "{ broken").unwrap();
        assert_eq!(read(&dir, Some(A)).await, CapitalHistory::default());
        let mut sampler = Sampler::new(dir.clone());
        sampler.sample(A, at("2026-12-10T01:00:00Z"), Some(dec!(42))).await;
        let saved = saved(&dir).await;
        assert_eq!(saved.on(day("2026-12-10")), Some(dec!(42)));
        assert_eq!(read(&dir, Some(A)).await, saved);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file past the size cap is refused unread, then replaced.
    #[tokio::test]
    async fn an_oversized_file_is_malformed_and_replaced() {
        let dir = temp_dir();
        let text = format!(r#"{{"wallet":"0xaa","days":[]{}}}"#, " ".repeat(70 * 1024));
        std::fs::write(dir.join(FILE), text).unwrap();
        assert!(matches!(load(&dir).await, Err(LoadError::Malformed(_))));
        assert_eq!(read(&dir, Some("0xaa")).await, CapitalHistory::default());
        let mut sampler = Sampler::new(dir.clone());
        sampler.sample("0xaa", at("2026-12-10T01:00:00Z"), Some(dec!(1))).await;
        assert_eq!(saved(&dir).await.days().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stored value too big to fold into (it would overflow) never panics:
    /// its day starts again from the sample, which is saved.
    #[tokio::test]
    async fn a_stored_value_it_cant_fold_into_is_replaced_and_saved() {
        let dir = temp_dir();
        let huge =
            r#"{"wallet":"0xaa","days":[{"day":"2026-12-10","sum":"79228162514264337593543950335","samples":2}]}"#;
        std::fs::write(dir.join(FILE), huge).unwrap();
        let mut h = CapitalHistory::parse(huge).unwrap();
        assert_eq!(h.record(at("2026-12-10T05:00:00Z"), dec!(100)), Recorded::Replaced);
        let mut sampler = Sampler::new(dir.clone());
        sampler.sample("0xaa", at("2026-12-10T05:00:00Z"), Some(dec!(100))).await;
        assert_eq!(saved(&dir).await.days(), [DayCapital { day: day("2026-12-10"), sum: dec!(100), samples: 1 }]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file that is there but can't be read (here: a directory) is never
    /// overwritten: nothing is sampled until it can be read, then its
    /// history is folded into.
    #[tokio::test]
    async fn valid_history_survives_a_failed_first_read() {
        let dir = temp_dir();
        std::fs::create_dir(dir.join(FILE)).unwrap();
        assert!(matches!(load(&dir).await, Err(LoadError::Io(_))));
        let mut sampler = Sampler::new(dir.clone());
        sampler.sample(A, at("2026-12-10T01:00:00Z"), Some(dec!(42))).await;
        assert!(sampler.history.is_none(), "nothing sampled while the file can't be read");
        std::fs::remove_dir(dir.join(FILE)).unwrap();
        let kept = format!(r#"{{"wallet":"{A}","days":[{{"day":"2026-12-09","sum":"12000","samples":24}}]}}"#);
        std::fs::write(dir.join(FILE), kept).unwrap();
        sampler.sample(A, at("2026-12-10T01:00:00Z"), Some(dec!(42))).await;
        let saved = saved(&dir).await;
        assert_eq!(saved.on(day("2026-12-09")), Some(dec!(500)), "the history it couldn't read is kept");
        assert_eq!(saved.on(day("2026-12-10")), Some(dec!(42)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A balance read with nothing to show (none yet, or failed), or a
    /// negative one, is no sample: no average moves, nothing is written.
    #[tokio::test]
    async fn no_balance_is_no_sample() {
        let dir = temp_dir();
        let mut sampler = Sampler::new(dir.clone());
        sampler.sample(A, at("2026-12-10T01:00:00Z"), None).await;
        sampler.sample(A, at("2026-12-10T01:00:00Z"), Some(dec!(-1))).await;
        assert!(!dir.join(FILE).exists());
        sampler.sample(A, at("2026-12-10T01:00:00Z"), Some(dec!(10))).await;
        sampler.sample(A, at("2026-12-10T02:00:00Z"), None).await;
        assert_eq!(saved(&dir).await.days(), [DayCapital { day: day("2026-12-10"), sum: dec!(10), samples: 1 }]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The history belongs to one wallet: after a switch, in the same run or
    /// after a restart, the new wallet starts its own (the switch day
    /// included), and readers never see another wallet's capital.
    #[tokio::test]
    async fn a_new_wallet_starts_its_own_history() {
        let dir = temp_dir();
        let mut sampler = Sampler::new(dir.clone());
        sampler.sample(A, at("2026-12-10T01:00:00Z"), Some(dec!(1000))).await;
        assert_eq!(read(&dir, Some(A)).await.on(day("2026-12-10")), Some(dec!(1000)));
        assert_eq!(read(&dir, Some(B)).await, CapitalHistory::default(), "not B's");
        assert_eq!(read(&dir, None).await, CapitalHistory::default(), "no wallet, no history");
        // A switch in the same run: B's day isn't mixed with A's.
        sampler.sample(B, at("2026-12-10T02:00:00Z"), Some(dec!(50))).await;
        let b = read(&dir, Some(B)).await;
        assert_eq!(b.days(), [DayCapital { day: day("2026-12-10"), sum: dec!(50), samples: 1 }]);
        assert_eq!(read(&dir, Some(A)).await, CapitalHistory::default(), "A's history is gone");
        // A switch across a restart: the file is B's, the sampler starts for A.
        let mut restarted = Sampler::new(dir.clone());
        restarted.sample(A, at("2026-12-10T03:00:00Z"), Some(dec!(7))).await;
        assert_eq!(read(&dir, Some(A)).await.on(day("2026-12-10")), Some(dec!(7)));
        assert_eq!(read(&dir, Some(B)).await, CapitalHistory::default());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

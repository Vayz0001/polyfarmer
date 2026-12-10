//! The capital the wallet held, day by day: its pUSD balance sampled every
//! hour (the status strip's Balance read) and kept as a running average per
//! UTC day in `<data dir>/capital.json`, for the last [`KEEP_DAYS`] days. The
//! share card's APR divides by it, so a deposit or a withdrawal moves the APR
//! only for the days it was held.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::shell::balance_read;
use super::state::WebState;

/// The file in the data directory.
pub const FILE: &str = "capital.json";

/// Days kept, counted back from the newest day sampled.
pub const KEEP_DAYS: i64 = 40;

/// How often the balance is sampled.
const SAMPLE_EVERY: Duration = Duration::from_secs(3600);

/// The first sample, shortly after start: the wallet address is known by then.
const FIRST_SAMPLE_AFTER: Duration = Duration::from_secs(60);

/// pUSD has 6 decimals: an average kept finer than that only grows the file.
const AVG_DP: u32 = 6;

/// One UTC day's average balance over `samples` samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DayCapital {
    pub day: NaiveDate,
    pub avg: Decimal,
    pub samples: u32,
}

/// The days sampled, oldest first, one entry a day.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CapitalHistory {
    days: Vec<DayCapital>,
}

/// The file as written. The average is a string, parsed here, so nothing
/// passes through a float (a JSON number is refused).
#[derive(Serialize, Deserialize)]
struct FileRepr {
    days: Vec<DayRepr>,
}

#[derive(Serialize, Deserialize)]
struct DayRepr {
    day: NaiveDate,
    avg: String,
    samples: u32,
}

/// Why a capital file couldn't be read.
#[derive(Debug)]
pub enum LoadError {
    Io(std::io::Error),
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

impl CapitalHistory {
    /// Parse the file's text. Every day must be unique, with a positive sample
    /// count and a balance that isn't negative; days come out sorted.
    pub fn parse(text: &str) -> Result<Self, LoadError> {
        let repr: FileRepr = serde_json::from_str(text).map_err(|e| LoadError::Malformed(e.to_string()))?;
        let mut days: Vec<DayCapital> = Vec::with_capacity(repr.days.len());
        for d in repr.days {
            let avg = Decimal::from_str(&d.avg).map_err(|e| LoadError::Malformed(format!("{}: {e}", d.day)))?;
            if d.samples == 0 || avg < Decimal::ZERO {
                return Err(LoadError::Malformed(format!("bad entry for {}", d.day)));
            }
            days.push(DayCapital { day: d.day, avg, samples: d.samples });
        }
        days.sort_by_key(|d| d.day);
        if days.windows(2).any(|w| w[0].day == w[1].day) {
            return Err(LoadError::Malformed("a day appears twice".into()));
        }
        let mut history = CapitalHistory { days };
        history.trim();
        Ok(history)
    }

    pub fn to_json(&self) -> serde_json::Result<String> {
        let repr = FileRepr {
            days: self
                .days
                .iter()
                .map(|d| DayRepr { day: d.day, avg: d.avg.to_string(), samples: d.samples })
                .collect(),
        };
        serde_json::to_string(&repr)
    }

    /// Fold a balance sampled at `at` into its UTC day's running average.
    pub fn record(&mut self, at: DateTime<Utc>, balance: Decimal) {
        let day = at.date_naive();
        match self.days.binary_search_by_key(&day, |d| d.day) {
            Ok(i) => {
                let d = &mut self.days[i];
                let n = Decimal::from(d.samples);
                let avg = (d.avg * n + balance) / (n + Decimal::ONE);
                d.avg = avg.round_dp(AVG_DP);
                d.samples = d.samples.saturating_add(1);
            }
            Err(i) => self.days.insert(i, DayCapital { day, avg: balance.round_dp(AVG_DP), samples: 1 }),
        }
        self.trim();
    }

    /// The average balance held on `day`, if it was sampled.
    pub fn on(&self, day: NaiveDate) -> Option<Decimal> {
        self.days.binary_search_by_key(&day, |d| d.day).ok().map(|i| self.days[i].avg)
    }

    pub fn days(&self) -> &[DayCapital] {
        &self.days
    }

    /// Keep the last [`KEEP_DAYS`] days, counted back from the newest.
    fn trim(&mut self) {
        let Some(newest) = self.days.last().map(|d| d.day) else { return };
        let oldest_kept = newest - chrono::Duration::days(KEEP_DAYS - 1);
        self.days.retain(|d| d.day >= oldest_kept);
    }
}

/// The history in `dir`'s capital file: empty when there is none yet.
pub async fn load(dir: &Path) -> Result<CapitalHistory, LoadError> {
    match tokio::fs::read_to_string(dir.join(FILE)).await {
        Ok(text) => CapitalHistory::parse(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(CapitalHistory::default()),
        Err(e) => Err(LoadError::Io(e)),
    }
}

/// [`load`] for a reader: a file it can't use counts as no history (the
/// sampler warns about it once and rewrites it).
pub async fn read(dir: &Path) -> CapitalHistory {
    load(dir).await.unwrap_or_else(|e| {
        tracing::debug!("capital history ignored: {e}");
        CapitalHistory::default()
    })
}

/// Write `history` to `dir`'s capital file atomically, owner-only.
async fn save(dir: PathBuf, history: &CapitalHistory) -> eyre::Result<()> {
    let json = history.to_json()?;
    tokio::task::spawn_blocking(move || crate::fsutil::write_private_atomic(&dir.join(FILE), json.as_bytes())).await?
}

/// Start sampling the balance: once shortly after start, then every hour.
pub fn spawn_sampler(state: WebState) {
    tokio::spawn(async move {
        let dir = state.store.dir().to_path_buf();
        let mut history = starting_history(&dir).await;
        let start = tokio::time::Instant::now() + FIRST_SAMPLE_AFTER;
        let mut ticker = tokio::time::interval_at(start, SAMPLE_EVERY);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            let balance = super::share_card::settled(|| balance_read(&state)).await;
            sample(&dir, &mut history, Utc::now(), balance).await;
        }
    });
}

/// The history the sampler starts from: a file it can't use is ignored, with
/// one warning, and replaced at the next sample.
async fn starting_history(dir: &Path) -> CapitalHistory {
    load(dir).await.unwrap_or_else(|e| {
        tracing::warn!("{FILE} ignored and rewritten at the next balance sample: {e}");
        CapitalHistory::default()
    })
}

/// Fold one balance read at `at` into `history` and save it; a read with no
/// value to show (none yet, or failed) is no sample.
async fn sample(dir: &Path, history: &mut CapitalHistory, at: DateTime<Utc>, balance: Option<Decimal>) {
    let Some(balance) = balance else { return };
    history.record(at, balance);
    if let Err(e) = save(dir.to_path_buf(), history).await {
        tracing::warn!("{FILE} not saved: {e}");
    }
}

#[cfg(test)]
mod tests {
    use rust_decimal_macros::dec;

    use super::*;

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

    #[test]
    fn samples_of_a_day_make_its_running_average() {
        let mut h = CapitalHistory::default();
        h.record(at("2026-12-10T01:00:00Z"), dec!(100));
        h.record(at("2026-12-10T02:00:00Z"), dec!(200));
        assert_eq!(h.days(), [DayCapital { day: day("2026-12-10"), avg: dec!(150), samples: 2 }]);
        h.record(at("2026-12-10T03:00:00Z"), dec!(0));
        assert_eq!(h.on(day("2026-12-10")), Some(dec!(100)));
        assert_eq!(h.days()[0].samples, 3);
        assert_eq!(h.on(day("2026-12-09")), None, "a day never sampled has no average");
    }

    /// Decimal all the way: a third is kept to pUSD's 6 decimals, not as a
    /// float's nearest binary fraction.
    #[test]
    fn the_average_is_decimal_to_six_places() {
        let mut h = CapitalHistory::default();
        for balance in [dec!(1), dec!(0), dec!(0)] {
            h.record(at("2026-12-10T05:00:00Z"), balance);
        }
        assert_eq!(h.on(day("2026-12-10")), Some(dec!(0.333333)));
        assert!(h.to_json().unwrap().contains(r#""avg":"0.333333""#));
    }

    /// Days are UTC days, whatever the offset the moment was written in.
    #[test]
    fn a_new_utc_day_starts_a_new_average() {
        let mut h = CapitalHistory::default();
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
    fn only_the_last_40_days_are_kept() {
        let mut h = CapitalHistory::default();
        let first = day("2026-10-01");
        for i in 0..45 {
            let d = first + chrono::Duration::days(i);
            h.record(d.and_hms_opt(12, 0, 0).unwrap().and_utc(), Decimal::from(i));
        }
        assert_eq!(h.days().len(), 40);
        assert_eq!(h.days()[0].day, first + chrono::Duration::days(5), "the 40th day back from the newest");
        assert_eq!(h.days()[39].day, first + chrono::Duration::days(44));
        // A long gap drops everything older than 40 days before the newest.
        h.record(at("2027-03-01T00:00:00Z"), dec!(1));
        assert_eq!(h.days().len(), 1);
        // A file with more days than that is trimmed as it is read.
        let many: Vec<String> = (0..45)
            .map(|i| format!(r#"{{"day":"{}","avg":"1","samples":1}}"#, first + chrono::Duration::days(i)))
            .collect();
        let h = CapitalHistory::parse(&format!(r#"{{"days":[{}]}}"#, many.join(","))).unwrap();
        assert_eq!(h.days().len(), 40);
    }

    #[test]
    fn the_file_keeps_decimals_as_strings_and_reads_back() {
        let mut h = CapitalHistory::default();
        h.record(at("2026-12-10T01:00:00Z"), dec!(123.45));
        h.record(at("2026-12-09T01:00:00Z"), dec!(99));
        let json = h.to_json().unwrap();
        assert_eq!(
            json,
            r#"{"days":[{"day":"2026-12-09","avg":"99","samples":1},{"day":"2026-12-10","avg":"123.45","samples":1}]}"#
        );
        assert_eq!(CapitalHistory::parse(&json).unwrap(), h);
    }

    #[test]
    fn a_malformed_file_is_refused() {
        let cases = [
            "",
            "not json",
            "[]",
            r#"{"days":[{"day":"2026-12-10","avg":123.45,"samples":1}]}"#,
            r#"{"days":[{"day":"2026-12-10","avg":"lots","samples":1}]}"#,
            r#"{"days":[{"day":"2026-12-10","avg":"-1","samples":1}]}"#,
            r#"{"days":[{"day":"2026-12-10","avg":"1","samples":0}]}"#,
            r#"{"days":[{"day":"2026-13-10","avg":"1","samples":1}]}"#,
            r#"{"days":[{"day":"2026-12-10","avg":"1","samples":1},{"day":"2026-12-10","avg":"2","samples":1}]}"#,
        ];
        for text in cases {
            assert!(matches!(CapitalHistory::parse(text), Err(LoadError::Malformed(_))), "{text}");
        }
        assert_eq!(CapitalHistory::parse(r#"{"days":[]}"#).unwrap(), CapitalHistory::default());
    }

    #[tokio::test]
    async fn a_missing_file_is_an_empty_history() {
        let dir = temp_dir();
        assert_eq!(load(&dir).await.unwrap(), CapitalHistory::default());
        assert_eq!(read(&dir).await, CapitalHistory::default());
        assert_eq!(starting_history(&dir).await, CapitalHistory::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file it can't use is ignored by readers and the sampler, which
    /// rewrites it whole at its next sample.
    #[tokio::test]
    async fn a_malformed_file_is_ignored_then_rewritten_at_the_next_sample() {
        let dir = temp_dir();
        std::fs::write(dir.join(FILE), "{ broken").unwrap();
        assert_eq!(read(&dir).await, CapitalHistory::default());
        let mut history = starting_history(&dir).await;
        assert_eq!(history, CapitalHistory::default());
        sample(&dir, &mut history, at("2026-12-10T01:00:00Z"), Some(dec!(42))).await;
        let saved = load(&dir).await.unwrap();
        assert_eq!(saved.on(day("2026-12-10")), Some(dec!(42)));
        assert_eq!(saved, history);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A balance read with nothing to show (none yet, or failed) is no
    /// sample: no average moves, nothing is written.
    #[tokio::test]
    async fn no_balance_is_no_sample() {
        let dir = temp_dir();
        let mut history = CapitalHistory::default();
        sample(&dir, &mut history, at("2026-12-10T01:00:00Z"), None).await;
        assert_eq!(history, CapitalHistory::default());
        assert!(!dir.join(FILE).exists());
        sample(&dir, &mut history, at("2026-12-10T01:00:00Z"), Some(dec!(10))).await;
        sample(&dir, &mut history, at("2026-12-10T02:00:00Z"), None).await;
        let saved = load(&dir).await.unwrap();
        assert_eq!(saved.days(), [DayCapital { day: day("2026-12-10"), avg: dec!(10), samples: 1 }]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! "Today so far" through the day: the rewards a wallet accrued on a UTC
//! day, sampled by `today_sampler` and kept as one append-only file per
//! wallet and day in `<data dir>/today_samples.v1/<wallet>/YYYY-MM-DD.jsonl`
//! (the wallet as lowercase 0x hex), for the last [`KEEP_DAYS`] days. Per
//! wallet, so a wallet switched during the day never mixes two wallets'
//! totals in one series.
//!
//! One file a day: pruning deletes whole files and never rewrites one, a
//! day's read touches only its own file, and a torn line (a crash mid-write)
//! can only cost the day it is in. Each line is one JSON record
//! `{"at":"2026-12-17T10:01:00Z","total":"1.234"}`: the moment, to the second,
//! and the day's total as an exact decimal string. Every sample is written,
//! including repeats of the same total: a record a minute is about 60 KiB a
//! day, and then a stretch without records always means no reading was made
//! (see [`gaps`]).
//!
//! Beside each day's samples, `today_rows` keeps the day's reward rows as
//! last seen (`YYYY-MM-DD.rows.json`), pruned with them.

use std::path::{Path, PathBuf};
use std::str::FromStr;

use alloy::primitives::Address;
use chrono::{DateTime, NaiveDate, SecondsFormat, TimeDelta, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use super::today_rows;

/// The folder in the data directory. Versioned: a new record format gets a new folder.
pub const DIR: &str = "today_samples.v1";

/// A day's file is kept until it is more than this many days older than today.
pub const KEEP_DAYS: i64 = 35;

/// Samples farther apart than this have a gap between them: one missed sample
/// (a failed read, 2 minutes between records) is not a gap, two are.
pub const GAP_AFTER: TimeDelta = TimeDelta::minutes(3);

/// A larger file is refused unread: a day at one sample a minute is about 60 KiB.
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// The day's total accrued so far, as read at `at`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub at: DateTime<Utc>,
    pub total: Decimal,
}

/// One day's samples as read back, oldest first, each later than the one before.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DaySamples {
    pub samples: Vec<Sample>,
    /// Lines that aren't a record: torn by a crash mid-write, or corrupt.
    pub bad_lines: usize,
    /// Records left out: of another day, or not later than the one before.
    pub dropped: usize,
}

/// What [`prune`] did.
#[derive(Debug, Default)]
pub struct Pruned {
    pub deleted: usize,
    /// Files or wallet folders that couldn't be deleted or listed: the rest
    /// were still pruned.
    pub failed: Vec<(PathBuf, std::io::Error)>,
}

/// A stretch with no sample for longer than [`GAP_AFTER`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gap {
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
}

/// A record as written. The total is a string, parsed here, so nothing passes
/// through a float (a JSON number is refused).
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Line {
    at: String,
    total: String,
}

/// The samples folder in the data directory `data_dir`.
pub fn dir_in(data_dir: &Path) -> PathBuf {
    data_dir.join(DIR)
}

/// `wallet`'s folder in the samples folder `root`.
pub(super) fn wallet_dir(root: &Path, wallet: Address) -> PathBuf {
    root.join(format!("{wallet:#x}"))
}

/// Whether `name` is a wallet folder's name, exactly as [`wallet_dir`] writes it.
fn is_wallet_dir(name: &str) -> bool {
    name.parse::<Address>().is_ok_and(|wallet| format!("{wallet:#x}") == name)
}

fn file_for(dir: &Path, day: NaiveDate) -> PathBuf {
    dir.join(format!("{day}.jsonl"))
}

/// The day a file in the folder holds, from its name; `None` for any other file.
fn day_of(name: &str) -> Option<NaiveDate> {
    let day = NaiveDate::parse_from_str(name.strip_suffix(".jsonl")?, "%Y-%m-%d").ok()?;
    (file_for(Path::new(""), day).to_str() == Some(name)).then_some(day)
}

/// Append `wallet`'s `sample` to its UTC day's file in the samples folder
/// `root`, creating the folders and the file owner-only.
/// Append-only, so a crash mid-write can tear only this record; a file left
/// ending in a torn line gets a newline first, so the torn bytes can't
/// swallow this one.
pub async fn append(root: &Path, wallet: Address, sample: &Sample) -> std::io::Result<()> {
    let dir = wallet_dir(root, wallet);
    let mut folder = tokio::fs::DirBuilder::new();
    folder.recursive(true);
    #[cfg(unix)]
    folder.mode(0o700);
    folder.create(&dir).await?;
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true).append(true).create(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(file_for(&dir, sample.at.date_naive())).await?;
    let line = Line { at: sample.at.to_rfc3339_opts(SecondsFormat::Secs, true), total: sample.total.to_string() };
    let mut bytes = if ends_open(&mut file).await? { vec![b'\n'] } else { Vec::new() };
    serde_json::to_writer(&mut bytes, &line)?;
    bytes.push(b'\n');
    file.write_all(&bytes).await?;
    file.flush().await
}

/// Whether `file` has bytes after its last newline.
async fn ends_open(file: &mut tokio::fs::File) -> std::io::Result<bool> {
    if file.metadata().await?.len() == 0 {
        return Ok(false);
    }
    file.seek(std::io::SeekFrom::End(-1)).await?;
    let mut last = [0u8; 1];
    file.read_exact(&mut last).await?;
    Ok(last[0] != b'\n')
}

/// `wallet`'s samples of `day` in the samples folder `root`: none when there
/// is no file. A file that can't be read, or one larger than any day's, is
/// an error.
pub async fn samples_on(root: &Path, wallet: Address, day: NaiveDate) -> eyre::Result<DaySamples> {
    let path = file_for(&wallet_dir(root, wallet), day);
    let file = match tokio::fs::File::open(&path).await {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(DaySamples::default()),
        Err(e) => return Err(eyre::eyre!("{}: {e}", path.display())),
    };
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes).await.map_err(|e| eyre::eyre!("{}: {e}", path.display()))?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        eyre::bail!("{}: larger than {MAX_FILE_BYTES} bytes", path.display());
    }
    Ok(parse_day(&bytes, day))
}

/// `day`'s samples in a file's bytes: each line a record of that day, each
/// later than the one before; anything else is counted and left out.
fn parse_day(bytes: &[u8], day: NaiveDate) -> DaySamples {
    let mut read = DaySamples::default();
    for line in bytes.split(|b| *b == b'\n').filter(|line| !line.is_empty()) {
        let Some(sample) = parse_line(line) else {
            read.bad_lines += 1;
            continue;
        };
        let in_order = read.samples.last().is_none_or(|last| sample.at > last.at);
        if sample.at.date_naive() == day && in_order {
            read.samples.push(sample);
        } else {
            read.dropped += 1;
        }
    }
    read
}

fn parse_line(line: &[u8]) -> Option<Sample> {
    let line: Line = serde_json::from_slice(line).ok()?;
    let at = DateTime::parse_from_rfc3339(&line.at).ok()?.with_timezone(&Utc);
    let total = Decimal::from_str(&line.total).ok()?;
    (total >= Decimal::ZERO).then_some(Sample { at, total })
}

/// Delete the day files (samples, and the rows of `today_rows`) more than
/// [`KEEP_DAYS`] days older than `today` in every wallet folder of the
/// samples folder `root`; other files are left alone. One that can't be deleted is reported and the rest still go.
/// Only a samples folder that can't be listed is an error.
pub async fn prune(root: &Path, today: NaiveDate) -> std::io::Result<Pruned> {
    let mut pruned = Pruned::default();
    let mut wallets = match tokio::fs::read_dir(root).await {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(pruned),
        Err(e) => return Err(e),
    };
    while let Some(wallet) = wallets.next_entry().await? {
        if !wallet.file_name().to_str().is_some_and(is_wallet_dir) {
            continue;
        }
        // Never followed out of the samples folder: a link is no wallet folder.
        match tokio::fs::symlink_metadata(wallet.path()).await {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => continue,
            Err(e) => {
                pruned.failed.push((wallet.path(), e));
                continue;
            }
        }
        if let Err(e) = prune_wallet(&wallet.path(), today, &mut pruned).await {
            pruned.failed.push((wallet.path(), e));
        }
    }
    Ok(pruned)
}

/// [`prune`] in one wallet folder `dir`: only a folder that can't be listed
/// is an error.
async fn prune_wallet(dir: &Path, today: NaiveDate, pruned: &mut Pruned) -> std::io::Result<()> {
    let mut entries = tokio::fs::read_dir(dir).await?;
    while let Some(entry) = entries.next_entry().await? {
        let day = entry.file_name().to_str().and_then(|name| day_of(name).or_else(|| today_rows::day_of(name)));
        let old = day.is_some_and(|day| (today - day).num_days() > KEEP_DAYS);
        if old {
            match tokio::fs::remove_file(entry.path()).await {
                Ok(()) => pruned.deleted += 1,
                Err(e) => pruned.failed.push((entry.path(), e)),
            }
        }
    }
    Ok(())
}

/// The gaps in `samples` (oldest first) between `from` and `until`: before
/// the first sample, between two, and after the last.
pub fn gaps(samples: &[Sample], from: DateTime<Utc>, until: DateTime<Utc>) -> Vec<Gap> {
    let inside = samples.iter().map(|s| s.at).filter(|at| *at > from && *at < until);
    let points: Vec<DateTime<Utc>> = std::iter::once(from).chain(inside).chain(std::iter::once(until)).collect();
    points.windows(2).filter(|w| w[1] - w[0] > GAP_AFTER).map(|w| Gap { from: w[0], to: w[1] }).collect()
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

    fn sample(rfc3339: &str, total: Decimal) -> Sample {
        Sample { at: at(rfc3339), total }
    }

    fn temp_dir() -> PathBuf {
        std::env::temp_dir().join(format!("polyfarmer-today-{}", uuid::Uuid::new_v4())).join(DIR)
    }

    /// The wallet most tests sample for, and another one.
    const W: Address = Address::repeat_byte(0xAB);
    const W2: Address = Address::repeat_byte(0x02);

    /// Write `bytes` as `wallet`'s file of day `d` in the samples folder `root`.
    fn write_raw_for(root: &Path, wallet: Address, d: NaiveDate, bytes: &[u8]) {
        let dir = wallet_dir(root, wallet);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(file_for(&dir, d), bytes).unwrap();
    }

    fn write_raw(root: &Path, d: NaiveDate, bytes: &[u8]) {
        write_raw_for(root, W, d, bytes);
    }

    #[tokio::test]
    async fn samples_round_trip_exactly() {
        let dir = temp_dir();
        let written = [
            sample("2026-12-17T00:00:40Z", dec!(0)),
            sample("2026-12-17T00:01:40Z", dec!(0.000001)),
            sample("2026-12-17T10:01:40Z", dec!(12.3456789012345678)),
        ];
        for s in &written {
            append(&dir, W, s).await.unwrap();
        }
        let read = samples_on(&dir, W, day("2026-12-17")).await.unwrap();
        assert_eq!(read, DaySamples { samples: written.to_vec(), bad_lines: 0, dropped: 0 });
        assert!(samples_on(&dir, W, day("2026-12-16")).await.unwrap().samples.is_empty(), "another day's file");
        let file = file_for(&dir.join("0xabababababababababababababababababababab"), day("2026-12-17"));
        let text = std::fs::read_to_string(&file).unwrap();
        assert_eq!(text.lines().next(), Some(r#"{"at":"2026-12-17T00:00:40Z","total":"0"}"#));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&dir), 0o700);
            assert_eq!(mode(&wallet_dir(&dir, W)), 0o700);
            assert_eq!(mode(&file), 0o600);
        }
    }

    /// Whole seconds are kept: the chart has no use for less.
    #[tokio::test]
    async fn a_sample_is_kept_to_the_second() {
        let dir = temp_dir();
        append(&dir, W, &Sample { at: at("2026-12-17T08:00:00.987Z"), total: dec!(1) }).await.unwrap();
        let read = samples_on(&dir, W, day("2026-12-17")).await.unwrap();
        assert_eq!(read.samples, [sample("2026-12-17T08:00:00Z", dec!(1))]);
    }

    /// A crash mid-write leaves the last line torn: it is skipped, the records
    /// before it are intact, and the next append starts on a new line, so the
    /// torn bytes can't swallow it.
    #[tokio::test]
    async fn a_torn_last_line_is_skipped_and_the_next_append_survives() {
        let dir = temp_dir();
        let d = day("2026-12-17");
        write_raw(
            &dir,
            d,
            b"{\"at\":\"2026-12-17T01:00:00Z\",\"total\":\"1\"}\n{\"at\":\"2026-12-17T01:01:00Z\",\"tot",
        );
        let read = samples_on(&dir, W, d).await.unwrap();
        assert_eq!(read.samples, [sample("2026-12-17T01:00:00Z", dec!(1))]);
        assert_eq!(read.bad_lines, 1);
        append(&dir, W, &sample("2026-12-17T01:02:00Z", dec!(2))).await.unwrap();
        let read = samples_on(&dir, W, d).await.unwrap();
        assert_eq!(read.samples, [sample("2026-12-17T01:00:00Z", dec!(1)), sample("2026-12-17T01:02:00Z", dec!(2))]);
        assert_eq!(read.bad_lines, 1, "only the torn line is lost");
    }

    /// Any line that isn't a valid record is skipped and counted; the rest are kept.
    #[test]
    fn corrupt_lines_are_skipped_and_counted() {
        let d = day("2026-12-17");
        let mut bytes = Vec::new();
        for line in [
            r#"{"at":"2026-12-17T01:00:00Z","total":"1"}"#,
            "not json",
            r#"{"at":"2026-12-17T01:01:00Z","total":1.5}"#,
            r#"{"at":"2026-12-17T01:02:00Z","total":"-1"}"#,
            r#"{"at":"2026-12-17T01:03:00Z","total":"abc"}"#,
            r#"{"at":"yesterday","total":"1"}"#,
            r#"{"at":"2026-12-17T01:04:00Z","total":"1","extra":true}"#,
            r#"{"at":"2026-12-17T01:05:00Z"}"#,
            "",
            r#"{"at":"2026-12-17T01:06:00Z","total":"3"}"#,
        ] {
            bytes.extend_from_slice(line.as_bytes());
            bytes.push(b'\n');
        }
        bytes.extend_from_slice(&[0xff, 0xfe, b'\n']);
        let read = parse_day(&bytes, d);
        assert_eq!(read.samples, [sample("2026-12-17T01:00:00Z", dec!(1)), sample("2026-12-17T01:06:00Z", dec!(3))]);
        assert_eq!(read.bad_lines, 8, "the empty line is no record and no error");
        assert_eq!(read.dropped, 0);
    }

    /// Records of another day and records not later than the one before (the
    /// clock stepped back) are dropped and counted: what comes out is the
    /// day's own, strictly in time order.
    #[test]
    fn other_days_and_out_of_order_records_are_dropped() {
        let d = day("2026-12-17");
        let lines = [
            r#"{"at":"2026-12-16T23:59:59Z","total":"9"}"#,
            r#"{"at":"2026-12-17T00:00:00Z","total":"0"}"#,
            r#"{"at":"2026-12-17T00:05:00Z","total":"2"}"#,
            r#"{"at":"2026-12-17T00:03:00Z","total":"1"}"#,
            r#"{"at":"2026-12-17T00:05:00Z","total":"2"}"#,
            r#"{"at":"2026-12-17T02:00:00+03:00","total":"3"}"#,
            r#"{"at":"2026-12-17T00:06:00Z","total":"4"}"#,
            r#"{"at":"2026-12-18T00:00:00Z","total":"5"}"#,
        ];
        let read = parse_day(lines.join("\n").as_bytes(), d);
        assert_eq!(
            read.samples,
            [
                sample("2026-12-17T00:00:00Z", dec!(0)),
                sample("2026-12-17T00:05:00Z", dec!(2)),
                sample("2026-12-17T00:06:00Z", dec!(4)),
            ]
        );
        assert_eq!(read.dropped, 5);
        assert_eq!(read.bad_lines, 0);
    }

    #[tokio::test]
    async fn a_missing_file_is_no_samples_but_an_unreadable_one_is_an_error() {
        let dir = temp_dir();
        let d = day("2026-12-17");
        assert_eq!(samples_on(&dir, W, d).await.unwrap(), DaySamples::default(), "no folder yet");
        std::fs::create_dir_all(file_for(&wallet_dir(&dir, W), d)).unwrap();
        assert!(samples_on(&dir, W, d).await.is_err(), "a folder where the file should be");
        let d = day("2026-12-16");
        write_raw(&dir, d, &vec![b'\n'; MAX_FILE_BYTES as usize + 1]);
        assert!(samples_on(&dir, W, d).await.is_err(), "larger than any day's file");
    }

    /// A file exactly 35 days older than today stays, one 36 days older goes,
    /// in every wallet's folder; files that aren't day files, and folders that
    /// aren't a wallet's, are never touched.
    #[tokio::test]
    async fn pruning_keeps_35_days_and_deletes_older() {
        let dir = temp_dir();
        let today = day("2026-12-17");
        let days = ["2026-11-11", "2026-11-12", "2026-12-16", "2026-12-17", "2026-12-18", "2025-01-01"];
        for d in days {
            write_raw(&dir, day(d), b"");
        }
        write_raw_for(&dir, W2, day("2026-11-01"), b"");
        let w = wallet_dir(&dir, W);
        std::fs::write(w.join("notes.txt"), b"").unwrap();
        std::fs::write(w.join("2026-1-1.jsonl"), b"").unwrap();
        std::fs::create_dir_all(dir.join("not-a-wallet")).unwrap();
        std::fs::write(dir.join("not-a-wallet").join("2025-01-01.jsonl"), b"").unwrap();
        assert_eq!((today - day("2026-11-12")).num_days(), 35);
        let pruned = prune(&dir, today).await.unwrap();
        assert_eq!((pruned.deleted, pruned.failed.len()), (3, 0));
        let mut left: Vec<String> =
            std::fs::read_dir(&w).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        assert_eq!(
            left,
            [
                "2026-1-1.jsonl",
                "2026-11-12.jsonl",
                "2026-12-16.jsonl",
                "2026-12-17.jsonl",
                "2026-12-18.jsonl",
                "notes.txt"
            ]
        );
        assert_eq!(std::fs::read_dir(wallet_dir(&dir, W2)).unwrap().count(), 0, "the other wallet's old day went");
        assert!(dir.join("not-a-wallet").join("2025-01-01.jsonl").exists());
        assert_eq!(prune(&temp_dir(), today).await.unwrap().deleted, 0, "no folder yet");
    }

    /// One old file that can't be deleted is reported, and every other old
    /// file still goes, in its own folder and in the other wallets'.
    #[tokio::test]
    async fn one_undeletable_file_does_not_stop_pruning() {
        let dir = temp_dir();
        let today = day("2026-12-17");
        let stuck = file_for(&wallet_dir(&dir, W), day("2026-10-01"));
        std::fs::create_dir_all(stuck.join("inside")).unwrap();
        for d in ["2026-10-02", "2026-10-03"] {
            write_raw(&dir, day(d), b"");
            write_raw_for(&dir, W2, day(d), b"");
        }
        let pruned = prune(&dir, today).await.unwrap();
        assert_eq!(pruned.deleted, 4);
        assert_eq!(pruned.failed.iter().map(|(path, _)| path.clone()).collect::<Vec<_>>(), [stuck]);
        assert_eq!(std::fs::read_dir(wallet_dir(&dir, W)).unwrap().count(), 1, "only the stuck one is left");
        assert_eq!(std::fs::read_dir(wallet_dir(&dir, W2)).unwrap().count(), 0);
    }

    /// An address-named link is not a wallet folder: pruning never follows
    /// it out of the samples folder.
    #[cfg(unix)]
    #[tokio::test]
    async fn pruning_never_follows_a_link() {
        let dir = temp_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let elsewhere = temp_dir();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let outside = elsewhere.join("2020-01-01.jsonl");
        std::fs::write(&outside, b"").unwrap();
        std::os::unix::fs::symlink(&elsewhere, wallet_dir(&dir, W)).unwrap();
        let pruned = prune(&dir, day("2026-12-17")).await.unwrap();
        assert_eq!((pruned.deleted, pruned.failed.len()), (0, 0));
        assert!(outside.exists());
    }

    /// Two wallets sampled on one day keep two series.
    #[tokio::test]
    async fn each_wallet_has_its_own_series() {
        let dir = temp_dir();
        append(&dir, W, &sample("2026-12-17T01:00:00Z", dec!(1))).await.unwrap();
        append(&dir, W2, &sample("2026-12-17T02:00:00Z", dec!(5))).await.unwrap();
        append(&dir, W, &sample("2026-12-17T03:00:00Z", dec!(2))).await.unwrap();
        let d = day("2026-12-17");
        let w = samples_on(&dir, W, d).await.unwrap().samples;
        assert_eq!(w, [sample("2026-12-17T01:00:00Z", dec!(1)), sample("2026-12-17T03:00:00Z", dec!(2))]);
        assert_eq!(samples_on(&dir, W2, d).await.unwrap().samples, [sample("2026-12-17T02:00:00Z", dec!(5))]);
        assert!(samples_on(&dir, Address::repeat_byte(0x03), d).await.unwrap().samples.is_empty());
    }

    #[test]
    fn gaps_are_stretches_longer_than_three_minutes_without_a_sample() {
        let from = at("2026-12-17T00:00:00Z");
        let until = at("2026-12-17T01:00:00Z");
        assert_eq!(gaps(&[], from, until), [Gap { from, to: until }], "nothing sampled");
        let samples = [
            sample("2026-12-17T00:03:00Z", dec!(0)),
            sample("2026-12-17T00:06:00Z", dec!(0)),
            sample("2026-12-17T00:09:01Z", dec!(1)),
            sample("2026-12-17T00:56:00Z", dec!(2)),
        ];
        assert_eq!(
            gaps(&samples, from, until),
            [
                Gap { from: at("2026-12-17T00:06:00Z"), to: at("2026-12-17T00:09:01Z") },
                Gap { from: at("2026-12-17T00:09:01Z"), to: at("2026-12-17T00:56:00Z") },
                Gap { from: at("2026-12-17T00:56:00Z"), to: until },
            ],
            "exactly three minutes is no gap"
        );
        let until = at("2026-12-17T00:59:00Z");
        assert_eq!(gaps(&samples, from, until).len(), 2, "the last sample is recent enough");
    }
}

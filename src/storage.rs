use crate::types::{Alert, MarketConfig};
use chrono::{DateTime, Utc};
use eyre::{eyre, Result};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

// ── markets.json ──────────────────────────────────────────────────────────────

/// Load market configs from disk.
/// Returns empty vec if the file doesn't exist yet.
/// Retries once after 100ms if the file fails to parse.
pub fn load_markets(path: &Path) -> Result<Vec<MarketConfig>> {
    match load_markets_inner(path) {
        Ok(v) => Ok(v),
        Err(e) => {
            tracing::warn!("load_markets: parse failed ({}), retrying after 100ms", e);
            std::thread::sleep(std::time::Duration::from_millis(100));
            load_markets_inner(path)
        }
    }
}

fn load_markets_inner(path: &Path) -> Result<Vec<MarketConfig>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(path)?;
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut configs: Vec<MarketConfig> = serde_json::from_str(&raw)?;
    separate_duplicate_ids(&mut configs);
    // An invalid leg is kept, paused, never dropped: dropping it would delete it
    // from the file at the next save and lose track of any order it has resting.
    // The engine never quotes a paused leg; Resume refuses until it is fixed.
    for c in &mut configs {
        if let Err(e) = c.validate() {
            tracing::warn!("Invalid market config, loaded paused: {}", e);
            c.paused = true;
        }
    }
    Ok(configs)
}

/// Gives every leg after the first with an id already used a new id
/// (`<id>-dup<n>`, unused by any leg) and pauses it. Legs sharing an id would
/// share one order status and place attempt, and Remove of one would remove
/// them all. The copy is kept, not dropped, like any other leg with a problem.
fn separate_duplicate_ids(configs: &mut [MarketConfig]) {
    let mut taken: HashSet<String> = configs.iter().map(|c| c.id.clone()).collect();
    // Per id seen so far, the next suffix to try: each candidate is tried once.
    let mut next_suffix: HashMap<String, u64> = HashMap::new();
    for c in configs.iter_mut() {
        let Some(n) = next_suffix.get_mut(&c.id) else {
            next_suffix.insert(c.id.clone(), 2);
            continue;
        };
        let new_id = loop {
            let candidate = format!("{}-dup{n}", c.id);
            *n = n.saturating_add(1);
            if !taken.contains(&candidate) {
                break candidate;
            }
        };
        tracing::warn!("Duplicate market id {} ({}), loaded paused as {new_id}", c.id, c.label);
        taken.insert(new_id.clone());
        c.id = new_id;
        c.paused = true;
    }
}

/// Write market configs back to disk atomically (temp + rename).
/// Called by the engine (auto-pause, tick change, pause after rejections) and the dashboard.
pub fn save_markets(path: &Path, configs: &[MarketConfig]) -> Result<()> {
    let data = serde_json::to_string_pretty(configs)? + "\n";
    crate::fsutil::write_private_atomic(path, data.as_bytes())
}

/// The one-time marker of the expiry upgrade, `expiry_told.v1` beside
/// markets.json: there once [`adopt_legacy_expiries`] has run.
pub fn expiry_marker(markets_file: &Path) -> PathBuf {
    markets_file.with_file_name("expiry_told.v1")
}

/// On the first start of a version that tells each expiry once
/// (`MarketConfig::expiry_told`), with no [`expiry_marker`] yet: mark every
/// leg already expired at `now` and untold as told, with no alert (older
/// versions told those, or chose not to), save markets.json, then write the
/// marker. With the marker there it does nothing, so from then on a leg
/// that expires while the bot is off is told once. Returns how many legs
/// were marked. On an error the marks stay in `configs` (this run is
/// silent about them) and the marker is not written: the next start marks
/// again.
pub fn adopt_legacy_expiries(markets_file: &Path, configs: &mut [MarketConfig], now: DateTime<Utc>) -> Result<usize> {
    let marker = expiry_marker(markets_file);
    if marker.try_exists().map_err(|e| eyre!("can't check {}: {e}", marker.display()))? {
        return Ok(0);
    }
    let mut marked = 0;
    for c in configs.iter_mut().filter(|c| c.expires_at <= now && c.expiry_told.is_none()) {
        c.expiry_told = Some(c.expires_at);
        marked += 1;
    }
    if marked > 0 {
        save_markets(markets_file, configs)?;
    }
    let note = "Expiries passed before this file was written were marked told without an alert.\n";
    crate::fsutil::write_private_atomic(&marker, note.as_bytes())?;
    Ok(marked)
}

/// Writes markets.json for the dashboard's changes: [`save_markets`] in the
/// app (`AppState::new`). A test swaps it to act at the exact moment of a write.
pub type MarketsWriter = Arc<dyn Fn(&Path, &[MarketConfig]) -> Result<()> + Send + Sync>;

// ── zone.json ─────────────────────────────────────────────────────────────────

/// Where the reward-zone switches are saved: `zone.json` beside markets.json.
pub fn zone_file(markets_file: &Path) -> PathBuf {
    markets_file.with_file_name("zone.json")
}

/// Load the markets with the reward-zone fallback on: zone.json, a JSON
/// list of condition ids, returned trimmed, lower-cased and each once. No
/// file: none, off everywhere. A file that can't be read, isn't such a list
/// or holds anything but condition ids is an error naming the file: the
/// start stops rather than run with other switches than the owner's or
/// save over them. What's wrong is named by its place, not echoed: the file
/// may have been edited by hand.
pub fn load_zone_markets(path: &Path) -> Result<BTreeSet<String>> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(e) => return Err(eyre!("can't read {}: {e}", path.display())),
    };
    let ids: Vec<String> = serde_json::from_str(&raw).map_err(|e| {
        eyre!("{} is not a list of condition ids (line {}, column {})", path.display(), e.line(), e.column())
    })?;
    ids.iter()
        .enumerate()
        .map(|(i, id)| {
            let id = id.trim().to_ascii_lowercase();
            if crate::engine::zone_data::is_condition_id(&id) {
                Ok(id)
            } else {
                Err(eyre!("{}: entry {} is not a condition id", path.display(), i + 1))
            }
        })
        .collect()
}

/// Save the markets with the reward-zone fallback on to zone.json, sorted,
/// atomically and owner-only, as markets.json.
pub fn save_zone_markets(path: &Path, markets: &BTreeSet<String>) -> Result<()> {
    let data = serde_json::to_string_pretty(markets)? + "\n";
    crate::fsutil::write_private_atomic(path, data.as_bytes())
}

// ── rewards_ended.json ────────────────────────────────────────────────────────

/// Where the markets told out of Polymarket's rewards program are saved:
/// `rewards_ended.json` beside markets.json, in zone.json's format (a sorted
/// JSON list of condition ids, read and written by [`load_zone_markets`] and
/// [`save_zone_markets`]). No file: none told.
pub fn rewards_ended_file(markets_file: &Path) -> PathBuf {
    markets_file.with_file_name("rewards_ended.json")
}

// ── watchlist.json ────────────────────────────────────────────────────────────

/// Where the dashboard's watchlist is saved: `watchlist.json` beside
/// markets.json (read and written by `web::watchlist`). No file: none watched.
pub fn watchlist_file(markets_file: &Path) -> PathBuf {
    markets_file.with_file_name("watchlist.json")
}

// ── alerts.json ───────────────────────────────────────────────────────────────

/// Max size of alerts.json before rotation (10 MB).
const ALERT_ROTATE_BYTES: u64 = 10 * 1024 * 1024;

/// Append one alert to alerts.json as a newline-delimited JSON entry.
///
/// Rotates to alerts.json.1 when the file exceeds ALERT_ROTATE_BYTES,
/// keeping only the current and one previous file.
///
/// O_APPEND is atomic at the OS level for small writes, so a reader never sees
/// a partial line.
pub fn append_alert(path: &Path, alert: &Alert) -> Result<()> {
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() >= ALERT_ROTATE_BYTES {
            // Ignore rename error — worst case we keep appending to the same file
            let _ = fs::rename(path, rotated_alerts(path));
        }
    }

    let line = serde_json::to_string(alert)? + "\n";
    use std::io::Write;
    // Created owner-only: alert text can carry market names and API error detail.
    let mut file = crate::fsutil::open_private_append(path)?;
    file.write_all(line.as_bytes())?;
    Ok(())
}

/// Where [`append_alert`] moves a full log: `alerts.json` -> `alerts.json.1`.
pub fn rotated_alerts(path: &Path) -> PathBuf {
    path.with_extension("json.1")
}

/// Read up to `limit` most-recent alerts from alerts.json (newline-delimited
/// JSON), returned **newest first**. Missing file → empty. Unparseable lines
/// are skipped so one bad line never breaks the feed.
///
/// Reads only the *end* of the file: the log can reach ~10 MB before rotation and
/// this runs per page view, so it starts with a small tail and widens it only if
/// the tail didn't hold `limit` parsable alerts.
pub fn read_recent_alerts(path: &Path, limit: usize) -> Vec<Alert> {
    read_recent_alerts_where(path, limit, |_| true)
}

/// [`read_recent_alerts`], counting only the alerts `keep` accepts: up to
/// `limit` of them, newest first, however far back they are. It stops as
/// soon as the tail it has read holds `limit`.
pub fn read_recent_alerts_where(path: &Path, limit: usize, keep: impl Fn(&Alert) -> bool) -> Vec<Alert> {
    use std::io::{Read, Seek, SeekFrom};

    const INITIAL_TAIL: u64 = 64 * 1024;
    if limit == 0 {
        return Vec::new();
    }
    let Ok(mut file) = fs::File::open(path) else { return Vec::new() };
    let Ok(len) = file.metadata().map(|m| m.len()) else { return Vec::new() };

    let mut want = INITIAL_TAIL;
    loop {
        let start = len.saturating_sub(want);
        let mut buf = Vec::with_capacity((len - start) as usize);
        if file.seek(SeekFrom::Start(start)).is_err() || (&mut file).take(len - start).read_to_end(&mut buf).is_err() {
            return Vec::new();
        }
        let text = String::from_utf8_lossy(&buf);
        // A tail that doesn't begin at the file start may begin mid-line: drop its first line.
        let text: &str = if start > 0 { text.split_once('\n').map(|(_, rest)| rest).unwrap_or("") } else { &text };
        let alerts: Vec<Alert> = text
            .lines()
            .rev()
            .filter_map(|l| serde_json::from_str::<Alert>(l.trim()).ok())
            .filter(&keep)
            .take(limit)
            .collect();
        // Enough alerts, or we have read the whole file: done (newest first).
        if alerts.len() >= limit || start == 0 {
            return alerts;
        }
        want = want.saturating_mul(4);
    }
}

/// [`read_recent_alerts_where`] over the log at `path`, continued into its
/// rotated copy ([`rotated_alerts`]) when the log holds fewer than `limit`
/// that `keep` accepts: newest first across both.
pub fn read_recent_alerts_with_rotated(path: &Path, limit: usize, keep: impl Fn(&Alert) -> bool) -> Vec<Alert> {
    let mut alerts = read_recent_alerts_where(path, limit, &keep);
    if alerts.len() < limit {
        alerts.extend(read_recent_alerts_where(&rotated_alerts(path), limit - alerts.len(), &keep));
    }
    alerts
}

// ── bell.json ─────────────────────────────────────────────────────────────────

/// bell.json: up to when the owner has seen the alerts in the bell, shared by
/// every device that opens the dashboard.
#[derive(serde::Serialize, serde::Deserialize)]
struct BellFile {
    seen: chrono::DateTime<chrono::Utc>,
}

/// The bell's seen marker from bell.json: `Ok(None)` when there is no file
/// yet, an error when it can't be read or parsed.
pub fn load_bell_seen(path: &Path) -> Result<Option<chrono::DateTime<chrono::Utc>>> {
    match fs::read_to_string(path) {
        Ok(raw) => Ok(Some(serde_json::from_str::<BellFile>(&raw)?.seen)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Save the bell's seen marker to bell.json, atomically and owner-only.
pub fn save_bell_seen(path: &Path, seen: chrono::DateTime<chrono::Utc>) -> Result<()> {
    let data = serde_json::to_string(&BellFile { seen })? + "\n";
    crate::fsutil::write_private_atomic(path, data.as_bytes())
}

#[cfg(test)]
mod bell_tests {
    use super::*;

    fn tmp() -> PathBuf {
        std::env::temp_dir().join(format!("pf-bell-{}.json", uuid::Uuid::new_v4()))
    }

    #[test]
    fn the_seen_marker_round_trips() {
        let path = tmp();
        assert_eq!(load_bell_seen(&path).unwrap(), None, "no file: never seen");
        let seen = chrono::Utc::now();
        save_bell_seen(&path, seen).unwrap();
        assert_eq!(load_bell_seen(&path).unwrap(), Some(seen));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn an_unreadable_marker_is_an_error_not_a_default() {
        for bad in ["", "not json", r#"{"seen":5}"#, r#"{"seen":"yesterday"}"#] {
            let path = tmp();
            fs::write(&path, bad).unwrap();
            assert!(load_bell_seen(&path).is_err(), "{bad:?}");
            let _ = fs::remove_file(&path);
        }
    }
}

#[cfg(test)]
mod tail_tests {
    use super::*;
    use crate::types::{AlertKind, AlertLevel};

    fn tmp() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("pf-alerts-{}.json", uuid::Uuid::new_v4()))
    }

    fn write_alerts(path: &Path, n: usize) {
        use std::io::Write;
        let mut f = fs::File::create(path).unwrap();
        for i in 0..n {
            writeln!(
                f,
                "{}",
                serde_json::to_string(&Alert::new(
                    AlertLevel::Info,
                    AlertKind::Other,
                    None,
                    format!("event {i} — some typical message text here")
                ))
                .unwrap()
            )
            .unwrap();
        }
    }

    #[test]
    fn returns_the_newest_alerts_first_from_a_large_file_without_reading_it_all() {
        let p = tmp();
        write_alerts(&p, 60_000); // ~6 MB, far larger than the initial 64 KiB tail
        let got = read_recent_alerts(&p, 300);
        assert_eq!(got.len(), 300);
        assert_eq!(got[0].message, "event 59999 — some typical message text here");
        assert_eq!(got[299].message, "event 59700 — some typical message text here");
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn small_files_and_limits_larger_than_the_file_return_everything() {
        let p = tmp();
        write_alerts(&p, 5);
        let got = read_recent_alerts(&p, 100);
        assert_eq!(got.len(), 5);
        assert_eq!(got[0].message, "event 4 — some typical message text here");
        assert_eq!(got[4].message, "event 0 — some typical message text here");
        assert!(read_recent_alerts(&p, 0).is_empty());
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn widens_the_tail_when_the_end_of_the_file_is_mostly_garbage() {
        use std::io::Write;
        let p = tmp();
        write_alerts(&p, 10);
        // 200 KB of unparsable junk lines AFTER the real alerts: the first 64 KiB tail
        // holds no alert at all, so the reader must widen until it finds them.
        let mut f = fs::OpenOptions::new().append(true).open(&p).unwrap();
        for _ in 0..4000 {
            writeln!(f, "not json {}", "x".repeat(40)).unwrap();
        }
        let got = read_recent_alerts(&p, 3);
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].message, "event 9 — some typical message text here");
        let _ = fs::remove_file(&p);
    }

    /// Only the alerts it keeps count towards the limit, however many others
    /// come after them.
    #[test]
    fn a_filtered_read_reaches_back_past_the_others() {
        let p = tmp();
        append_alert(&p, &Alert::new(AlertLevel::Warn, AlertKind::Fill, None, "the fill")).unwrap();
        write_alerts_appending(&p, 3000);
        let got = read_recent_alerts_where(&p, 5, |a| a.kind == AlertKind::Fill);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].message, "the fill");
        let _ = fs::remove_file(&p);
    }

    fn write_alerts_appending(path: &Path, n: usize) {
        for i in 0..n {
            append_alert(path, &Alert::new(AlertLevel::Info, AlertKind::Other, None, format!("event {i}"))).unwrap();
        }
    }

    #[test]
    fn missing_and_empty_files_are_empty() {
        assert!(read_recent_alerts(&tmp(), 10).is_empty());
        let p = tmp();
        fs::write(&p, b"").unwrap();
        assert!(read_recent_alerts(&p, 10).is_empty());
        let _ = fs::remove_file(&p);
    }
}

#[cfg(all(test, unix))]
// Tests set the process umask through libc to prove files are created private.
#[allow(unsafe_code)]
mod tests {
    use super::*;
    use crate::types::{Alert, AlertKind, AlertLevel};
    use std::os::unix::fs::PermissionsExt;

    fn mode(p: &Path) -> std::io::Result<u32> {
        Ok(fs::metadata(p)?.permissions().mode() & 0o777)
    }

    /// State files hold market names, API error text and earnings — private by
    /// default, and created that way (not chmod-ed afterwards).
    #[test]
    fn state_files_are_created_owner_only() {
        let dir = std::env::temp_dir().join(format!("pf-storage-{}", uuid::Uuid::new_v4()));
        crate::fsutil::create_private_dir(&dir).unwrap();

        let old = unsafe { libc::umask(0o000) };
        let r1 = save_markets(&dir.join("markets.json"), &[]);
        let r2 = append_alert(&dir.join("alerts.json"), &Alert::new(AlertLevel::Info, AlertKind::Other, None, "hello"));
        unsafe { libc::umask(old) };
        r1.unwrap();
        r2.unwrap();

        for f in ["markets.json", "alerts.json"] {
            assert_eq!(mode(&dir.join(f)).unwrap(), 0o600, "{f}");
        }
        // Still readable by the app, and appends keep working.
        append_alert(&dir.join("alerts.json"), &Alert::new(AlertLevel::Warn, AlertKind::Other, None, "second"))
            .unwrap();
        assert_eq!(read_recent_alerts(&dir.join("alerts.json"), 10).len(), 2);
        assert!(load_markets(&dir.join("markets.json")).unwrap().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    /// The reward-zone switches are created private like the other state files.
    #[test]
    fn the_zone_file_is_created_owner_only() {
        let dir = std::env::temp_dir().join(format!("pf-storage-{}", uuid::Uuid::new_v4()));
        crate::fsutil::create_private_dir(&dir).unwrap();
        let path = zone_file(&dir.join("markets.json"));
        let on = BTreeSet::from([format!("0x{}", "a".repeat(64))]);

        let old = unsafe { libc::umask(0o000) };
        let saved = save_zone_markets(&path, &on);
        unsafe { libc::umask(old) };
        saved.unwrap();

        assert_eq!(mode(&path).unwrap(), 0o600);
        assert_eq!(load_zone_markets(&path).unwrap(), on);
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod zone_tests {
    use super::*;

    const A: &str = "0x4c325469d9b516ef4e6b8f73a81a12607dec075e3c2fd454f91765aaeafc4760";
    const B: &str = "0x00000000000000000000000000000000000000000000000000000000000000aa";

    /// A fresh folder with `zone.json` holding `text`, if any.
    fn zone_json(text: Option<&str>) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("pf-zone-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = zone_file(&dir.join("markets.json"));
        if let Some(text) = text {
            fs::write(&path, text).unwrap();
        }
        (dir, path)
    }

    #[test]
    fn the_zone_file_sits_beside_markets_json() {
        assert_eq!(zone_file(Path::new("/data/markets.json")), PathBuf::from("/data/zone.json"));
    }

    /// No file: the switch is off everywhere, as before it existed.
    #[test]
    fn a_missing_zone_file_is_off_everywhere() {
        let (dir, path) = zone_json(None);
        assert!(load_zone_markets(&path).unwrap().is_empty());
        assert!(!path.exists(), "loading writes nothing");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_empty_list_is_off_everywhere() {
        let (dir, path) = zone_json(Some("[]\n"));
        assert!(load_zone_markets(&path).unwrap().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    /// Saved sorted, one id a line, and loaded back as saved.
    #[test]
    fn switches_load_as_saved_and_are_saved_sorted() {
        let (dir, path) = zone_json(None);
        let on = BTreeSet::from([A.to_string(), B.to_string()]);
        save_zone_markets(&path, &on).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), format!("[\n  \"{B}\",\n  \"{A}\"\n]\n"));
        assert_eq!(load_zone_markets(&path).unwrap(), on);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Condition ids are hex: any case, stray spaces and repeats all name one
    /// market, kept once in lower case.
    #[test]
    fn ids_in_any_case_with_spaces_or_twice_name_one_market() {
        let (upper, prefix) = (A.to_ascii_uppercase(), A.replacen("0x", "0X", 1));
        let (dir, path) = zone_json(Some(&format!(r#"["{upper}", " {A} ", "{prefix}", "{B}"]"#)));
        assert_eq!(load_zone_markets(&path).unwrap(), BTreeSet::from([A.to_string(), B.to_string()]));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A file that exists but can't be read as switches stops the start: the
    /// error names the file, and the file is left as it was for the owner.
    #[test]
    fn a_zone_file_that_is_not_a_list_of_ids_is_an_error_naming_the_file() {
        let half_bad = format!(r#"["{A}", "0xabc"]"#);
        for text in ["", "not json", r#"{"on": []}"#, "[1]", r#"["0xabc"]"#, &half_bad] {
            let (dir, path) = zone_json(Some(text));
            let err = format!("{:#}", load_zone_markets(&path).unwrap_err());
            assert!(err.contains(&path.display().to_string()), "{text:?}: {err}");
            assert_eq!(fs::read_to_string(&path).unwrap(), text, "left as it was");
            let _ = fs::remove_dir_all(&dir);
        }
        // The bad entry is named by its place, not echoed: the file is hand-edited text.
        let (dir, path) = zone_json(Some(&half_bad));
        let err = format!("{:#}", load_zone_markets(&path).unwrap_err());
        assert!(err.contains("entry 2 is not a condition id") && !err.contains("0xabc"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A zone file that can't be read at all (here a folder) is an error, never "off".
    #[test]
    fn an_unreadable_zone_file_is_an_error() {
        let (dir, path) = zone_json(None);
        fs::create_dir(&path).unwrap();
        let err = format!("{:#}", load_zone_markets(&path).unwrap_err());
        assert!(err.contains(&path.display().to_string()), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod watchlist_tests {
    use super::*;

    #[test]
    fn the_watchlist_file_sits_beside_markets_json() {
        assert_eq!(watchlist_file(Path::new("/data/markets.json")), PathBuf::from("/data/watchlist.json"));
        assert_eq!(watchlist_file(Path::new("markets.json")), PathBuf::from("watchlist.json"));
    }
}

#[cfg(test)]
mod load_tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn leg(id: &str, token_id: &str, distance: rust_decimal::Decimal) -> MarketConfig {
        MarketConfig {
            id: id.into(),
            url: "https://polymarket.com/event/e/m".into(),
            label: "Le Pen".into(),
            condition_id: "0xabc".into(),
            token_id: token_id.into(),
            token_label: "YES".into(),
            tick_size: dec!(0.01),
            distance,
            min_depth_between: dec!(0),
            order_size: dec!(10),
            expires_at: chrono::Utc::now() + chrono::Duration::days(1),
            paused: false,
            benchmark_bid: None,
            max_volatility: None,
            expiry_told: None,
        }
    }

    /// markets.json written before `expiry_told` existed loads, untold; a
    /// leg never told writes no `expiry_told`, and a told one keeps it.
    #[test]
    fn expiry_told_is_optional_on_disk() {
        let path = std::env::temp_dir().join(format!("pf-markets-{}.json", uuid::Uuid::new_v4()));
        save_markets(&path, &[leg("old", "123", dec!(0.02))]).unwrap();
        let written = fs::read_to_string(&path).unwrap();
        assert!(!written.contains("expiry_told"), "{written}");
        let loaded = load_markets(&path).unwrap();
        assert_eq!(loaded[0].expiry_told, None);

        let mut told = loaded[0].clone();
        told.expiry_told = Some(told.expires_at);
        save_markets(&path, &[told.clone()]).unwrap();
        let loaded = load_markets(&path).unwrap();
        let _ = fs::remove_file(&path);
        assert_eq!(loaded[0].expiry_told, Some(told.expires_at));
    }

    /// A leg that fails validation is kept, paused, instead of vanishing: the
    /// next save would delete it for good and leave any resting order untracked.
    #[test]
    fn an_invalid_leg_is_loaded_paused_not_dropped() {
        let path = std::env::temp_dir().join(format!("pf-markets-{}.json", uuid::Uuid::new_v4()));
        save_markets(&path, &[leg("good", "123", dec!(0.02)), leg("bad", "456", dec!(0))]).unwrap();
        let loaded = load_markets(&path).unwrap();
        let _ = fs::remove_file(&path);
        let ids: Vec<&str> = loaded.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["good", "bad"], "both legs kept, in file order");
        assert!(!loaded[0].paused, "a valid leg is untouched");
        assert!(loaded[1].paused, "the invalid leg is paused");
        assert_eq!(loaded[1].distance, dec!(0), "its values are kept as they were, for Edit to fix");
    }

    /// Auto-pause trips on the best bid's move from the benchmark: a saved
    /// limit without one would never trip, so the leg is loaded paused and says why.
    #[test]
    fn an_auto_pause_limit_without_a_benchmark_is_loaded_paused() {
        let path = std::env::temp_dir().join(format!("pf-markets-{}.json", uuid::Uuid::new_v4()));
        let mut no_benchmark = leg("vol", "123", dec!(0.02));
        no_benchmark.max_volatility = Some(dec!(0.03));
        save_markets(&path, &[no_benchmark]).unwrap();
        let loaded = load_markets(&path).unwrap();
        let _ = fs::remove_file(&path);
        assert!(loaded[0].paused, "a limit that can never trip doesn't trade");
        assert_eq!(
            loaded[0].describe_problem().as_deref(),
            Some(
                "Le Pen (YES): auto-pause is set but has no starting best bid to measure from. Fix it in Edit, or \
                 remove it."
            )
        );
        assert_eq!(loaded[0].max_volatility, Some(dec!(0.03)), "kept as it was");
    }

    /// A size above the dashboard's cap would overflow the engine's sizing and
    /// own-order sums: the leg is loaded paused, and Edit can set a new size.
    #[test]
    fn a_size_above_the_dashboard_cap_is_loaded_paused() {
        let path = std::env::temp_dir().join(format!("pf-markets-{}.json", uuid::Uuid::new_v4()));
        let mut huge = leg("big", "123", dec!(0.02));
        huge.order_size = dec!(10000000000000000000000000000);
        save_markets(&path, &[huge]).unwrap();
        let loaded = load_markets(&path).unwrap();
        let _ = fs::remove_file(&path);
        assert!(loaded[0].paused, "a size the dashboard would refuse doesn't trade");
        assert_eq!(
            loaded[0].describe_problem().as_deref(),
            Some(
                "Le Pen (YES): order_size must be at most 1000000, got 10000000000000000000000000000. Fix it in \
                 Edit, or remove it."
            )
        );
        assert_eq!(loaded[0].order_size, dec!(10000000000000000000000000000), "kept as it was");
    }

    /// A tick finer than Polymarket's finest (0.0001) would overflow the
    /// engine's share maths. Edit has no tick field: the leg can only be added again.
    #[test]
    fn a_tick_below_polymarkets_finest_is_loaded_paused() {
        let path = std::env::temp_dir().join(format!("pf-markets-{}.json", uuid::Uuid::new_v4()));
        let mut fine = leg("fine", "123", dec!(0.02));
        fine.tick_size = dec!(0.000000000000000000000001);
        save_markets(&path, &[fine]).unwrap();
        let loaded = load_markets(&path).unwrap();
        let _ = fs::remove_file(&path);
        assert!(loaded[0].paused, "a tick Polymarket never uses doesn't trade");
        assert_eq!(
            loaded[0].describe_problem().as_deref(),
            Some(
                "Le Pen (YES): tick_size must be at least 0.0001, got 0.000000000000000000000001. Remove it and add \
                 the market again."
            )
        );
        assert_eq!(loaded[0].tick_size, dec!(0.000000000000000000000001), "kept as it was");
    }

    /// The bounds are the dashboard's own, inclusive: a leg at exactly the
    /// size cap and Polymarket's finest tick loads exactly as saved.
    #[test]
    fn a_leg_at_the_size_cap_and_finest_tick_loads_exactly_as_saved() {
        let path = std::env::temp_dir().join(format!("pf-markets-{}.json", uuid::Uuid::new_v4()));
        let mut edge = leg("edge", "123", dec!(0.02));
        edge.order_size = dec!(1000000);
        edge.tick_size = dec!(0.0001);
        let legs = [edge];
        save_markets(&path, &legs).unwrap();
        let loaded = load_markets(&path).unwrap();
        let _ = fs::remove_file(&path);
        assert_eq!(serde_json::to_string(&loaded).unwrap(), serde_json::to_string(&legs).unwrap());
    }

    /// A distance, depth ahead or auto-pause limit outside the dashboard's
    /// bounds, or a tick coarser than Polymarket's coarsest, would trade or
    /// overflow the engine's price maths: each leg is loaded paused, says why,
    /// and keeps its values. Edit has no tick field.
    #[test]
    fn values_outside_the_dashboard_bounds_are_loaded_paused() {
        // (case, how the leg is changed, the problem described)
        type Case = (&'static str, fn(&mut MarketConfig), &'static str);
        let cases: [Case; 10] = [
            (
                "huge distance",
                |c| c.distance = dec!(100000000000000000000000000),
                "distance must be at most 0.5, got 100000000000000000000000000. Fix it in Edit, or remove it.",
            ),
            (
                "distance just over",
                |c| c.distance = dec!(0.51),
                "distance must be at most 0.5, got 0.51. Fix it in Edit, or remove it.",
            ),
            (
                "depth over",
                |c| c.min_depth_between = dec!(100000001),
                "min_depth_between must be at most 100000000, got 100000001. Fix it in Edit, or remove it.",
            ),
            (
                "negative limit",
                |c| c.max_volatility = Some(dec!(-1000000000000000000000000000)),
                "max_volatility must be > 0, got -1000000000000000000000000000. Fix it in Edit, or remove it.",
            ),
            (
                "zero limit",
                |c| c.max_volatility = Some(dec!(0)),
                "max_volatility must be > 0, got 0. Fix it in Edit, or remove it.",
            ),
            (
                "limit over",
                |c| c.max_volatility = Some(dec!(1.01)),
                "max_volatility must be at most 1, got 1.01. Fix it in Edit, or remove it.",
            ),
            (
                "huge benchmark",
                |c| {
                    c.max_volatility = Some(dec!(0.03));
                    c.benchmark_bid = Some(dec!(1000000000000000000000000000));
                },
                "benchmark_bid must be between 0.0001 and 0.9999, got 1000000000000000000000000000. Change or turn \
                 off its auto-pause limit in Edit, or remove it.",
            ),
            (
                "benchmark of 1",
                |c| {
                    c.max_volatility = Some(dec!(0.03));
                    c.benchmark_bid = Some(dec!(1));
                },
                "benchmark_bid must be between 0.0001 and 0.9999, got 1. Change or turn off its auto-pause limit in \
                 Edit, or remove it.",
            ),
            (
                "benchmark of 0",
                |c| {
                    c.max_volatility = Some(dec!(0.03));
                    c.benchmark_bid = Some(dec!(0));
                },
                "benchmark_bid must be between 0.0001 and 0.9999, got 0. Change or turn off its auto-pause limit in \
                 Edit, or remove it.",
            ),
            (
                "huge tick",
                |c| c.tick_size = dec!(1000000000000000000000000000),
                "tick_size must be at most 0.1, got 1000000000000000000000000000. Remove it and add the market again.",
            ),
        ];
        let mut loaded_active = Vec::new();
        for (name, set, problem) in cases {
            let path = std::env::temp_dir().join(format!("pf-markets-{}.json", uuid::Uuid::new_v4()));
            let mut c = leg("x", "123", dec!(0.02));
            c.benchmark_bid = Some(dec!(0.40));
            set(&mut c);
            save_markets(&path, std::slice::from_ref(&c)).unwrap();
            let loaded = load_markets(&path).unwrap();
            let _ = fs::remove_file(&path);
            if !loaded[0].paused {
                loaded_active.push(name);
                continue;
            }
            assert_eq!(loaded[0].describe_problem(), Some(format!("Le Pen (YES): {problem}")), "{name}");
            c.paused = true;
            assert_eq!(serde_json::to_string(&loaded[0]).unwrap(), serde_json::to_string(&c).unwrap(), "{name}: kept");
        }
        assert!(loaded_active.is_empty(), "loaded active: {loaded_active:?}");
    }

    /// These bounds are inclusive, like the dashboard's: a leg exactly at each
    /// cap, one with a limit just above 0 and benchmarks at the lowest and
    /// highest price load exactly as saved. A benchmark is only read with a
    /// limit set, so one left over with the limit off is not checked.
    #[test]
    fn legs_at_the_distance_depth_limit_benchmark_and_tick_bounds_load_exactly_as_saved() {
        let path = std::env::temp_dir().join(format!("pf-markets-{}.json", uuid::Uuid::new_v4()));
        let mut at_caps = leg("caps", "1", dec!(0.50));
        at_caps.min_depth_between = dec!(100000000);
        at_caps.max_volatility = Some(dec!(1.00));
        at_caps.benchmark_bid = Some(dec!(0.9999));
        at_caps.tick_size = dec!(0.1);
        let mut tiny_limit = leg("tiny", "2", dec!(0.02));
        tiny_limit.max_volatility = Some(dec!(0.0001));
        tiny_limit.benchmark_bid = Some(dec!(0.0001));
        let mut limit_off = leg("off", "3", dec!(0.02));
        limit_off.benchmark_bid = Some(dec!(1000000000000000000000000000));
        let legs = [at_caps, tiny_limit, limit_off];
        save_markets(&path, &legs).unwrap();
        let loaded = load_markets(&path).unwrap();
        let _ = fs::remove_file(&path);
        assert_eq!(serde_json::to_string(&loaded).unwrap(), serde_json::to_string(&legs).unwrap());
    }

    /// Valid legs load exactly as saved: auto-pause with its benchmark, no
    /// auto-pause, and a benchmark left over from a limit turned off in Edit.
    #[test]
    fn valid_legs_load_exactly_as_saved() {
        let path = std::env::temp_dir().join(format!("pf-markets-{}.json", uuid::Uuid::new_v4()));
        let mut with_limit = leg("a", "1", dec!(0.02));
        with_limit.max_volatility = Some(dec!(0.03));
        with_limit.benchmark_bid = Some(dec!(0.40));
        let mut limit_off = leg("c", "3", dec!(0.02));
        limit_off.benchmark_bid = Some(dec!(0.40));
        let legs = [with_limit, leg("b", "2", dec!(0.02)), limit_off];
        save_markets(&path, &legs).unwrap();
        let loaded = load_markets(&path).unwrap();
        let _ = fs::remove_file(&path);
        assert_eq!(serde_json::to_string(&loaded).unwrap(), serde_json::to_string(&legs).unwrap());
    }

    /// Legs sharing an id would share one order status and attempt, and Remove
    /// of one would remove them all. Each is kept: the first as it was, every
    /// later one paused under a new id that no other leg has.
    #[test]
    fn legs_sharing_an_id_are_kept_apart_and_the_copies_paused() {
        let path = std::env::temp_dir().join(format!("pf-markets-{}.json", uuid::Uuid::new_v4()));
        let legs = [
            leg("dup", "1", dec!(0.02)),
            leg("dup", "2", dec!(0.02)),
            leg("dup-dup2", "3", dec!(0.02)),
            leg("dup", "4", dec!(0.02)),
        ];
        save_markets(&path, &legs).unwrap();
        let loaded = load_markets(&path).unwrap();
        let _ = fs::remove_file(&path);
        let got: Vec<(&str, &str, bool)> =
            loaded.iter().map(|c| (c.id.as_str(), c.token_id.as_str(), c.paused)).collect();
        assert_eq!(
            got,
            [("dup", "1", false), ("dup-dup3", "2", true), ("dup-dup2", "3", false), ("dup-dup4", "4", true)],
            "all kept in file order, ids unique, copies paused"
        );
    }
}

//! Your rank among every wallet that has earned Polymarket liquidity rewards,
//! by rewards earned, from PolyRewards (polyrewards.fun), an independent
//! community leaderboard. It has no official
//! API, so this reads the public data files its own page loads and finds your
//! wallet locally: your address is never sent anywhere.
//!
//! Everything from the site is treated as hostile: downloads are size- and
//! time-capped with redirects refused, only two integers (`rank`, `total`) and
//! a strictly validated folder name are kept, every other field (names, HTML,
//! scripts…) is skipped without being stored, nothing from it is ever rendered
//! or logged, and any surprise just makes the card say "rank unavailable" (or
//! keep the last rank it found, marked as not current) and try again in a few
//! minutes.

use std::borrow::Cow;
use std::fmt;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use eyre::{eyre, Result};
use serde::de::{DeserializeSeed, Deserializer, SeqAccess, Visitor};
use serde::Deserialize;

const BASE: &str = "https://polyrewards.fun/";
/// Link for the card: the leaderboard itself.
pub const SITE_URL: &str = "https://polyrewards.fun/";
const META_TIMEOUT: Duration = Duration::from_secs(10);
/// meta.json is a few hundred bytes (Oct 2026).
const MAX_META_BYTES: usize = 64 << 10;
/// The full list is ~27 MB, ~6.5 MB gzipped (Nov 2026). Uncompressed it took
/// over two minutes to arrive, hence gzip and a generous timeout.
const LIST_TIMEOUT: Duration = Duration::from_secs(180);
/// Cap on the list, both as sent and once decompressed (so a small "zip bomb"
/// can't fill memory).
const MAX_LIST_BYTES: usize = 64 << 20;

/// Holds the build error text instead of panicking; each request reports it.
static HTTP: LazyLock<Result<reqwest::Client, String>> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent(concat!("polyfarmer/", env!("CARGO_PKG_VERSION"), " (+https://github.com/Vayz0001/polyfarmer)"))
        // Stay on their host: a redirect could point the download anywhere.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())
});

#[derive(Debug, Clone, PartialEq)]
pub enum LpRank {
    Ranked {
        rank: u64,
        total: u64,
    },
    /// The leaderboard loaded but this wallet isn't on it (yet).
    NotRanked {
        total: u64,
    },
    /// The last check failed, but an earlier one found this rank: keep showing
    /// it (marked as not current) rather than blanking the card.
    Outdated {
        rank: u64,
        total: u64,
    },
    Unavailable,
}

/// How long a successful lookup is reused. PolyRewards publishes about twice a
/// day, and the big list is only downloaded again when it changed, so an hourly
/// check costs one tiny meta.json request.
pub const REFRESH_EVERY: Duration = Duration::from_secs(3600);
/// After a failed lookup, try again this soon (one attempt at a time, so a
/// dashboard left open never hammers the site).
pub const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(300);

impl LpRank {
    /// How long this result stays fresh in the dashboard's cache.
    pub fn ttl(&self) -> Duration {
        match self {
            LpRank::Ranked { .. } | LpRank::NotRanked { .. } => REFRESH_EVERY,
            LpRank::Outdated { .. } | LpRank::Unavailable => RETRY_AFTER_FAILURE,
        }
    }

    /// The result of a new lookup, given what the card showed before: a failure
    /// keeps the last known rank (as `Outdated`) instead of replacing it.
    pub fn after(self, previous: Option<&LpRank>) -> LpRank {
        match (self, previous) {
            (LpRank::Unavailable, Some(&(LpRank::Ranked { rank, total } | LpRank::Outdated { rank, total }))) => {
                LpRank::Outdated { rank, total }
            }
            (now, _) => now,
        }
    }

    /// "Top 1000", or the percentile bucket rounded up (never flattering): to
    /// the tenth under 10% ("Top 0.9%", "Top 2.7%", "Top 3%"), else to the
    /// whole percent ("Top 10%", "Top 37%"), from "Top 0.1%" to "Top 100%".
    pub fn tier(&self) -> Option<String> {
        let (LpRank::Ranked { rank, total } | LpRank::Outdated { rank, total }) = *self else { return None };
        if rank <= 1000 {
            return Some("Top 1000".into());
        }
        if total == 0 {
            return None;
        }
        // Widened so third-party numbers can't overflow (u64::MAX * 1000 fits).
        let (rank, total) = (u128::from(rank), u128::from(total));
        let tenths = (rank * 1000).div_ceil(total).max(1);
        if tenths >= 100 {
            let pct = (rank * 100).div_ceil(total).min(100);
            return Some(format!("Top {pct}%"));
        }
        Some(match tenths % 10 {
            0 => format!("Top {}%", tenths / 10),
            tenth => format!("Top {}.{tenth}%", tenths / 10),
        })
    }
}

#[derive(Debug, Deserialize)]
struct Meta {
    total: u64,
    data_path: String,
}

#[derive(Debug, Deserialize)]
struct Entry<'a> {
    rank: u64,
    #[serde(borrow)]
    address: Cow<'a, str>,
}

/// The last successful lookup, so the big list is only downloaded again when
/// PolyRewards publishes new data (their `data_path` changes) or the wallet
/// changes.
struct Memo {
    data_path: String,
    address: String,
    rank: Option<u64>,
}

static LAST: Mutex<Option<Memo>> = Mutex::new(None);

/// Look up `address` on the leaderboard. Never fails: any problem is
/// `Unavailable`, so the dashboard just says so.
pub async fn fetch(address: &str) -> LpRank {
    match lookup(address).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("Rewards rank unavailable: {e:#}");
            LpRank::Unavailable
        }
    }
}

async fn lookup(address: &str) -> Result<LpRank> {
    let address = address.to_ascii_lowercase();
    let meta = parse_meta(&download(&format!("{BASE}meta.json"), META_TIMEOUT, MAX_META_BYTES, false).await?.0)?;

    let cached = {
        let last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        last.as_ref().filter(|m| m.data_path == meta.data_path && m.address == address).map(|m| m.rank)
    };
    let rank = match cached {
        Some(rank) => rank,
        None => {
            let url = format!("{BASE}{}all.json", meta.data_path);
            let (body, gzipped) = download(&url, LIST_TIMEOUT, MAX_LIST_BYTES, true).await?;
            // ~27 MB of JSON: unpack and parse off the async runtime so the dashboard stays responsive.
            let needle = address.clone();
            let rank = tokio::task::spawn_blocking(move || {
                let json = if gzipped { gunzip(&body, MAX_LIST_BYTES)? } else { body };
                find_rank(&json, &needle)
            })
            .await??;
            *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some(Memo { data_path: meta.data_path, address, rank });
            rank
        }
    };
    Ok(match rank {
        Some(rank) => LpRank::Ranked { rank, total: meta.total },
        None => LpRank::NotRanked { total: meta.total },
    })
}

/// Only their own data folder, e.g. `_data/e673eb18cd384e62a37ff0e50e22603e/`.
fn valid_data_path(p: &str) -> bool {
    p.strip_prefix("_data/")
        .and_then(|rest| rest.strip_suffix('/'))
        .is_some_and(|hash| hash.len() == 32 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// GET `url` (always ours: `BASE` plus a validated path), refusing anything but
/// a 2xx and stopping as soon as the body passes `max` bytes, whatever the
/// server claims about its size. With `gzip`, asks for a gzipped body; the
/// bool says whether it came back gzipped (plain is fine too).
async fn download(url: &str, timeout: Duration, max: usize, gzip: bool) -> Result<(Vec<u8>, bool)> {
    let http = HTTP.as_ref().map_err(|e| eyre!("HTTP client unavailable: {e}"))?;
    let mut req = http.get(url).timeout(timeout);
    if gzip {
        req = req.header(reqwest::header::ACCEPT_ENCODING, "gzip");
    }
    let mut resp = req.send().await?;
    if !resp.status().is_success() {
        return Err(eyre!("PolyRewards answered HTTP {}", resp.status().as_u16()));
    }
    let gzipped = match resp.headers().get(reqwest::header::CONTENT_ENCODING) {
        None => false,
        Some(v) if gzip && v.as_bytes().eq_ignore_ascii_case(b"gzip") => true,
        Some(_) => return Err(eyre!("PolyRewards sent an unexpected content encoding")),
    };
    if resp.content_length().is_some_and(|n| n > max as u64) {
        return Err(eyre!("PolyRewards file is larger than {max} bytes"));
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if body.len() + chunk.len() > max {
            return Err(eyre!("PolyRewards file is larger than {max} bytes"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok((body, gzipped))
}

/// Unpack a gzip body, refusing to grow past `max` bytes.
fn gunzip(body: &[u8], max: usize) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(body)
        .take(max as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|_| eyre!("PolyRewards sent a broken gzip file"))?;
    if out.len() > max {
        return Err(eyre!("PolyRewards file is larger than {max} bytes once unpacked"));
    }
    Ok(out)
}

/// Parse errors only say *where* the data was wrong: serde's message quotes the
/// offending value, which must not reach the logs.
fn data_error(what: &str, e: &serde_json::Error) -> eyre::Report {
    eyre!("unexpected {what} from PolyRewards (line {}, column {})", e.line(), e.column())
}

fn parse_meta(body: &[u8]) -> Result<Meta> {
    let meta: Meta = serde_json::from_slice(body).map_err(|e| data_error("meta.json", &e))?;
    if !valid_data_path(&meta.data_path) {
        return Err(eyre!("unexpected data_path in PolyRewards meta.json"));
    }
    Ok(meta)
}

/// Rank of `address` in the leaderboard list, read one entry at a time so
/// memory stays at the size of the download however many entries it holds.
fn find_rank(body: &[u8], address: &str) -> Result<Option<u64>> {
    let mut de = serde_json::Deserializer::from_slice(body);
    let rank = FindRank(address).deserialize(&mut de).map_err(|e| data_error("leaderboard", &e))?;
    de.end().map_err(|e| data_error("leaderboard", &e))?;
    Ok(rank)
}

struct FindRank<'s>(&'s str);

impl<'de> DeserializeSeed<'de> for FindRank<'_> {
    type Value = Option<u64>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for FindRank<'_> {
    type Value = Option<u64>;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a list of leaderboard entries")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut found = None;
        while let Some(e) = seq.next_element::<Entry<'de>>()? {
            if found.is_none() && e.address.eq_ignore_ascii_case(self.0) {
                found = Some(e.rank);
            }
        }
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_rank_case_insensitively_and_ignores_other_fields() {
        let body = br#"[
            {"rank": 1, "name": "<script>", "address": "0x9d84ce0306f8551e02efef1680475fc0f1dc1344", "rewards": 1235937},
            {"rank": 2, "name": null, "address": "0xC8AB97A9089A9FF7E6EF0688E6E591A066946418", "rewards": 1.5}
        ]"#;
        assert_eq!(find_rank(body, "0xc8ab97a9089a9ff7e6ef0688e6e591a066946418").unwrap(), Some(2));
        assert_eq!(find_rank(body, "0x0000000000000000000000000000000000000000").unwrap(), None);
        assert!(find_rank(b"{\"not\":\"a list\"}", "0x1").is_err());
        assert!(find_rank(b"[] trailing", "0x1").is_err());
        assert!(find_rank(b"[{\"rank\": -1, \"address\": \"0x1\"}]", "0x1").is_err());
    }

    /// Whatever the site sends, nothing of it comes back out: not in the result,
    /// not in an error message (which ends up in the logs).
    #[test]
    fn hostile_payloads_are_rejected_or_ignored_and_never_echoed() {
        const XSS: &str = "<script>alert(1)</script>";
        let me = "0xc8ab97a9089a9ff7e6ef0688e6e591a066946418";

        // Script in the fields we skip: ignored, the rank still comes through.
        let body = format!(r#"[{{"rank":3,"name":"{XSS}","address":"{me}","rewards":"{XSS}","x":{{"y":["{XSS}"]}}}}]"#);
        assert_eq!(find_rank(body.as_bytes(), me).unwrap(), Some(3));

        // Script where we expect a number, an HTML page instead of JSON, a script
        // as the folder name: errors, and the payload is not in the message.
        let bad_rank = format!(r#"[{{"rank":"{XSS}","address":"{me}"}}]"#);
        let html = format!("<!doctype html><html><body>{XSS}</body></html>");
        let bad_meta = format!(r#"{{"total":5,"data_path":"{XSS}"}}"#);
        let bad_total = format!(r#"{{"total":"{XSS}","data_path":"_data/e673eb18cd384e62a37ff0e50e22603e/"}}"#);
        for err in [
            find_rank(bad_rank.as_bytes(), me).unwrap_err(),
            find_rank(html.as_bytes(), me).unwrap_err(),
            parse_meta(html.as_bytes()).unwrap_err(),
            parse_meta(bad_meta.as_bytes()).unwrap_err(),
            parse_meta(bad_total.as_bytes()).unwrap_err(),
        ] {
            let msg = format!("{err:#}");
            assert!(!msg.contains("script") && !msg.contains('<'), "payload leaked into: {msg}");
        }

        // Deeply nested junk (a stack-exhaustion attempt) doesn't crash: in a
        // skipped field it is skipped without recursion; where we read a value
        // it is refused by serde_json's depth limit.
        let (open, close) = ("[".repeat(100_000), "]".repeat(100_000));
        let deep_skipped = format!(r#"[{{"rank":1,"address":"{me}","name":{open}{close}}}]"#);
        assert_eq!(find_rank(deep_skipped.as_bytes(), me).unwrap(), Some(1));
        let deep_read = format!(r#"[{{"rank":{open}{close},"address":"{me}"}}]"#);
        assert!(find_rank(deep_read.as_bytes(), me).is_err());
        assert!(find_rank(format!("{open}{close}").as_bytes(), me).is_err());

        // A valid meta.json with extra fields is fine.
        let ok =
            parse_meta(br#"{"total":171709,"data_path":"_data/e673eb18cd384e62a37ff0e50e22603e/","x":"<b>"}"#).unwrap();
        assert_eq!(ok.total, 171_709);
    }

    #[test]
    fn gunzip_round_trips_and_refuses_bombs_and_junk() {
        use std::io::Write;
        let gz = |data: &[u8]| {
            let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            e.write_all(data).unwrap();
            e.finish().unwrap()
        };
        let me = "0xc8ab97a9089a9ff7e6ef0688e6e591a066946418";
        let list = format!(r#"[{{"rank":4,"name":"x","address":"{me}","rewards":1}}]"#);
        assert_eq!(find_rank(&gunzip(&gz(list.as_bytes()), 1 << 20).unwrap(), me).unwrap(), Some(4));

        // 10 MB of zeros squeezes into ~10 KB: refused at the cap, not unpacked whole.
        let bomb = gz(&vec![0u8; 10 << 20]);
        assert!(bomb.len() < 64 << 10);
        let err = gunzip(&bomb, 1 << 20).unwrap_err();
        assert!(format!("{err:#}").contains("larger than"));
        // Exactly at the cap is fine.
        assert_eq!(gunzip(&gz(&[b' '; 1000]), 1000).unwrap().len(), 1000);

        // Not gzip, or cut short: an error that doesn't quote the data.
        for junk in [b"<script>alert(1)</script>".to_vec(), gz(list.as_bytes())[..20].to_vec()] {
            let msg = format!("{:#}", gunzip(&junk, 1 << 20).unwrap_err());
            assert!(!msg.contains("script") && !msg.contains('<'), "{msg}");
        }
    }

    #[test]
    fn a_failed_check_keeps_the_last_rank_and_retries_sooner() {
        let ranked = LpRank::Ranked { rank: 1_482, total: 171_709 };
        let outdated = LpRank::Outdated { rank: 1_482, total: 171_709 };
        // Failure after a rank: keep it, marked outdated; again: still kept.
        assert_eq!(LpRank::Unavailable.after(Some(&ranked)), outdated);
        assert_eq!(LpRank::Unavailable.after(Some(&outdated)), outdated);
        // Failure with nothing (or nothing useful) before: unavailable.
        assert_eq!(LpRank::Unavailable.after(None), LpRank::Unavailable);
        assert_eq!(LpRank::Unavailable.after(Some(&LpRank::NotRanked { total: 5 })), LpRank::Unavailable);
        // Any success replaces whatever was there.
        let fresh = LpRank::Ranked { rank: 900, total: 171_800 };
        assert_eq!(fresh.clone().after(Some(&outdated)), fresh);
        assert_eq!(LpRank::NotRanked { total: 9 }.after(Some(&ranked)), LpRank::NotRanked { total: 9 });
        // Failures retry in minutes, successes are reused for an hour.
        assert_eq!(LpRank::Unavailable.ttl(), RETRY_AFTER_FAILURE);
        assert_eq!(outdated.ttl(), RETRY_AFTER_FAILURE);
        assert_eq!(ranked.ttl(), REFRESH_EVERY);
        assert!(RETRY_AFTER_FAILURE < REFRESH_EVERY);
        assert_eq!(outdated.tier().as_deref(), Some("Top 0.9%"));
    }

    #[test]
    fn data_path_must_be_their_hash_folder() {
        assert!(valid_data_path("_data/e673eb18cd384e62a37ff0e50e22603e/"));
        assert!(!valid_data_path("_data/e673eb18cd384e62a37ff0e50e22603e"));
        assert!(!valid_data_path("_data/../../etc/passwd/"));
        assert!(!valid_data_path("https://evil.example/_data/e673eb18cd384e62a37ff0e50e22603e/"));
        assert!(!valid_data_path("_data/e673eb18cd384e62a37ff0e50e2260zz/"));
    }

    #[test]
    fn tiers() {
        let r = |rank, total| LpRank::Ranked { rank, total }.tier();
        assert_eq!(r(7, 171_709).as_deref(), Some("Top 1000"));
        assert_eq!(r(1_500, 171_709).as_deref(), Some("Top 0.9%"));
        assert_eq!(r(1_718, 171_709).as_deref(), Some("Top 1.1%"));
        assert_eq!(r(17_000, 171_709).as_deref(), Some("Top 10%"));
        assert_eq!(r(171_709, 171_709).as_deref(), Some("Top 100%"));
        assert_eq!(LpRank::NotRanked { total: 5 }.tier(), None);
        // Nonsense from upstream doesn't overflow or divide by zero.
        assert_eq!(r(u64::MAX, 171_709).as_deref(), Some("Top 100%"));
        assert_eq!(r(5_000, 0), None);
    }

    #[test]
    fn tiers_under_ten_percent_show_one_decimal_rounded_up() {
        let r = |rank, total| LpRank::Ranked { rank, total }.tier();
        assert_eq!(r(1_000, 171_709).as_deref(), Some("Top 1000"));
        // 1,001 of 171,709 is 0.58%: rounded up to the tenth.
        assert_eq!(r(1_001, 171_709).as_deref(), Some("Top 0.6%"));
        assert_eq!(r(1_500, 171_709).as_deref(), Some("Top 0.9%"));
        // 1.0005% rounds up, never down to a flattering 1.0%.
        assert_eq!(r(1_718, 171_709).as_deref(), Some("Top 1.1%"));
        assert_eq!(r(4_500, 171_709).as_deref(), Some("Top 2.7%"));
        // A whole tenth-rounded percent drops the ".0".
        assert_eq!(r(1_717_090, 171_709_000).as_deref(), Some("Top 1%"));
        assert_eq!(r(3_000, 100_000).as_deref(), Some("Top 3%"));
        assert_eq!(r(3_001, 100_000).as_deref(), Some("Top 3.1%"));
        assert_eq!(r(9_901, 100_000).as_deref(), Some("Top 10%"));
        // Smallest shown is 0.1%, even on a huge field.
        assert_eq!(r(1_001, u64::MAX).as_deref(), Some("Top 0.1%"));
        // Rounding up to 10.0% or more switches to whole percents.
        assert_eq!(r(17_000, 171_709).as_deref(), Some("Top 10%"));
        assert_eq!(r(17_200, 171_709).as_deref(), Some("Top 11%"));
        assert_eq!(r(171_709, 171_709).as_deref(), Some("Top 100%"));
        assert_eq!(LpRank::Outdated { rank: 1_718, total: 171_709 }.tier().as_deref(), Some("Top 1.1%"));
        // Nonsense from upstream doesn't overflow, divide by zero or flatter.
        assert_eq!(r(u64::MAX, 171_709).as_deref(), Some("Top 100%"));
        assert_eq!(r(u64::MAX / 500, u64::MAX).as_deref(), Some("Top 0.2%"));
        assert_eq!(r(5_000, 0), None);
    }
}

/// Against the live site (`cargo test -- --ignored`): the top wallet on the
/// leaderboard must come back as #1.
#[cfg(test)]
mod live {
    #[tokio::test]
    #[ignore = "network"]
    async fn top_wallet_is_rank_one() {
        let r = super::fetch("0x9d84ce0306f8551e02efef1680475fc0f1dc1344").await;
        assert!(matches!(r, super::LpRank::Ranked { rank: 1, total } if total > 1000), "{r:?}");
    }
}

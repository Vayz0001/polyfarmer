//! The watchlist: the markets the owner starred on Find Markets, saved on the
//! bot in `watchlist.json` beside markets.json (`storage::watchlist_file`).
//! Web state only: the engine never reads it.
//!
//! The file is `{"version": 1, "markets": [...]}`, newest first, each market
//! with its condition id, slug, a snapshot of its question, image and outcome
//! names, and when it was added. The snapshot lets the row still be shown
//! when Polymarket no longer lists the market. It is written whole,
//! atomically and owner-only, like markets.json.
//!
//! Read once, at startup. No file is an empty list. A file this bot could
//! not have written (unreadable, another version, a bad or repeated market,
//! more than [`MAX_MARKETS`]) makes the watchlist unavailable until the next
//! start: nothing is listed, nothing is saved, and the file is left as it
//! is, so a star never writes over a list that didn't load.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use eyre::{bail, eyre};
use serde::{Deserialize, Serialize};

use crate::engine::zone_data::is_condition_id;
use crate::rewards::gamma_resolve::valid_slug;
use crate::sync_ext::LockExt;

/// The most markets the watchlist keeps.
pub const MAX_MARKETS: usize = 200;

/// The `version` of the file format.
const FILE_VERSION: u32 = 1;
/// Longer snapshot texts are cut to these lengths, in characters.
const MAX_QUESTION_CHARS: usize = 500;
const MAX_OUTCOME_CHARS: usize = 100;
/// Outcome names past this many are left out.
const MAX_OUTCOMES: usize = 8;
/// A longer image URL is left out, in bytes.
const MAX_IMAGE_LEN: usize = 1024;
/// A larger file is refused unread: [`MAX_MARKETS`] markets at every cap
/// above, each character escaped at its longest, stay under 3 MiB.
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// A market's condition id: `0x` and 64 hex digits, lowercase.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct ConditionId(String);

impl ConditionId {
    /// `raw` trimmed and lowercased, if it is a condition id.
    pub fn parse(raw: &str) -> Option<Self> {
        let id = raw.trim().to_ascii_lowercase();
        is_condition_id(&id).then_some(Self(id))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ConditionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A market on the watchlist, with what its row shows when Polymarket no
/// longer lists it. Serialized as its entry in the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WatchedMarket {
    condition_id: ConditionId,
    slug: String,
    question: String,
    image: Option<String>,
    outcomes: Vec<String>,
    added_at: DateTime<Utc>,
}

impl WatchedMarket {
    /// A market to watch, added at `added_at`. `None` if `slug` isn't one
    /// Polymarket could have (the row links to the market by it). The
    /// snapshot is bounded: the question and each outcome name are trimmed
    /// and cut to a fixed length, outcome names past the eighth are left
    /// out, and an image that isn't an `https://` URL of a sane length is
    /// left out.
    pub fn new(
        condition_id: ConditionId,
        slug: &str,
        question: &str,
        image: Option<&str>,
        outcomes: &[String],
        added_at: DateTime<Utc>,
    ) -> Option<Self> {
        if !valid_slug(slug) {
            return None;
        }
        Some(Self {
            condition_id,
            slug: slug.to_string(),
            question: cut(question, MAX_QUESTION_CHARS),
            image: image
                .map(str::trim)
                .filter(|url| url.starts_with("https://") && url.len() <= MAX_IMAGE_LEN)
                .map(str::to_string),
            outcomes: outcomes.iter().take(MAX_OUTCOMES).map(|o| cut(o, MAX_OUTCOME_CHARS)).collect(),
            added_at,
        })
    }

    pub fn condition_id(&self) -> &ConditionId {
        &self.condition_id
    }

    /// The market's slug, as `/markets/view?slug=` takes it.
    pub fn slug(&self) -> &str {
        &self.slug
    }

    pub fn question(&self) -> &str {
        &self.question
    }

    /// The market's image, an `https://` URL.
    pub fn image(&self) -> Option<&str> {
        self.image.as_deref()
    }

    pub fn outcomes(&self) -> &[String] {
        &self.outcomes
    }

    pub fn added_at(&self) -> DateTime<Utc> {
        self.added_at
    }
}

/// `text` trimmed and cut to `max` characters.
fn cut(text: &str, max: usize) -> String {
    text.trim().chars().take(max).collect()
}

/// What [`Watchlist::add`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddOutcome {
    Added,
    /// The market was on the list already: it keeps its place and snapshot.
    AlreadyThere,
    /// The list holds [`MAX_MARKETS`] markets: nothing was added.
    Full,
}

/// Why the watchlist can't be used until the next start, in words for the owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchlistUnavailable(String);

impl fmt::Display for WatchlistUnavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why a change to the watchlist was not made. The list is as it was, in
/// memory and on disk.
#[derive(Debug)]
pub enum WatchlistError {
    Unavailable(WatchlistUnavailable),
    /// The file couldn't be written.
    Save(eyre::Report),
}

impl fmt::Display for WatchlistError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(why) => write!(f, "{why}"),
            Self::Save(e) => write!(f, "the watchlist couldn't be saved: {e:#}"),
        }
    }
}

impl std::error::Error for WatchlistError {}

/// The saved watchlist, shared by every request (`WebState::watchlist`).
pub struct Watchlist(Result<Ready, WatchlistUnavailable>);

struct Ready {
    path: PathBuf,
    /// Newest first. Replaced whole after each save; never held across an await.
    markets: std::sync::Mutex<Arc<[WatchedMarket]>>,
    /// One change at a time, so each is decided on the list the one before
    /// saved. Readers don't wait for it.
    saving: tokio::sync::Mutex<()>,
}

impl Watchlist {
    /// The watchlist saved at `path`, read now. No file is an empty list. A
    /// file that can't be used makes it unavailable ([`Self::problem`]): the
    /// file is then never written. Nothing is logged here: the caller that
    /// keeps the watchlist says what [`Self::problem`] gives.
    pub fn load(path: PathBuf) -> Arc<Self> {
        Arc::new(Self(match read_file(&path) {
            Ok(markets) => {
                Ok(Ready { path, markets: std::sync::Mutex::new(markets.into()), saving: tokio::sync::Mutex::new(()) })
            }
            Err(e) => Err(WatchlistUnavailable(format!("{e:#}"))),
        }))
    }

    /// A watchlist that can't be used, for `reason`: no file is read or written.
    pub fn unavailable(reason: String) -> Arc<Self> {
        Arc::new(Self(Err(WatchlistUnavailable(reason))))
    }

    /// Why the watchlist can't be used, if it can't.
    pub fn problem(&self) -> Option<&WatchlistUnavailable> {
        self.0.as_ref().err()
    }

    /// The watched markets, newest first: the one added last comes first.
    pub fn list(&self) -> Result<Arc<[WatchedMarket]>, &WatchlistUnavailable> {
        Ok(Arc::clone(&self.0.as_ref()?.markets.lock_or_recover()))
    }

    /// Whether the market is on the list.
    pub fn contains(&self, id: &ConditionId) -> Result<bool, &WatchlistUnavailable> {
        Ok(self.list()?.iter().any(|m| m.condition_id == *id))
    }

    /// How many markets are on the list.
    pub fn count(&self) -> Result<usize, &WatchlistUnavailable> {
        Ok(self.list()?.len())
    }

    /// Put `market` first on the list and save it. One already there stays
    /// as it is, and a full list takes no more. A failed save adds nothing.
    pub async fn add(self: &Arc<Self>, market: WatchedMarket) -> Result<AddOutcome, WatchlistError> {
        self.change(move |markets| {
            if markets.iter().any(|m| m.condition_id == market.condition_id) {
                return (None, AddOutcome::AlreadyThere);
            }
            if markets.len() >= MAX_MARKETS {
                return (None, AddOutcome::Full);
            }
            let mut next = Vec::with_capacity(markets.len() + 1);
            next.push(market);
            next.extend_from_slice(markets);
            (Some(next), AddOutcome::Added)
        })
        .await
    }

    /// Take the market off the list and save it: whether it was there. A
    /// failed save removes nothing.
    pub async fn remove(self: &Arc<Self>, id: &ConditionId) -> Result<bool, WatchlistError> {
        let id = id.clone();
        self.change(move |markets| {
            if !markets.iter().any(|m| m.condition_id == id) {
                return (None, false);
            }
            (Some(markets.iter().filter(|m| m.condition_id != id).cloned().collect()), true)
        })
        .await
    }

    /// Make the change `decide` picks for the current list: the list to
    /// save in its place, if any, and what to answer. It runs to the end
    /// even if the caller is dropped (a browser leaving mid-save), so disk
    /// and memory always agree.
    async fn change<T, F>(self: &Arc<Self>, decide: F) -> Result<T, WatchlistError>
    where
        T: Send + 'static,
        F: FnOnce(&[WatchedMarket]) -> (Option<Vec<WatchedMarket>>, T) + Send + 'static,
    {
        let list = Arc::clone(self);
        match tokio::spawn(async move { list.change_now(decide).await }).await {
            Ok(result) => result,
            Err(e) => Err(WatchlistError::Save(eyre!("the save didn't finish: {e}"))),
        }
    }

    async fn change_now<T, F>(&self, decide: F) -> Result<T, WatchlistError>
    where
        F: FnOnce(&[WatchedMarket]) -> (Option<Vec<WatchedMarket>>, T),
    {
        let ready = self.0.as_ref().map_err(|why| WatchlistError::Unavailable(why.clone()))?;
        let _saving = ready.saving.lock().await;
        let current = Arc::clone(&ready.markets.lock_or_recover());
        let (next, answer) = decide(&current);
        let Some(next) = next else { return Ok(answer) };
        let path = ready.path.clone();
        let saved = tokio::task::spawn_blocking(move || {
            crate::fsutil::write_private_atomic(&path, &encode(&next)?)?;
            Ok::<_, eyre::Report>(next)
        });
        let next = match saved.await {
            Ok(Ok(next)) => next,
            Ok(Err(e)) => return Err(WatchlistError::Save(e)),
            Err(e) => return Err(WatchlistError::Save(eyre!("the save didn't finish: {e}"))),
        };
        *ready.markets.lock_or_recover() = next.into();
        Ok(answer)
    }
}

/// The file's JSON for `markets`.
fn encode(markets: &[WatchedMarket]) -> eyre::Result<Vec<u8>> {
    #[derive(Serialize)]
    struct File<'a> {
        version: u32,
        markets: &'a [WatchedMarket],
    }
    let mut bytes = serde_json::to_vec_pretty(&File { version: FILE_VERSION, markets })?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// The file's `version`, whatever else it holds.
#[derive(Deserialize)]
struct Versioned {
    version: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(rename = "version")]
    _version: u32,
    markets: Vec<Entry>,
}

/// A market as the file holds it, before it is checked.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    condition_id: String,
    slug: String,
    question: String,
    image: Option<String>,
    outcomes: Vec<String>,
    added_at: DateTime<Utc>,
}

/// The markets saved at `path`, newest first; none when there is no file.
/// Anything this bot could not have written is an error naming the file.
/// What's wrong is named by its place, not echoed: the file may have been
/// edited by hand.
fn read_file(path: &Path) -> eyre::Result<Vec<WatchedMarket>> {
    // Not `read` alone: a dangling watchlist.json link would read as "no file".
    let size = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => bail!("can't read {}: {e}", path.display()),
        Ok(_) => fs::metadata(path).map_err(|e| eyre!("can't read {}: {e}", path.display()))?.len(),
    };
    if size > MAX_FILE_BYTES {
        bail!("{} is larger than a watchlist can be", path.display());
    }
    let raw = fs::read(path).map_err(|e| eyre!("can't read {}: {e}", path.display()))?;
    let not_ours = |e: serde_json::Error| {
        eyre!("{} is not a watchlist (line {}, column {})", path.display(), e.line(), e.column())
    };
    let Versioned { version } = serde_json::from_slice(&raw).map_err(not_ours)?;
    if version != FILE_VERSION {
        bail!("{} is version {version}, not one this bot reads", path.display());
    }
    let file: File = serde_json::from_slice(&raw).map_err(not_ours)?;
    if file.markets.len() > MAX_MARKETS {
        bail!("{} holds {} markets, more than the {MAX_MARKETS} a watchlist keeps", path.display(), file.markets.len());
    }
    let mut markets: Vec<WatchedMarket> = Vec::with_capacity(file.markets.len());
    for (i, entry) in file.markets.into_iter().enumerate() {
        let wrong = |what: &str| eyre!("{}: market {} {what}", path.display(), i + 1);
        let id = ConditionId::parse(&entry.condition_id).ok_or_else(|| wrong("has no valid condition id"))?;
        if markets.iter().any(|m| m.condition_id == id) {
            return Err(wrong("is listed twice"));
        }
        let market = WatchedMarket::new(
            id,
            &entry.slug,
            &entry.question,
            entry.image.as_deref(),
            &entry.outcomes,
            entry.added_at,
        )
        .ok_or_else(|| wrong("has no valid slug"))?;
        markets.push(market);
    }
    Ok(markets)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::TimeZone;
    use futures_util::FutureExt;
    use serde_json::json;

    use super::*;

    /// A folder removed when the test ends.
    struct Folder(PathBuf);

    impl Folder {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("pf-watchlist-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn file(&self) -> PathBuf {
            self.0.join("watchlist.json")
        }

        fn load(&self) -> Arc<Watchlist> {
            Watchlist::load(self.file())
        }

        fn names(&self) -> Vec<String> {
            let mut names: Vec<String> =
                fs::read_dir(&self.0).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            names.sort();
            names
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn id(n: usize) -> ConditionId {
        ConditionId::parse(&format!("0x{n:064x}")).unwrap()
    }

    fn at(minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 22, 10, minute, 0).unwrap()
    }

    fn outcomes() -> Vec<String> {
        vec!["Yes".to_string(), "No".to_string()]
    }

    fn market(n: usize) -> WatchedMarket {
        WatchedMarket::new(
            id(n),
            &format!("fixture-market-{n}"),
            &format!("Will fixture {n} happen?"),
            Some("https://cdn.example/fixture.png"),
            &outcomes(),
            at(u32::try_from(n % 60).unwrap()),
        )
        .unwrap()
    }

    /// Market `n` as the file holds it.
    fn entry(n: usize) -> serde_json::Value {
        json!({
            "condition_id": format!("0x{n:064x}"),
            "slug": format!("fixture-market-{n}"),
            "question": format!("Will fixture {n} happen?"),
            "image": "https://cdn.example/fixture.png",
            "outcomes": ["Yes", "No"],
            "added_at": "2026-12-22T10:00:00Z"
        })
    }

    fn file_of(markets: Vec<serde_json::Value>) -> String {
        json!({ "version": 1, "markets": markets }).to_string()
    }

    fn ids(list: &Watchlist) -> Vec<ConditionId> {
        list.list().unwrap().iter().map(|m| m.condition_id().clone()).collect()
    }

    #[test]
    fn a_condition_id_is_0x_and_64_hex_digits_lowercased() {
        let upper = format!("  0x{}  ", "AB".repeat(32));
        let parsed = ConditionId::parse(&upper).unwrap();
        assert_eq!(parsed.as_str(), format!("0x{}", "ab".repeat(32)));
        assert_eq!(parsed.to_string(), parsed.as_str());
        assert_eq!(ConditionId::parse(&format!("0X{}", "ab".repeat(32))), Some(parsed.clone()), "any case");
        assert_eq!(serde_json::to_string(&parsed).unwrap(), format!("\"0x{}\"", "ab".repeat(32)));
        let hex = "ab".repeat(32);
        for bad in [
            String::new(),
            "0x".to_string(),
            "0x123".to_string(),
            hex.clone(),
            format!("0x{}", &hex[1..]),
            format!("0x{hex}0"),
            format!("0x{}g", &hex[1..]),
            format!("0x{}é", &hex[2..]),
            format!("0x{hex} 0x{hex}"),
        ] {
            assert_eq!(ConditionId::parse(&bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_market_needs_a_slug_polymarket_could_have() {
        let new = |slug: &str| WatchedMarket::new(id(1), slug, "Q?", None, &outcomes(), at(0));
        assert_eq!(new("will-btc-hit-100k_2026").unwrap().slug(), "will-btc-hit-100k_2026");
        assert!(new(&"a".repeat(200)).is_some(), "the longest slug");
        for bad in ["", "a/b", "<script>", "with space", "é", &"a".repeat(201)] {
            assert!(new(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn a_market_keeps_a_bounded_snapshot() {
        let long_question = format!("  {}  ", "é".repeat(MAX_QUESTION_CHARS + 50));
        let many: Vec<String> =
            (0..MAX_OUTCOMES + 3).map(|i| format!(" {}{i} ", "ö".repeat(MAX_OUTCOME_CHARS))).collect();
        let m = WatchedMarket::new(id(7), "slug", &long_question, Some(" https://cdn.example/a.png "), &many, at(3))
            .unwrap();
        assert_eq!(m.condition_id(), &id(7));
        assert_eq!(m.question(), "é".repeat(MAX_QUESTION_CHARS), "trimmed, then cut by characters");
        assert_eq!(m.outcomes().len(), MAX_OUTCOMES);
        assert!(m.outcomes().iter().all(|o| *o == "ö".repeat(MAX_OUTCOME_CHARS)), "{:?}", m.outcomes());
        assert_eq!(m.image(), Some("https://cdn.example/a.png"));
        assert_eq!(m.added_at(), at(3));

        let short = WatchedMarket::new(id(7), "slug", "Q?", None, &[], at(0)).unwrap();
        assert_eq!((short.question(), short.image(), short.outcomes().len()), ("Q?", None, 0));
        let longest = format!("https://cdn.example/{}", "a".repeat(MAX_IMAGE_LEN - 20));
        let image = |url: &str| WatchedMarket::new(id(7), "slug", "Q?", Some(url), &[], at(0)).unwrap().image;
        assert_eq!(image(&longest), Some(longest.clone()));
        for left_out in ["", "http://cdn.example/a.png", "javascript:alert(1)", "/assets/a.png", &format!("{longest}a")]
        {
            assert_eq!(image(left_out), None, "{left_out:?}");
        }
    }

    #[tokio::test]
    async fn markets_are_listed_newest_first_and_counted() {
        let dir = Folder::new();
        let list = dir.load();
        assert_eq!((list.count(), list.contains(&id(1))), (Ok(0), Ok(false)));
        for n in [1, 2, 3] {
            assert_eq!(list.add(market(n)).await.unwrap(), AddOutcome::Added);
        }
        assert_eq!(ids(&list), [id(3), id(2), id(1)]);
        assert_eq!(list.count(), Ok(3));
        assert_eq!((list.contains(&id(2)), list.contains(&id(4))), (Ok(true), Ok(false)));
        assert_eq!(list.list().unwrap()[0], market(3), "the whole snapshot is kept");
    }

    #[tokio::test]
    async fn a_market_added_twice_stays_as_it_was() {
        let dir = Folder::new();
        let list = dir.load();
        list.add(market(1)).await.unwrap();
        list.add(market(2)).await.unwrap();
        let saved = fs::read(dir.file()).unwrap();
        let again = WatchedMarket::new(id(1), "another-slug", "Another question?", None, &[], at(59)).unwrap();
        assert_eq!(list.add(again).await.unwrap(), AddOutcome::AlreadyThere);
        assert_eq!(ids(&list), [id(2), id(1)], "it keeps its place");
        assert_eq!(list.list().unwrap()[1], market(1), "and its snapshot");
        assert_eq!(fs::read(dir.file()).unwrap(), saved, "nothing was written");
    }

    #[tokio::test]
    async fn a_full_list_takes_no_more_until_one_is_removed() {
        let dir = Folder::new();
        fs::write(dir.file(), file_of((0..MAX_MARKETS).map(entry).collect())).unwrap();
        let list = dir.load();
        assert_eq!(list.count(), Ok(MAX_MARKETS));
        let saved = fs::read(dir.file()).unwrap();
        assert_eq!(list.add(market(MAX_MARKETS)).await.unwrap(), AddOutcome::Full);
        assert_eq!(
            list.add(market(5)).await.unwrap(),
            AddOutcome::AlreadyThere,
            "one on the list says so, full or not"
        );
        assert_eq!((list.count(), list.contains(&id(MAX_MARKETS))), (Ok(MAX_MARKETS), Ok(false)));
        assert_eq!(fs::read(dir.file()).unwrap(), saved, "nothing was written");

        assert!(list.remove(&id(0)).await.unwrap());
        assert_eq!(list.add(market(MAX_MARKETS)).await.unwrap(), AddOutcome::Added);
        assert_eq!(list.count(), Ok(MAX_MARKETS));
        assert_eq!(dir.load().count(), Ok(MAX_MARKETS), "and a list that long is read back");
    }

    #[tokio::test]
    async fn removing_takes_the_market_off_and_says_whether_it_was_there() {
        let dir = Folder::new();
        let list = dir.load();
        assert!(!list.remove(&id(1)).await.unwrap(), "an empty list");
        assert!(dir.names().is_empty(), "removing nothing writes nothing");
        for n in [1, 2, 3] {
            list.add(market(n)).await.unwrap();
        }
        assert!(list.remove(&id(2)).await.unwrap());
        assert_eq!(ids(&list), [id(3), id(1)], "the others keep their order");
        assert_eq!((list.contains(&id(2)), list.count()), (Ok(false), Ok(2)));
        let saved = fs::read(dir.file()).unwrap();
        assert!(!list.remove(&id(2)).await.unwrap(), "already gone");
        assert_eq!(fs::read(dir.file()).unwrap(), saved);
        assert_eq!(ids(&dir.load()), [id(3), id(1)], "the removal was saved");
    }

    #[tokio::test]
    async fn the_list_is_read_back_as_it_was_saved() {
        let dir = Folder::new();
        let list = dir.load();
        let plain = WatchedMarket::new(id(9), "no-image", "Ünïcödé \"quoted\" <b>?", None, &[], at(9)).unwrap();
        list.add(market(1)).await.unwrap();
        list.add(plain.clone()).await.unwrap();
        list.add(market(3)).await.unwrap();
        let again = dir.load();
        assert_eq!(again.problem(), None);
        assert_eq!(*again.list().unwrap(), [market(3), plain, market(1)]);
        assert_eq!(dir.names(), ["watchlist.json"], "no temp file is left");

        let saved: serde_json::Value = serde_json::from_slice(&fs::read(dir.file()).unwrap()).unwrap();
        assert_eq!(saved["version"], 1);
        let first = json!({
            "condition_id": format!("0x{:064x}", 3),
            "slug": "fixture-market-3",
            "question": "Will fixture 3 happen?",
            "image": "https://cdn.example/fixture.png",
            "outcomes": ["Yes", "No"],
            "added_at": "2026-12-22T10:03:00Z"
        });
        assert_eq!(saved["markets"][0], first, "the format on disk");
        assert_eq!(saved["markets"][1]["image"], serde_json::Value::Null);
    }

    /// The longest file this bot can write is one it reads back: a full
    /// list at every cap, every character one JSON escapes at its longest.
    #[test]
    fn the_largest_list_this_bot_writes_is_read_back() {
        let dir = Folder::new();
        let ctl = |n: usize| "\u{1}".repeat(n);
        let markets: Vec<WatchedMarket> = (0..MAX_MARKETS)
            .map(|n| {
                let image = format!("https://{}", ctl(MAX_IMAGE_LEN - 8));
                let outcomes = vec![ctl(MAX_OUTCOME_CHARS); MAX_OUTCOMES];
                WatchedMarket::new(
                    id(n),
                    &"a".repeat(200),
                    &ctl(MAX_QUESTION_CHARS),
                    Some(&image),
                    &outcomes,
                    Utc::now(),
                )
                .unwrap()
            })
            .collect();
        assert_eq!(markets[0].question().chars().count(), MAX_QUESTION_CHARS);
        assert_eq!(markets[0].image().map(str::len), Some(MAX_IMAGE_LEN));
        let bytes = encode(&markets).unwrap();
        assert!(bytes.len() > 2 * 1024 * 1024, "{} bytes: the worst case is what is tested", bytes.len());
        fs::write(dir.file(), bytes).unwrap();
        let list = dir.load();
        assert_eq!(list.problem(), None);
        assert_eq!(*list.list().unwrap(), markets[..]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = Folder::new();
        dir.load().add(market(1)).await.unwrap();
        assert_eq!(fs::metadata(dir.file()).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[tokio::test]
    async fn no_file_is_an_empty_list_that_works() {
        let dir = Folder::new();
        let list = dir.load();
        assert_eq!(list.problem(), None);
        assert!(list.list().unwrap().is_empty());
        assert!(dir.names().is_empty(), "reading creates nothing");
        assert_eq!(list.add(market(1)).await.unwrap(), AddOutcome::Added);
        assert_eq!(dir.names(), ["watchlist.json"]);
    }

    /// A file's ids are read lowercased and its texts cut, like a market added now.
    #[test]
    fn a_file_is_read_with_ids_lowercased_and_texts_cut() {
        let dir = Folder::new();
        let mut loud = entry(1);
        loud["condition_id"] = json!(format!(" 0x{} ", "AB".repeat(32)));
        loud["question"] = json!("q".repeat(MAX_QUESTION_CHARS + 1));
        loud["image"] = json!("http://not-https.example/a.png");
        let mut bare = entry(2);
        bare.as_object_mut().unwrap().remove("image");
        fs::write(dir.file(), file_of(vec![loud, bare])).unwrap();
        let list = dir.load();
        let markets = list.list().unwrap();
        assert_eq!(markets[0].condition_id().as_str(), format!("0x{}", "ab".repeat(32)));
        assert_eq!(markets[0].question().len(), MAX_QUESTION_CHARS);
        assert_eq!((markets[0].image(), markets[1].image()), (None, None));
        assert_eq!(markets[1], WatchedMarket { image: None, added_at: at(0), ..market(2) });
    }

    /// Every file this bot could not have written makes the watchlist
    /// unavailable to readers and writers, and is left byte for byte.
    #[tokio::test]
    async fn a_file_that_cannot_be_used_is_unavailable_and_never_written_over() {
        let with = |key: &str, value: serde_json::Value| {
            let mut e = entry(2);
            e[key] = value;
            file_of(vec![entry(1), e])
        };
        let cases: Vec<(&str, String, &str)> = vec![
            ("not JSON", "{\"version\": 1, \"markets\": [".to_string(), "is not a watchlist (line 1, column "),
            ("empty", String::new(), "is not a watchlist"),
            ("a list, as zone.json is", json!([format!("0x{:064x}", 1)]).to_string(), "is not a watchlist"),
            ("no version", json!({ "markets": [] }).to_string(), "is not a watchlist"),
            (
                "a later version",
                json!({ "version": 2, "markets": [] }).to_string(),
                "is version 2, not one this bot reads",
            ),
            ("version 0", json!({ "version": 0, "markets": [] }).to_string(), "is version 0"),
            ("no markets", json!({ "version": 1 }).to_string(), "is not a watchlist"),
            (
                "an unknown field",
                json!({ "version": 1, "markets": [], "alerts": [] }).to_string(),
                "is not a watchlist",
            ),
            ("an unknown market field", with("note", json!("x")), "is not a watchlist"),
            ("a bad id", with("condition_id", json!("0x123")), "market 2 has no valid condition id"),
            ("a bad slug", with("slug", json!("../etc/passwd")), "market 2 has no valid slug"),
            ("a bad time", with("added_at", json!("yesterday")), "is not a watchlist"),
            ("one market twice", with("condition_id", json!(format!("0x{:064X}", 1))), "market 2 is listed twice"),
            (
                "too many",
                file_of((0..=MAX_MARKETS).map(entry).collect()),
                "holds 201 markets, more than the 200 a watchlist keeps",
            ),
            (
                "too large",
                format!("{}{}", file_of(vec![entry(1)]), " ".repeat(usize::try_from(MAX_FILE_BYTES).unwrap())),
                "is larger than a watchlist can be",
            ),
        ];
        for (name, content, why) in cases {
            let dir = Folder::new();
            fs::write(dir.file(), &content).unwrap();
            let list = dir.load();
            let problem = list.problem().unwrap_or_else(|| panic!("{name}: loaded")).to_string();
            assert!(problem.contains(why), "{name}: {problem}");
            assert!(problem.contains(&dir.file().display().to_string()), "{name}: names the file: {problem}");
            assert!(!problem.contains("etc/passwd") && !problem.contains("0x123"), "{name}: echoes nothing: {problem}");
            assert!(list.list().is_err() && list.count().is_err() && list.contains(&id(1)).is_err(), "{name}");
            assert!(matches!(list.add(market(3)).await, Err(WatchlistError::Unavailable(_))), "{name}");
            assert!(matches!(list.remove(&id(1)).await, Err(WatchlistError::Unavailable(_))), "{name}");
            assert_eq!(fs::read_to_string(dir.file()).unwrap(), content, "{name}: left as it was");
            assert_eq!(dir.names(), ["watchlist.json"], "{name}");
        }
    }

    #[tokio::test]
    async fn a_file_that_cannot_be_read_is_unavailable() {
        // A folder where the file should be.
        let dir = Folder::new();
        fs::create_dir(dir.file()).unwrap();
        let list = dir.load();
        assert!(list.problem().unwrap().to_string().contains("can't read"), "{:?}", list.problem());
        assert!(matches!(list.add(market(1)).await, Err(WatchlistError::Unavailable(_))));
        assert!(dir.file().is_dir(), "left as it was");

        // A link to nothing is not "no file": a save would replace the link.
        #[cfg(unix)]
        {
            let dir = Folder::new();
            std::os::unix::fs::symlink(dir.0.join("gone.json"), dir.file()).unwrap();
            let list = dir.load();
            assert!(list.problem().unwrap().to_string().contains("can't read"), "{:?}", list.problem());
            assert!(matches!(list.add(market(1)).await, Err(WatchlistError::Unavailable(_))));
            assert!(fs::symlink_metadata(dir.file()).unwrap().file_type().is_symlink());
        }
    }

    #[tokio::test]
    async fn a_watchlist_made_unavailable_reads_and_writes_nothing() {
        let list = Watchlist::unavailable("the watchlist file is the markets file".to_string());
        assert_eq!(list.problem().unwrap().to_string(), "the watchlist file is the markets file");
        assert!(list.list().is_err() && list.count().is_err() && list.contains(&id(1)).is_err());
        let refused = list.add(market(1)).await.unwrap_err();
        assert_eq!(refused.to_string(), "the watchlist file is the markets file");
        assert!(matches!(list.remove(&id(1)).await, Err(WatchlistError::Unavailable(_))));
    }

    #[tokio::test]
    async fn a_failed_save_leaves_the_list_as_it_was() {
        // The folder is gone when the first market is added.
        let dir = Folder::new();
        let list = Watchlist::load(dir.0.join("missing").join("watchlist.json"));
        assert_eq!(list.problem(), None);
        let failed = list.add(market(1)).await.unwrap_err();
        assert!(matches!(failed, WatchlistError::Save(_)), "{failed:?}");
        assert!(failed.to_string().starts_with("the watchlist couldn't be saved: "), "{failed}");
        assert_eq!((list.count(), list.contains(&id(1))), (Ok(0), Ok(false)));

        // The folder goes away with two markets on the list.
        let list = dir.load();
        list.add(market(1)).await.unwrap();
        list.add(market(2)).await.unwrap();
        fs::remove_dir_all(&dir.0).unwrap();
        assert!(matches!(list.remove(&id(1)).await, Err(WatchlistError::Save(_))));
        assert!(matches!(list.add(market(3)).await, Err(WatchlistError::Save(_))));
        assert_eq!(ids(&list), [id(2), id(1)]);

        // Saving works again: the next change is made on the list as it was.
        fs::create_dir_all(&dir.0).unwrap();
        assert_eq!(list.add(market(3)).await.unwrap(), AddOutcome::Added);
        assert_eq!(ids(&dir.load()), [id(3), id(2), id(1)]);
    }

    /// A change whose caller is dropped mid-save (the browser left) still
    /// completes: memory and disk agree.
    #[tokio::test]
    async fn a_change_dropped_mid_save_still_completes() {
        let dir = Folder::new();
        let list = dir.load();
        assert!(list.add(market(1)).now_or_never().is_none(), "dropped before the save ends");
        tokio::time::timeout(Duration::from_secs(5), async {
            while list.count() != Ok(1) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(ids(&dir.load()), [id(1)]);
    }

    /// Changes at once are made one after the other: none is lost, and a
    /// market added by many requests is added once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn changes_at_once_are_all_kept() {
        let dir = Folder::new();
        let list = dir.load();
        list.add(market(100)).await.unwrap();
        let adds = (0..20).map(|n| list.add(market(n % 10)));
        let first = id(100);
        let (added, removed) = tokio::join!(futures_util::future::join_all(adds), list.remove(&first));
        assert!(removed.unwrap());
        let added: Vec<AddOutcome> = added.into_iter().map(Result::unwrap).collect();
        assert_eq!(added.iter().filter(|a| **a == AddOutcome::Added).count(), 10, "{added:?}");
        assert_eq!(added.iter().filter(|a| **a == AddOutcome::AlreadyThere).count(), 10, "{added:?}");
        assert_eq!(list.count(), Ok(10));
        let mut on_disk = ids(&dir.load());
        assert_eq!(on_disk, ids(&list), "disk and memory agree");
        on_disk.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        assert_eq!(on_disk, (0..10).map(id).collect::<Vec<_>>());
    }
}

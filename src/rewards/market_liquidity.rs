//! Market liquidity for Find Markets. The reward-market listing has none, so
//! it comes from Gamma's `/markets`: at most [`BATCH`] condition ids per call
//! (a longer URL is refused with 414), with `limit` set to the batch (Gamma's
//! default of 20 cuts a batch short without saying so), and the answer joined
//! back by condition id (Gamma doesn't keep the request's order). Each
//! market's answer is cached for a few minutes.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use eyre::Result;
use futures_util::stream::{self, StreamExt};
use polymarket_client_sdk_v2::gamma::types::request::MarketsRequest;
use polymarket_client_sdk_v2::types::B256;
use rust_decimal::Decimal;

use super::gamma_resolve::{bounded, GAMMA};
use crate::cache::TtlCache;

/// What Gamma says about one market's liquidity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Liquidity {
    /// Gamma's `liquidityNum`, in USDC.
    Known(Decimal),
    /// Gamma has no such market (some reward markets are missing there), or no
    /// liquidity figure for it.
    Unknown,
}

/// A cached answer and when Gamma gave it.
#[derive(Clone, Copy, Debug)]
struct Answer {
    liquidity: Liquidity,
    fetched: Instant,
}

impl Answer {
    fn now(liquidity: Liquidity) -> Self {
        Self { liquidity, fetched: Instant::now() }
    }
}

/// Condition ids per Gamma call.
pub const BATCH: usize = 100;
/// Gamma calls one lookup has in flight at once.
const IN_FLIGHT: usize = 4;
const TTL: Duration = Duration::from_secs(180);
/// How old a cached answer may be and still stand in for a failed Gamma call:
/// a few TTLs, like the cache's own limit on what is worth showing. Past
/// that, the lookup fails rather than filter on old figures.
const STALE_LIMIT: Duration = TTL.saturating_mul(4);
/// Room for every reward market (about 11,000) with some to spare.
const CAPACITY: usize = 16_384;

static CACHE: LazyLock<TtlCache<Answer>> = LazyLock::new(|| TtlCache::with_capacity(TTL, CAPACITY));

/// Liquidity of each market in `condition_ids`, keyed by the id in lowercase.
/// Fresh cached answers are used as they are; the rest go to Gamma. Text that
/// isn't a condition id is `Unknown` without asking. A failed Gamma call falls
/// back to stale cached answers up to [`STALE_LIMIT`] old for its markets;
/// without one, it's an error.
pub async fn lookup(condition_ids: &[String]) -> Result<HashMap<String, Liquidity>> {
    lookup_in(&CACHE, STALE_LIMIT, condition_ids, fetch_batch).await
}

async fn lookup_in<F, Fut>(
    cache: &TtlCache<Answer>,
    stale_limit: Duration,
    condition_ids: &[String],
    fetch: F,
) -> Result<HashMap<String, Liquidity>>
where
    F: Fn(Vec<B256>) -> Fut,
    Fut: Future<Output = Result<Vec<(B256, Option<Decimal>)>>>,
{
    let mut found = HashMap::new();
    let mut stale = HashMap::new();
    let mut misses: Vec<(B256, String)> = Vec::new();
    let mut seen = HashSet::new();
    for raw in condition_ids {
        let key = raw.to_ascii_lowercase();
        if !seen.insert(key.clone()) {
            continue;
        }
        match (cache.peek(&key), key.parse::<B256>()) {
            (Some((v, true)), _) => {
                found.insert(key, v.liquidity);
            }
            (_, Err(_)) => {
                found.insert(key, Liquidity::Unknown);
            }
            (cached, Ok(id)) => {
                if let Some((v, _)) = cached {
                    stale.insert(key.clone(), v);
                }
                misses.push((id, key));
            }
        }
    }
    let batches: Vec<Vec<(B256, String)>> = misses.chunks(BATCH).map(<[_]>::to_vec).collect();
    let answers: Vec<_> = stream::iter(batches)
        .map(|batch| {
            let call = fetch(batch.iter().map(|(id, _)| *id).collect());
            async move { (batch, call.await) }
        })
        .buffer_unordered(IN_FLIGHT)
        .collect()
        .await;
    let mut failure = None;
    for (batch, answer) in answers {
        match answer {
            Ok(markets) => {
                let by_id: HashMap<B256, Decimal> =
                    markets.into_iter().filter_map(|(id, liq)| liq.map(|l| (id, l))).collect();
                for (id, key) in batch {
                    let v = by_id.get(&id).map_or(Liquidity::Unknown, |l| Liquidity::Known(*l));
                    cache.put(&key, Answer::now(v));
                    found.insert(key, v);
                }
            }
            Err(e) => {
                // Aged as of now, when the call has failed, not when it went out.
                let fallback: Option<Vec<(String, Liquidity)>> = batch
                    .into_iter()
                    .map(|(_, key)| {
                        let usable = stale.get(&key).filter(|v| v.fetched.elapsed() < stale_limit);
                        usable.map(|v| (key.clone(), v.liquidity))
                    })
                    .collect();
                match fallback {
                    Some(fallback) => found.extend(fallback),
                    None => {
                        failure.get_or_insert(e);
                    }
                }
            }
        }
    }
    match failure {
        Some(e) => Err(e),
        None => Ok(found),
    }
}

/// The Gamma request for one batch: every id, and a `limit` that fits them all.
fn batch_request(ids: Vec<B256>) -> Result<MarketsRequest> {
    let limit = i32::try_from(ids.len())?;
    Ok(MarketsRequest::builder().condition_ids(ids).limit(limit).build())
}

async fn fetch_batch(ids: Vec<B256>) -> Result<Vec<(B256, Option<Decimal>)>> {
    let request = batch_request(ids)?;
    let markets = bounded("Gamma liquidity lookup", GAMMA.markets(&request)).await?;
    Ok(markets.into_iter().filter_map(|m| m.condition_id.map(|id| (id, m.liquidity_num))).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use std::sync::Mutex;

    /// Condition id `n`, in uppercase hex.
    fn cid(n: u32) -> String {
        format!("0x{n:064X}")
    }

    fn cache() -> TtlCache<Answer> {
        TtlCache::new(TTL)
    }

    fn id(s: &str) -> B256 {
        s.parse().unwrap()
    }

    #[tokio::test]
    async fn joins_gammas_answer_by_condition_id_whatever_the_case_or_order() {
        let (a, b, c) = (cid(1), cid(2), cid(3));
        let cache = cache();
        let asked = Mutex::new(Vec::new());
        let found = lookup_in(&cache, STALE_LIMIT, &[a.clone(), b.clone(), c.clone()], |ids: Vec<B256>| {
            asked.lock().unwrap().push(ids);
            // Out of order, and `c` is missing: Gamma doesn't know it.
            let answer = vec![(id(&b), Some(dec!(25000))), (id(&a), Some(dec!(1200.5)))];
            async move { Ok(answer) }
        })
        .await
        .unwrap();
        assert_eq!(found[&a.to_lowercase()], Liquidity::Known(dec!(1200.5)));
        assert_eq!(found[&b.to_lowercase()], Liquidity::Known(dec!(25000)));
        assert_eq!(found[&c.to_lowercase()], Liquidity::Unknown, "a market Gamma lacks is unknown, not zero");
        assert_eq!(asked.lock().unwrap().len(), 1);
        // Every answer, the unknown one too, is cached: the next lookup asks nobody.
        let again = lookup_in(&cache, STALE_LIMIT, &[a.to_lowercase(), c.clone()], |_| async {
            Err(eyre::eyre!("no call expected"))
        })
        .await
        .unwrap();
        assert_eq!(again[&a.to_lowercase()], Liquidity::Known(dec!(1200.5)));
        assert_eq!(again[&c.to_lowercase()], Liquidity::Unknown);
    }

    #[tokio::test]
    async fn asks_at_most_a_hundred_ids_per_call_once_each() {
        let mut ids: Vec<String> = (0..250).map(cid).collect();
        ids.push(ids[0].to_lowercase());
        let sizes = Mutex::new(Vec::new());
        let found = lookup_in(&cache(), STALE_LIMIT, &ids, |batch: Vec<B256>| {
            sizes.lock().unwrap().push(batch.len());
            async { Ok(Vec::new()) }
        })
        .await
        .unwrap();
        let mut sizes = sizes.into_inner().unwrap();
        sizes.sort_unstable();
        assert_eq!(sizes, vec![50, 100, 100], "repeats are asked once");
        assert_eq!(found.len(), 250);
    }

    #[test]
    fn each_call_sets_a_limit_that_fits_the_batch() {
        let ids: Vec<B256> = (0..100).map(|n| id(&cid(n))).collect();
        let request = batch_request(ids.clone()).unwrap();
        assert_eq!(request.limit, Some(100), "Gamma's default limit (20) would cut the batch short");
        assert_eq!(request.condition_ids, ids);
    }

    #[tokio::test]
    async fn text_that_is_not_a_condition_id_never_goes_to_gamma() {
        let found = lookup_in(&cache(), STALE_LIMIT, &["0x123".to_string(), "x&y=1".to_string()], |_| async {
            Err(eyre::eyre!("no call expected"))
        })
        .await
        .unwrap();
        assert_eq!(found["0x123"], Liquidity::Unknown);
        assert_eq!(found["x&y=1"], Liquidity::Unknown);
    }

    #[tokio::test]
    async fn a_failed_call_is_an_error_unless_every_market_has_a_stale_answer() {
        let (a, b) = (cid(1), cid(2));
        let down = |_: Vec<B256>| async { Err::<Vec<(B256, Option<Decimal>)>, _>(eyre::eyre!("gamma down")) };
        let err = lookup_in(&cache(), STALE_LIMIT, &[a.clone(), b.clone()], down).await.unwrap_err();
        assert!(err.to_string().contains("gamma down"), "{err}");

        // Stale answers for both: they stand in for the failed call.
        let cache = TtlCache::new(Duration::from_millis(5));
        cache.put(&a.to_lowercase(), Answer::now(Liquidity::Known(dec!(7))));
        cache.put(&b.to_lowercase(), Answer::now(Liquidity::Unknown));
        std::thread::sleep(Duration::from_millis(20));
        let found = lookup_in(&cache, STALE_LIMIT, &[a.clone(), b.clone()], down).await.unwrap();
        assert_eq!(found[&a.to_lowercase()], Liquidity::Known(dec!(7)));
        assert_eq!(found[&b.to_lowercase()], Liquidity::Unknown);
    }

    /// A stale answer stands in for a failed call only while it is younger
    /// than the stale limit: past that, the lookup fails, so the page says
    /// the liquidity filter was not applied instead of filtering on old
    /// figures. Ages are milliseconds: an `Instant` can't reach back past
    /// boot on Windows and macOS.
    #[tokio::test]
    async fn a_stale_answer_too_old_to_trust_does_not_stand_in_for_a_failed_call() {
        let (young, old) = (cid(1), cid(2));
        let down = |_: Vec<B256>| async { Err::<Vec<(B256, Option<Decimal>)>, _>(eyre::eyre!("gamma down")) };
        let limit = Duration::from_millis(200);
        let cache = TtlCache::new(Duration::from_millis(5));
        cache.put(&old.to_lowercase(), Answer::now(Liquidity::Known(dec!(50000))));
        std::thread::sleep(limit + Duration::from_millis(20));
        cache.put(&young.to_lowercase(), Answer::now(Liquidity::Known(dec!(7))));
        std::thread::sleep(Duration::from_millis(20));
        let err = lookup_in(&cache, limit, &[young.clone(), old.clone()], down).await.unwrap_err();
        assert!(err.to_string().contains("gamma down"), "{err}");
        let found = lookup_in(&cache, limit, std::slice::from_ref(&young), down).await.unwrap();
        assert_eq!(found[&young.to_lowercase()], Liquidity::Known(dec!(7)), "a young stale answer still stands in");
    }

    /// The age that counts is the age when the call has failed: an answer
    /// young enough when the call went out but too old when it failed does
    /// not stand in.
    #[tokio::test]
    async fn a_stale_answer_that_ages_out_during_a_slow_failed_call_does_not_stand_in() {
        let a = cid(1);
        let limit = Duration::from_millis(200);
        let cache = TtlCache::new(Duration::from_millis(5));
        cache.put(&a.to_lowercase(), Answer::now(Liquidity::Known(dec!(50000))));
        std::thread::sleep(Duration::from_millis(20));
        let slow_and_down = |_: Vec<B256>| async move {
            tokio::time::sleep(limit).await;
            Err::<Vec<(B256, Option<Decimal>)>, _>(eyre::eyre!("gamma down"))
        };
        let err = lookup_in(&cache, limit, std::slice::from_ref(&a), slow_and_down).await.unwrap_err();
        assert!(err.to_string().contains("gamma down"), "{err}");
    }
}

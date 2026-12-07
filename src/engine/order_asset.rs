//! Whether a market's orders carry a CTF token or a Polymarket V2 position.
//!
//! Polymarket runs two kinds of market side by side. A "v1" market trades CTF
//! tokens: their orders are signed for Exchange V2. A "v2" market trades
//! Polymarket V2 positions: their orders must be signed for Exchange V3, or
//! Polymarket refuses them ("signature does not match order hash"). The order
//! library signs for Exchange V3 only when told the id is a position, and
//! can't tell which it is. `GET /clob-markets/{condition_id}` says, in its
//! `v` field, which the library's own read of it drops: so it is read here.

use std::collections::HashMap;
use std::sync::Mutex;

use alloy::primitives::{B256, U256};
use eyre::{bail, eyre, Result};

use crate::sync_ext::LockExt as _;

/// How an error that a market's kind couldn't be learned starts, followed by
/// ": " and what came back ([`lookup_failure`]).
pub(crate) const LOOKUP_FAILED: &str = "couldn't tell whether the market takes token or position orders";

/// What came back, when `msg` says a market's kind couldn't be learned. Such
/// a failure says nothing about the order, and no order was sent: the placer
/// counts it as an outage (`placer::is_transient`), never as a rejection, and
/// doesn't look for an order that may have landed.
pub(crate) fn lookup_failure(msg: &str) -> Option<&str> {
    msg.strip_prefix(LOOKUP_FAILED).map(|rest| rest.strip_prefix(": ").unwrap_or(rest))
}

/// Most of a reply quoted in an error.
const QUOTE_MAX_CHARS: usize = 80;

/// Tokens kept in a [`Learned`]. Far more than the markets one bot farms;
/// past it the cache starts over, at the cost of one lookup per market again.
const MAX_KEPT: usize = 1024;

/// What a market's orders carry, by the market's version on the CLOB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OrderAsset {
    /// A "v1" market: a CTF token, signed for Exchange V2.
    Token,
    /// A "v2" market: a Polymarket V2 position, signed for Exchange V3.
    Position,
}

impl OrderAsset {
    /// The kind a `/clob-markets/{condition_id}` reply gives in `v`. None, or
    /// one we don't know, is an error naming what came back: never a guess,
    /// as an order signed for the wrong exchange is refused.
    pub(crate) fn from_market_info(body: &str) -> Result<Self> {
        use serde_json::Value;
        let info: Value =
            serde_json::from_str(body).map_err(|e| eyre!("unreadable market info ({e}): {}", quote(body)))?;
        let Value::Object(info) = info else {
            bail!("market info is not an object: {}", quote(body));
        };
        match info.get("v") {
            Some(Value::String(v)) if v == "v1" => Ok(Self::Token),
            Some(Value::String(v)) if v == "v2" => Ok(Self::Position),
            None | Some(Value::Null) => Err(eyre!("no market version (\"v\") in the market info: {}", quote(body))),
            Some(other) => Err(eyre!("unknown market version {}", quote(&other.to_string()))),
        }
    }
}

/// Reads the kind of the market `condition_id` from the CLOB at `host` (with
/// its trailing slash). The caller bounds it in time.
pub(crate) async fn read(http: &reqwest::Client, host: &str, condition_id: B256) -> Result<OrderAsset> {
    let reply = http.get(format!("{host}clob-markets/{condition_id}")).send().await?;
    let status = reply.status();
    let body = reply.text().await?;
    if !status.is_success() {
        bail!("market info for {condition_id} answered {status}: {}", quote(&body));
    }
    OrderAsset::from_market_info(&body)
}

/// The start of `body`, for an error message.
fn quote(body: &str) -> String {
    let mut quoted: String = body.trim().chars().take(QUOTE_MAX_CHARS).collect();
    if body.trim().chars().nth(QUOTE_MAX_CHARS).is_some() {
        quoted.push('…');
    }
    quoted
}

/// What was learned of each token's market (its condition id, or its kind),
/// for the life of the executor: a token's market and a market's version
/// don't change. A lookup that failed is not kept.
pub(crate) struct Learned<T>(Mutex<HashMap<U256, T>>);

impl<T> Default for Learned<T> {
    fn default() -> Self {
        Self(Mutex::new(HashMap::new()))
    }
}

impl<T: Copy> Learned<T> {
    pub(crate) fn get(&self, token: U256) -> Option<T> {
        self.0.lock_or_recover().get(&token).copied()
    }

    pub(crate) fn forget(&self, token: U256) {
        self.0.lock_or_recover().remove(&token);
    }

    /// Forget every token, as when the cache starts over.
    #[cfg(test)]
    pub(crate) fn forget_all(&self) {
        self.0.lock_or_recover().clear();
    }

    pub(crate) fn keep(&self, token: U256, learned: T) {
        let mut kept = self.0.lock_or_recover();
        if kept.len() >= MAX_KEPT && !kept.contains_key(&token) {
            kept.clear();
        }
        kept.insert(token, learned);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_market_version_names_the_order_asset() {
        let info = |v: &str| format!(r#"{{"c":"0xab","v":{v},"mts":0.01,"nr":true}}"#);
        assert_eq!(OrderAsset::from_market_info(&info(r#""v1""#)).unwrap(), OrderAsset::Token);
        assert_eq!(OrderAsset::from_market_info(&info(r#""v2""#)).unwrap(), OrderAsset::Position);
    }

    /// Anything but "v1" or "v2" is an error that says what came back.
    #[test]
    fn a_missing_or_unknown_version_is_an_error_naming_what_came_back() {
        let err = |body: &str| format!("{:#}", OrderAsset::from_market_info(body).unwrap_err());
        assert_eq!(err(r#"{"v":"v3"}"#), r#"unknown market version "v3""#);
        assert_eq!(err(r#"{"v":"V2"}"#), r#"unknown market version "V2""#);
        assert_eq!(err(r#"{"v":""}"#), r#"unknown market version """#);
        assert_eq!(err(r#"{"v":2}"#), "unknown market version 2");
        assert_eq!(err(r#"{"v":{"major":2}}"#), r#"unknown market version {"major":2}"#);
        assert_eq!(err(r#"{"c":"0xab"}"#), r#"no market version ("v") in the market info: {"c":"0xab"}"#);
        assert_eq!(err(r#"{"v":null}"#), r#"no market version ("v") in the market info: {"v":null}"#);
        for garbage in ["<html>busy</html>", "", "{\"v\":\"v2\""] {
            let e = err(garbage);
            assert!(e.starts_with("unreadable market info ("), "{e}");
            assert!(e.ends_with(&format!("): {garbage}")), "{e}");
        }
        for other in [r#"["v2"]"#, "null", r#""v2""#, "2"] {
            assert_eq!(err(other), format!("market info is not an object: {other}"));
        }
        let long = format!("<html>{}</html>", "x".repeat(500));
        let e = err(&long);
        assert!(e.ends_with(&format!("): <html>{}…", "x".repeat(QUOTE_MAX_CHARS - 6))), "{e}");
    }

    /// The placer reads a failed lookup as an outage (back off), never as a
    /// rejection (pause), and can tell what came back.
    #[test]
    fn a_failed_lookup_is_an_outage_to_the_placer() {
        let err = format!("{LOOKUP_FAILED}: unknown market version \"v3\"");
        assert!(crate::engine::placer::is_transient(&err));
        assert_eq!(lookup_failure(&err), Some("unknown market version \"v3\""));
        assert_eq!(lookup_failure("placing the order timed out after 15s"), None);
        assert_eq!(lookup_failure(&format!("order rejected: {LOOKUP_FAILED}")), None, "only at the start");
    }

    #[test]
    fn learned_kinds_are_kept_per_token_and_bounded() {
        let learned = Learned::default();
        assert_eq!(learned.get(U256::from(1)), None);
        learned.keep(U256::from(1), OrderAsset::Position);
        learned.keep(U256::from(2), OrderAsset::Token);
        assert_eq!(learned.get(U256::from(1)), Some(OrderAsset::Position));
        assert_eq!(learned.get(U256::from(2)), Some(OrderAsset::Token));

        for t in 3..=MAX_KEPT {
            learned.keep(U256::from(t), OrderAsset::Token);
        }
        assert_eq!(learned.0.lock_or_recover().len(), MAX_KEPT);
        learned.keep(U256::from(1), OrderAsset::Position);
        assert_eq!(learned.0.lock_or_recover().len(), MAX_KEPT, "one already kept: nothing dropped");
        learned.keep(U256::from(MAX_KEPT + 1), OrderAsset::Position);
        assert_eq!(learned.0.lock_or_recover().len(), 1, "full: starts over");
        assert_eq!(learned.get(U256::from(MAX_KEPT + 1)), Some(OrderAsset::Position));
    }

    #[test]
    fn a_forgotten_market_is_gone_for_that_token_only() {
        let markets = Learned::default();
        markets.keep(U256::from(1), B256::repeat_byte(0xab));
        markets.keep(U256::from(2), B256::repeat_byte(0xcd));
        markets.forget(U256::from(1));
        markets.forget(U256::from(3));
        assert_eq!(markets.get(U256::from(1)), None);
        assert_eq!(markets.get(U256::from(2)), Some(B256::repeat_byte(0xcd)));
    }
}

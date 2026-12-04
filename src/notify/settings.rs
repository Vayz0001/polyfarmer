use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use chrono::NaiveDate;
use eyre::{eyre, Result, WrapErr};
use serde::{Deserialize, Deserializer, Serialize};

use super::WebhookUrl;

const FILE: &str = "notify.json";

/// Owner-only settings and the last claimed UTC day for a rewards summary.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotifySettings {
    pub webhook: Option<WebhookUrl>,
    pub global: GlobalToggles,
    #[serde(deserialize_with = "lowercase_markets")]
    pub markets: BTreeMap<String, MarketToggles>,
    pub daily_summary_sent: Option<NaiveDate>,
}

/// Notifications that apply to the entire bot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GlobalToggles {
    pub connection: bool,
    pub engine: bool,
    pub daily_summary: bool,
}

impl Default for GlobalToggles {
    fn default() -> Self {
        Self { connection: false, engine: false, daily_summary: true }
    }
}

/// Notifications for one market. All types are opt-in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MarketToggles {
    pub fills: bool,
    pub pauses: bool,
    pub orders: bool,
    pub errors: bool,
}

impl NotifySettings {
    /// Read settings under `dir`. Only a missing file yields defaults.
    pub fn load(dir: &Path) -> Result<Self> {
        let path = dir.join(FILE);
        let data = match fs::read(&path) {
            Ok(data) => data,
            Err(err)
                if err.kind() == ErrorKind::NotFound
                    && fs::symlink_metadata(&path).is_err_and(|e| e.kind() == ErrorKind::NotFound) =>
            {
                return Ok(Self::default());
            }
            Err(err) => return Err(err).wrap_err_with(|| format!("read {}", path.display())),
        };
        if data.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
            return Err(eyre!("{} must contain a JSON object", path.display()));
        }
        // Serde type errors can echo input values from this secret-bearing file.
        serde_json::from_slice(&data).map_err(|err| {
            eyre!("parse {}: invalid settings at line {}, column {}", path.display(), err.line(), err.column())
        })
    }

    /// Atomically save all settings to an owner-only file under `dir`.
    pub fn save(&self, dir: &Path) -> Result<()> {
        let path = dir.join(FILE);
        let data = serde_json::to_vec_pretty(self).wrap_err_with(|| format!("serialize {}", path.display()))?;
        crate::fsutil::write_private_atomic(&path, &data)
    }

    /// Set all notifications for a market, using its lowercase condition ID.
    pub fn set_market(&mut self, condition_id: &str, toggles: MarketToggles) {
        self.markets.insert(condition_id.to_lowercase(), toggles);
    }

    /// Keep only the alerts of markets `farmed` names (lowercase ids).
    /// Returns whether any were forgotten.
    pub fn keep_markets(&mut self, farmed: &HashSet<String>) -> bool {
        let before = self.markets.len();
        self.markets.retain(|id, _| farmed.contains(id));
        self.markets.len() != before
    }

    /// Set a market's alerts, omitting all-off entries. Returns whether the map changed.
    pub fn put_market(&mut self, condition_id: &str, toggles: MarketToggles) -> bool {
        let id = condition_id.to_lowercase();
        if toggles == MarketToggles::default() {
            self.markets.remove(&id).is_some()
        } else {
            self.markets.insert(id, toggles) != Some(toggles)
        }
    }
}

fn lowercase_markets<'de, D: Deserializer<'de>>(deserializer: D) -> Result<BTreeMap<String, MarketToggles>, D::Error> {
    let markets = BTreeMap::<String, MarketToggles>::deserialize(deserializer)?;
    Ok(markets.into_iter().map(|(id, toggles)| (id.to_lowercase(), toggles)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("polyfarmer-notify-{}", uuid::Uuid::new_v4()));
            crate::fsutil::create_private_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn missing_settings_default_to_daily_summary_only() {
        let dir = TempDir::new();
        let settings = NotifySettings::load(&dir.0).unwrap();
        assert_eq!(settings.global, GlobalToggles { connection: false, engine: false, daily_summary: true });
        assert!(settings.webhook.is_none());
        assert!(settings.markets.is_empty());
        assert!(settings.daily_summary_sent.is_none());
    }

    #[test]
    fn keep_markets_forgets_only_markets_not_farmed() {
        let mut settings = NotifySettings::default();
        let fills = MarketToggles { fills: true, ..MarketToggles::default() };
        settings.set_market("0xAAA", fills);
        settings.set_market("0xbbb", fills);
        let farmed: HashSet<String> = ["0xaaa".to_string()].into();
        assert!(settings.keep_markets(&farmed));
        assert_eq!(settings.markets, BTreeMap::from([("0xaaa".into(), fills)]));
        assert!(!settings.keep_markets(&farmed), "nothing left to forget");
        assert!(settings.keep_markets(&HashSet::new()), "no legs at all");
        assert!(settings.markets.is_empty());
    }

    #[test]
    fn put_market_sets_or_removes_only_when_the_entry_changes() {
        let mut settings = NotifySettings::default();
        let off = MarketToggles::default();
        let fills = MarketToggles { fills: true, ..off };
        let orders = MarketToggles { orders: true, ..off };
        assert!(!settings.put_market("0xABC", off));
        assert!(settings.put_market("0xABC", fills));
        assert_eq!(settings.markets, BTreeMap::from([("0xabc".into(), fills)]));
        assert!(!settings.put_market("0xabc", fills));
        assert!(settings.put_market("0xABC", orders));
        assert_eq!(settings.markets, BTreeMap::from([("0xabc".into(), orders)]));
        assert!(settings.put_market("0xABC", off));
        assert!(settings.markets.is_empty());
        assert!(!settings.put_market("0xabc", off));
    }

    #[test]
    fn settings_round_trip_and_keep_the_utc_summary_date() {
        let dir = TempDir::new();
        let url = "https://discord.com/api/webhooks/123456789/stub";
        let mut settings = NotifySettings {
            webhook: Some(url.parse().unwrap()),
            global: GlobalToggles { connection: true, engine: true, daily_summary: false },
            daily_summary_sent: NaiveDate::from_ymd_opt(2026, 12, 3),
            ..NotifySettings::default()
        };
        settings.set_market("0xABC", MarketToggles { fills: true, ..MarketToggles::default() });
        assert!(settings.markets.contains_key("0xabc"));
        settings.save(&dir.0).unwrap();
        let loaded = NotifySettings::load(&dir.0).unwrap();
        assert_eq!(loaded, settings);
        assert_eq!(loaded.daily_summary_sent.unwrap().to_string(), "2026-12-03");
        assert!(fs::read_to_string(dir.0.join(FILE)).unwrap().contains(url));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(dir.0.join(FILE)).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn settings_load_normalizes_markets_and_ignores_unknown_fields() {
        let dir = TempDir::new();
        let data = br#"{
            "global":{"connection":true,"unknown":true},
            "markets":{"0xABC":{"orders":true,"unknown":true}},
            "unknown":true
        }"#;
        crate::fsutil::write_private_atomic(&dir.0.join(FILE), data).unwrap();
        let settings = NotifySettings::load(&dir.0).unwrap();
        assert_eq!(settings.global, GlobalToggles { connection: true, engine: false, daily_summary: true });
        assert_eq!(settings.markets.len(), 1);
        assert_eq!(
            settings.markets["0xabc"],
            MarketToggles { fills: false, pauses: false, orders: true, errors: false }
        );
    }

    #[test]
    fn corrupt_settings_error_names_the_file_without_echoing_input() {
        let dir = TempDir::new();
        let path = dir.0.join(FILE);
        for data in ["{", "[]", r#"{"global":"fake-token-C7w9"}"#] {
            crate::fsutil::write_private_atomic(&path, data.as_bytes()).unwrap();
            let error = format!("{:#}", NotifySettings::load(&dir.0).unwrap_err());
            assert!(error.contains(&path.display().to_string()));
            assert!(!error.contains("fake-token-C7w9"));
        }
    }

    #[test]
    fn unreadable_settings_are_not_treated_as_missing() {
        let dir = TempDir::new();
        let path = dir.0.join(FILE);
        fs::create_dir(&path).unwrap();
        let error = NotifySettings::load(&dir.0).unwrap_err().to_string();
        assert!(error.contains(&path.display().to_string()));
    }
}

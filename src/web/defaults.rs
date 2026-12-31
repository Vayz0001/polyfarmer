//! Personal defaults for the new-order form: the size and safeguards it is
//! pre-filled with, kept in `defaults.json` in the data directory. Set in
//! Settings ("Defaults for new markets") or from the form itself ("Save as
//! my defaults"). They pre-fill the form, and Farms' Renew sets a leg's
//! expiry from the saved "New markets expire" default
//! (`markets::renew_market`, `markets::bulk_renew`). The engine itself never
//! reads them.

use std::path::{Path, PathBuf};

use askama::Template;
use axum::{
    extract::State,
    http::HeaderMap,
    response::{Html, IntoResponse, Redirect, Response},
    Form,
};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};
use tower_sessions::Session;

use super::auth::{csrf_token, verify_csrf};
use super::input::{self, MIN_ORDER_SIZE_USD};
use super::shell::render as render_tpl;
use super::state::WebState;
use crate::notify::MarketToggles;
use crate::types::{MAX_ORDER_SIZE_USD, MAX_VOLATILITY_CENTS};

const FILE: &str = "defaults.json";
/// A real defaults file is ~200 bytes; anything far bigger isn't ours.
const MAX_FILE_BYTES: u64 = 16 * 1024;
const PRESETS: [&str; 6] = ["1d", "3d", "7d", "30d", "never", "custom"];

/// The new-order form's starting values. `Default` is the built-in set.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FormDefaults {
    /// USD (split across both sides in Both sides mode, as in the form).
    pub order_size: Decimal,
    /// Depth ahead, USD; 0 = off.
    pub min_depth_usd: Decimal,
    /// Auto-pause, cents; `None` = off.
    pub auto_pause_cents: Option<Decimal>,
    /// One of `PRESETS`.
    pub expires: String,
    /// With `expires = "custom"`: a whole number of `expires_custom_unit`.
    pub expires_custom: Option<u32>,
    /// "h" or "d".
    pub expires_custom_unit: String,
    /// The Discord alerts Start farming ticks for a market with no legs yet.
    /// A file saved before these existed reads as all off.
    pub alerts: MarketToggles,
    /// Why the size box starts empty: a pasted size that couldn't be used.
    /// Never saved.
    #[serde(skip)]
    pub size_unusable: Option<String>,
}

impl Default for FormDefaults {
    fn default() -> Self {
        Self {
            order_size: dec!(100),
            min_depth_usd: dec!(500),
            auto_pause_cents: Some(dec!(5)),
            expires: "7d".into(),
            expires_custom: None,
            expires_custom_unit: "h".into(),
            alerts: MarketToggles::default(),
            size_unusable: None,
        }
    }
}

impl FormDefaults {
    /// Parse the form fields with the same rules as starting a market, plus
    /// the form inputs' own limits (a size in whole cents, auto-pause from
    /// 0.1¢), so a saved default can always be submitted as is.
    pub fn from_fields(f: &DefaultsForm) -> Result<Self, String> {
        let order_size =
            input::order_size_usd(&f.order_size).ok().filter(|s| s.round_dp(2) == *s).ok_or_else(|| {
                format!(
                    "Order size must be a dollar amount from ${MIN_ORDER_SIZE_USD} to ${MAX_ORDER_SIZE_USD}, in whole \
                     cents."
                )
            })?;
        let min_depth_usd = input::depth_usd(&f.min_depth_usd)?;
        let auto_pause_cents = input::volatility_cents(&f.max_volatility_cents)
            .ok()
            .map(|v| v.map(|v| (v * dec!(100)).normalize()))
            .filter(|c| c.is_none_or(|c| c >= dec!(0.1)))
            .ok_or_else(|| format!("Auto-pause must be from 0.1 to {MAX_VOLATILITY_CENTS} cents, or blank for off."))?;
        let expires = f.expires_in.trim().to_string();
        if !PRESETS.contains(&expires.as_str()) {
            return Err("Choose when new markets expire.".into());
        }
        let (expires_custom, expires_custom_unit) = if expires == "custom" {
            input::expiry_choice("custom", &f.expires_custom, &f.expires_custom_unit)?;
            let unit = if f.expires_custom_unit.trim() == "d" { "d" } else { "h" };
            (f.expires_custom.trim().parse::<u32>().ok(), unit.to_string())
        } else {
            (None, "h".to_string())
        };
        Ok(Self {
            order_size: order_size.normalize(),
            min_depth_usd: min_depth_usd.normalize(),
            auto_pause_cents,
            expires,
            expires_custom,
            expires_custom_unit,
            alerts: f.alerts().unwrap_or_default(),
            size_unusable: None,
        })
    }

    /// The same values as form fields (what `from_fields` reads back).
    pub(super) fn to_fields(&self) -> DefaultsForm {
        DefaultsForm {
            csrf: String::new(),
            order_size: self.size(),
            min_depth_usd: self.depth(),
            max_volatility_cents: self.auto_pause(),
            expires_in: self.expires.clone(),
            expires_custom: self.custom(),
            expires_custom_unit: self.expires_custom_unit.clone(),
            alerts_shown: Some(String::new()),
            alert_fills: self.alerts.fills,
            alert_pauses: self.alerts.pauses,
            alert_orders: self.alerts.orders,
            alert_errors: self.alerts.errors,
        }
    }

    // Template helpers: input values as text.
    /// Empty when a pasted size couldn't be used, so Start can't go at a
    /// size nobody chose.
    pub fn size(&self) -> String {
        match self.size_unusable {
            Some(_) => String::new(),
            None => self.order_size.normalize().to_string(),
        }
    }
    pub fn depth(&self) -> String {
        self.min_depth_usd.normalize().to_string()
    }
    pub fn auto_pause(&self) -> String {
        self.auto_pause_cents.map(|v| v.normalize().to_string()).unwrap_or_default()
    }
    pub fn custom(&self) -> String {
        self.expires_custom.map(|n| n.to_string()).unwrap_or_default()
    }
    #[cfg(test)]
    pub fn is_builtin(&self) -> bool {
        *self == Self::default()
    }
}

fn path(dir: &Path) -> PathBuf {
    dir.join(FILE)
}

/// The saved defaults, or the built-in ones when there is no file or it can't
/// be used (unreadable, too big, not ours, or a value the form would refuse).
pub fn load(dir: &Path) -> FormDefaults {
    let p = path(dir);
    if !saved(dir) {
        return FormDefaults::default();
    }
    let parsed = read_capped(&p)
        .and_then(|s| serde_json::from_str::<FormDefaults>(&s).map_err(|e| e.to_string()))
        // Round-trip through the form rules: only values the form accepts.
        .and_then(|d| FormDefaults::from_fields(&d.to_fields()));
    match parsed {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!("Ignoring {} ({e}); using the built-in order defaults", p.display());
            FormDefaults::default()
        }
    }
}

/// Whether there are saved defaults (a regular file; not a pipe or device).
pub fn saved(dir: &Path) -> bool {
    std::fs::metadata(path(dir)).is_ok_and(|m| m.is_file())
}

/// The file's text, refusing anything larger than `MAX_FILE_BYTES` (checked
/// while reading, not from metadata that could change in between).
fn read_capped(p: &Path) -> Result<String, String> {
    use std::io::Read;
    let mut s = String::new();
    std::fs::File::open(p)
        .and_then(|f| f.take(MAX_FILE_BYTES + 1).read_to_string(&mut s))
        .map_err(|e| e.to_string())?;
    if s.len() as u64 > MAX_FILE_BYTES {
        return Err("too large".into());
    }
    Ok(s)
}

fn save(dir: &Path, d: &FormDefaults) -> Result<(), String> {
    let data = serde_json::to_string_pretty(d).map_err(|e| e.to_string())? + "\n";
    crate::fsutil::write_private_atomic(&path(dir), data.as_bytes()).map_err(|e| e.to_string())
}

fn reset(dir: &Path) -> Result<(), String> {
    match std::fs::remove_file(path(dir)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// The defaults fields, from Settings or from the new-order form (whose other
/// fields are ignored). The custom-expiry inputs are disabled, so not sent,
/// unless Custom is chosen.
#[derive(Deserialize, Default)]
pub struct DefaultsForm {
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    order_size: String,
    #[serde(default)]
    min_depth_usd: String,
    #[serde(default)]
    max_volatility_cents: String,
    #[serde(default)]
    expires_in: String,
    #[serde(default)]
    expires_custom: String,
    #[serde(default)]
    expires_custom_unit: String,
    /// Sent along with the alert boxes. Start farming leaves both out when no
    /// webhook is set, and an unticked box isn't sent: only this tells "all
    /// off" from "not on the form".
    #[serde(default)]
    alerts_shown: Option<String>,
    #[serde(default)]
    alert_fills: bool,
    #[serde(default)]
    alert_pauses: bool,
    #[serde(default)]
    alert_orders: bool,
    #[serde(default)]
    alert_errors: bool,
}

impl DefaultsForm {
    /// The ticked alert boxes; `None` when the form didn't have them.
    fn alerts(&self) -> Option<MarketToggles> {
        self.alerts_shown.as_ref().map(|_| MarketToggles {
            fills: self.alert_fills,
            pauses: self.alert_pauses,
            orders: self.alert_orders,
            errors: self.alert_errors,
        })
    }
}

/// The defaults `f` saves. A form without the alert boxes keeps the saved
/// alerts rather than turning them off.
fn to_save(dir: &Path, f: &DefaultsForm) -> Result<FormDefaults, String> {
    let d = FormDefaults::from_fields(f)?;
    Ok(match f.alerts() {
        Some(_) => d,
        None => FormDefaults { alerts: load(dir).alerts, ..d },
    })
}

#[derive(Template)]
#[template(path = "_defaults_panel.html")]
pub struct DefaultsPanelTemplate {
    pub csrf_token: String,
    pub d: FormDefaults,
    /// A defaults file exists ("your values", Reset offered).
    pub d_saved: bool,
    pub d_notice: Option<String>,
    pub d_error: Option<String>,
}

#[derive(Template)]
#[template(source = "{% if ok %}{{ msg }}{% else %}<span class=\"err\">{{ msg }}</span>{% endif %}", ext = "html")]
struct SavedNote {
    ok: bool,
    msg: String,
}

fn is_htmx(headers: &HeaderMap) -> bool {
    headers.contains_key("HX-Request")
}

async fn panel(state: &WebState, session: &Session, notice: Option<String>, error: Option<String>) -> Html<String> {
    render_tpl(&DefaultsPanelTemplate {
        csrf_token: csrf_token(session).await,
        d: load(state.store.dir()),
        d_saved: saved(state.store.dir()),
        d_notice: notice,
        d_error: error,
    })
}

/// POST /setup/defaults — save from Settings.
pub async fn save_settings(
    State(state): State<WebState>,
    session: Session,
    headers: HeaderMap,
    Form(form): Form<DefaultsForm>,
) -> Response {
    if !is_htmx(&headers) {
        // The panel only posts with htmx (no full-page variant to render into).
        return Redirect::to("/setup").into_response();
    }
    if !verify_csrf(&session, &form.csrf).await {
        return panel(&state, &session, None, Some("Invalid session — reload the page.".into())).await.into_response();
    }
    let parsed = match to_save(state.store.dir(), &form) {
        Ok(d) => d,
        // Keep what was typed, so it can be fixed.
        Err(e) => return typed_panel(&state, &session, &form, e).await,
    };
    match save(state.store.dir(), &parsed) {
        Ok(()) => panel(&state, &session, Some("Saved. New markets start with these values.".into()), None)
            .await
            .into_response(),
        Err(e) => typed_panel(&state, &session, &form, format!("Couldn't save: {e}")).await,
    }
}

async fn typed_panel(state: &WebState, session: &Session, form: &DefaultsForm, error: String) -> Response {
    render_tpl(&DefaultsPanelTemplate {
        csrf_token: csrf_token(session).await,
        d: typed(form),
        d_saved: saved(state.store.dir()),
        d_notice: None,
        d_error: Some(error),
    })
    .into_response()
}

/// What was typed, for redisplay after an error (best effort).
fn typed(f: &DefaultsForm) -> FormDefaults {
    let base = FormDefaults::default();
    FormDefaults {
        order_size: input::order_size_usd(&f.order_size).unwrap_or(base.order_size),
        min_depth_usd: input::depth_usd(&f.min_depth_usd).unwrap_or(base.min_depth_usd),
        auto_pause_cents: input::volatility_cents(&f.max_volatility_cents)
            .map(|v| v.map(|v| (v * dec!(100)).normalize()))
            .unwrap_or(base.auto_pause_cents),
        expires: if PRESETS.contains(&f.expires_in.trim()) { f.expires_in.trim().into() } else { base.expires },
        expires_custom: f.expires_custom.trim().parse().ok(),
        expires_custom_unit: if f.expires_custom_unit.trim() == "d" { "d".into() } else { "h".into() },
        alerts: f.alerts().unwrap_or_default(),
        size_unusable: None,
    }
}

/// POST /setup/defaults/reset — back to the built-in values.
pub async fn reset_settings(
    State(state): State<WebState>,
    session: Session,
    headers: HeaderMap,
    Form(form): Form<DefaultsForm>,
) -> Response {
    if !is_htmx(&headers) {
        return Redirect::to("/setup").into_response();
    }
    if !verify_csrf(&session, &form.csrf).await {
        return panel(&state, &session, None, Some("Invalid session — reload the page.".into())).await.into_response();
    }
    match reset(state.store.dir()) {
        Ok(()) => panel(&state, &session, Some("Back to the built-in values.".into()), None).await.into_response(),
        Err(e) => panel(&state, &session, None, Some(format!("Couldn't reset: {e}"))).await.into_response(),
    }
}

/// POST /setup/defaults/from-order — "Save as my defaults" on the new-order
/// form: saves its size, safeguards and Discord alerts; answers with a
/// one-line note.
pub async fn save_from_order(
    State(state): State<WebState>,
    session: Session,
    Form(form): Form<DefaultsForm>,
) -> Response {
    let note = |ok: bool, msg: &str| render_tpl(&SavedNote { ok, msg: msg.into() }).into_response();
    if !verify_csrf(&session, &form.csrf).await {
        return note(false, "Invalid session — reload the page.");
    }
    match to_save(state.store.dir(), &form).and_then(|d| save(state.store.dir(), &d)) {
        Ok(()) => note(true, "Saved as your defaults for new markets."),
        Err(e) => note(false, &e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(size: &str, depth: &str, vol: &str, exp: &str, n: &str, unit: &str) -> DefaultsForm {
        DefaultsForm {
            csrf: String::new(),
            order_size: size.into(),
            min_depth_usd: depth.into(),
            max_volatility_cents: vol.into(),
            expires_in: exp.into(),
            expires_custom: n.into(),
            expires_custom_unit: unit.into(),
            ..DefaultsForm::default()
        }
    }

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("pf-defaults-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn built_in_values_match_the_old_form() {
        let d = FormDefaults::default();
        assert_eq!(
            (d.size(), d.depth(), d.auto_pause(), d.expires.as_str()),
            ("100".into(), "500".into(), "5".into(), "7d")
        );
        assert!(d.is_builtin());
    }

    #[test]
    fn fields_are_checked_like_the_new_order_form() {
        let ok = FormDefaults::from_fields(&form("250", "$1,000", "", "never", "", "")).unwrap();
        assert_eq!(
            (ok.size(), ok.depth(), ok.auto_pause(), ok.expires.as_str()),
            ("250".into(), "1000".into(), String::new(), "never")
        );
        let cents = FormDefaults::from_fields(&form("39.96", "500", "5", "7d", "", "")).unwrap();
        assert_eq!(cents.size(), "39.96", "a size typed as shares × price keeps its cents");
        let custom = FormDefaults::from_fields(&form("100", "0", "2.5", "custom", "12", "h")).unwrap();
        assert_eq!(
            (custom.auto_pause(), custom.custom(), custom.expires_custom_unit.as_str()),
            ("2.5".into(), "12".into(), "h")
        );
        for (bad, why) in [
            (form("0", "500", "5", "7d", "", ""), "size"),
            (form("37.555", "500", "5", "7d", "", ""), "size the input's step=0.01 refuses"),
            (form("0.005", "500", "5", "7d", "", ""), "size under the input's min=0.01"),
            (form("100", "500", "0.05", "7d", "", ""), "auto-pause under the input's min=0.1"),
            (form("100", "-1", "5", "7d", "", ""), "depth"),
            (form("100", "500", "500", "7d", "", ""), "auto-pause"),
            (form("100", "500", "5", "2w", "", ""), "preset"),
            (form("100", "500", "5", "custom", "", "h"), "custom amount"),
            (form("100", "500", "5", "custom", "99999", "d"), "custom range"),
        ] {
            assert!(FormDefaults::from_fields(&bad).is_err(), "{why} should be refused");
        }
    }

    /// Saved defaults take the same sizes as Start: whole cents from $0.01.
    #[test]
    fn a_size_under_a_dollar_can_be_saved() {
        let d = FormDefaults::from_fields(&form("0.05", "500", "5", "7d", "", "")).unwrap();
        assert_eq!(d.size(), "0.05");
        let html = DefaultsPanelTemplate { csrf_token: "t".into(), d, d_saved: true, d_notice: None, d_error: None }
            .render()
            .unwrap();
        let tag = html.split_once(r#"id="d-size""#).unwrap().0.rsplit_once('<').unwrap().1;
        assert!(tag.contains(r#"min="0.01""#), "{tag}");
    }

    /// A saved size is a total the user types, so whole cents, like the
    /// form's box; Start and Edit take finer sizes for legs.
    #[test]
    fn a_saved_size_is_whole_cents() {
        let refused = FormDefaults::from_fields(&form("5.005", "500", "5", "7d", "", "")).unwrap_err();
        assert_eq!(refused, "Order size must be a dollar amount from $0.01 to $1000000, in whole cents.");
        assert!(FormDefaults::from_fields(&form("0.009", "500", "5", "7d", "", "")).is_err());
    }

    /// Settings' auto-pause refusal states the range Settings takes, which
    /// starts higher than Start's.
    #[test]
    fn the_auto_pause_refusal_states_the_settings_range() {
        for vol in ["0.05", "0", "101", "x"] {
            assert_eq!(
                FormDefaults::from_fields(&form("100", "500", vol, "7d", "", "")).unwrap_err(),
                "Auto-pause must be from 0.1 to 100 cents, or blank for off.",
                "{vol}"
            );
        }
    }

    #[test]
    fn saved_defaults_round_trip_and_reset() {
        let dir = tmp();
        assert!(load(&dir).is_builtin(), "no file: built in");
        let d = FormDefaults::from_fields(&form("40", "250", "3", "custom", "2", "d")).unwrap();
        save(&dir, &d).unwrap();
        assert_eq!(load(&dir), d);
        assert!(saved(&dir));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path(&dir)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "private like the other data files");
        }
        reset(&dir).unwrap();
        assert!(load(&dir).is_builtin());
        reset(&dir).unwrap(); // nothing to remove is fine
    }

    fn with_alerts(mut f: DefaultsForm, ticked: &[&str]) -> DefaultsForm {
        f.alerts_shown = Some(String::new());
        f.alert_fills = ticked.contains(&"fills");
        f.alert_pauses = ticked.contains(&"pauses");
        f.alert_orders = ticked.contains(&"orders");
        f.alert_errors = ticked.contains(&"errors");
        f
    }

    const FILLS_ERRORS: MarketToggles = MarketToggles { fills: true, pauses: false, orders: false, errors: true };

    #[test]
    fn alerts_are_off_built_in_and_round_trip_when_saved() {
        assert_eq!(FormDefaults::default().alerts, MarketToggles::default());
        let dir = tmp();
        let d = FormDefaults::from_fields(&with_alerts(form("40", "250", "3", "7d", "", ""), &["fills", "errors"]))
            .unwrap();
        assert_eq!(d.alerts, FILLS_ERRORS);
        save(&dir, &d).unwrap();
        assert_eq!(load(&dir), d);
        assert_eq!(load(&dir).alerts, FILLS_ERRORS);
    }

    /// A defaults file saved before alerts existed keeps its values and has
    /// every alert off.
    #[test]
    fn an_old_defaults_file_without_alerts_loads_all_off() {
        let dir = tmp();
        let old = r#"{"order_size":"40","min_depth_usd":"250","auto_pause_cents":"3","expires":"3d","expires_custom":null,"expires_custom_unit":"h"}"#;
        std::fs::write(path(&dir), old).unwrap();
        let d = load(&dir);
        assert_eq!(
            (d.size(), d.depth(), d.auto_pause(), d.expires.as_str()),
            ("40".into(), "250".into(), "3".into(), "3d")
        );
        assert_eq!(d.alerts, MarketToggles::default());
    }

    /// Start farming leaves the alert boxes out without a webhook; saving
    /// its defaults then keeps the saved alerts instead of turning them off.
    #[test]
    fn saving_a_form_without_alert_boxes_keeps_the_saved_alerts() {
        let dir = tmp();
        let saved_d = FormDefaults { alerts: FILLS_ERRORS, ..FormDefaults::default() };
        save(&dir, &saved_d).unwrap();
        let without = to_save(&dir, &form("60", "500", "5", "7d", "", "")).unwrap();
        assert_eq!((without.size(), without.alerts), ("60".into(), FILLS_ERRORS));
        let none_ticked = to_save(&dir, &with_alerts(form("60", "500", "5", "7d", "", ""), &[])).unwrap();
        assert_eq!(none_ticked.alerts, MarketToggles::default(), "boxes shown and unticked: off");
        let pauses = to_save(&dir, &with_alerts(form("60", "500", "5", "7d", "", ""), &["pauses"])).unwrap();
        assert_eq!(pauses.alerts, MarketToggles { pauses: true, ..MarketToggles::default() });
    }

    #[test]
    fn the_settings_panel_shows_the_four_alert_boxes() {
        let panel = |alerts| {
            DefaultsPanelTemplate {
                csrf_token: "t".into(),
                d: FormDefaults { alerts, ..FormDefaults::default() },
                d_saved: true,
                d_notice: None,
                d_error: None,
            }
            .render()
            .unwrap()
        };
        let html = panel(FILLS_ERRORS);
        for (name, on) in [("fills", true), ("pauses", false), ("orders", false), ("errors", true)] {
            let tag = html.split_once(&format!(r#"name="alert_{name}""#)).unwrap().1.split_once('>').unwrap().0;
            assert_eq!(tag.contains("checked"), on, "{name}: {tag}");
        }
        assert!(html.contains(r#"name="alerts_shown""#), "{html}");
        assert!(!panel(MarketToggles::default()).contains("checked"));
        let typed_back = typed(&with_alerts(form("60", "500", "5", "7d", "", ""), &["orders"]));
        assert_eq!(
            typed_back.alerts,
            MarketToggles { orders: true, ..MarketToggles::default() },
            "kept after an error"
        );
    }

    #[test]
    fn a_bad_file_falls_back_to_built_in() {
        let dir = tmp();
        for junk in [
            "not json",
            r#"{"order_size": "-5"}"#,
            r#"{"expires": "forever"}"#,
            r#"{"auto_pause_cents": "1000"}"#,
            r#"{"expires": "custom"}"#,
        ] {
            std::fs::write(path(&dir), junk).unwrap();
            assert!(load(&dir).is_builtin(), "{junk}");
        }
        // Missing fields take the built-in value; the rest is kept.
        std::fs::write(path(&dir), r#"{"order_size": "250"}"#).unwrap();
        let d = load(&dir);
        assert_eq!((d.size(), d.depth()), ("250".into(), "500".into()));
        // Values the form's inputs would refuse: ignored.
        std::fs::write(path(&dir), r#"{"order_size": "37.555"}"#).unwrap();
        assert!(load(&dir).is_builtin());
        // Oversized: ignored.
        std::fs::write(path(&dir), " ".repeat(MAX_FILE_BYTES as usize + 1)).unwrap();
        assert!(load(&dir).is_builtin());
        // Not a regular file: ignored (and not read).
        std::fs::remove_file(path(&dir)).unwrap();
        std::fs::create_dir(path(&dir)).unwrap();
        assert!(!saved(&dir) && load(&dir).is_builtin());
    }
}

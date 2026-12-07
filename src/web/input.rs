//! Parsing and validation of every value that arrives from a form.
//!
//! Rule: input is untrusted and must be rejected with a message, never allowed to
//! reach arithmetic that can panic. Concretely this module guards against
//! * multibyte input where code assumed ASCII (`"7日"` would panic a byte slice),
//! * absurd magnitudes that overflow `chrono::Duration` / `Decimal` maths
//!   (`"99999999999999d"`, `"79228162514264337593543950335"`),
//! * unbounded strings that end up in caches and logs.
//!
//! Every numeric field has an explicit, documented bound.

use chrono::{DateTime, Duration, Utc};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

use crate::types::{
    MAX_DISTANCE_CENTS, MAX_MIN_DEPTH_USD, MAX_ORDER_SIZE_USD, MAX_PRICE_CENTS, MAX_VOLATILITY_CENTS, MIN_PRICE_CENTS,
};

/// Longest numeric string we will even try to parse.
const MAX_NUMBER_LEN: usize = 32;
/// Longest free-text search we keep (it becomes a cache key).
pub const MAX_SEARCH_LEN: usize = 200;
/// Longest pagination cursor accepted.
pub const MAX_CURSOR_LEN: usize = 512;
/// Longest market slug accepted.
pub const MAX_SLUG_LEN: usize = 200;
/// Expiry bounds, in seconds: at least 1 hour, at most 366 days.
const MIN_EXPIRY_SECS: i64 = 3_600;
const MAX_EXPIRY_SECS: i64 = 366 * 86_400;

/// Parse a plain decimal (no exponent), bounded in length.
fn decimal(s: &str) -> Option<Decimal> {
    let t = s.trim();
    if t.is_empty() || t.len() > MAX_NUMBER_LEN {
        return None;
    }
    t.parse::<Decimal>().ok()
}

/// A bid price in cents, returned in price units (18 → 0.18).
pub fn price_cents(s: &str) -> Result<Decimal, String> {
    match decimal(s) {
        Some(c) if (MIN_PRICE_CENTS..=MAX_PRICE_CENTS).contains(&c) => Ok(c / dec!(100)),
        _ => Err(format!("Enter a price between {MIN_PRICE_CENTS} and {MAX_PRICE_CENTS}¢.")),
    }
}

/// The smallest order size any form takes. Whether a market accepts an
/// order that small is decided by Start's and Edit's check against
/// Polymarket's minimum, not here.
pub const MIN_ORDER_SIZE_USD: Decimal = dec!(0.01);

/// An order size in USD, from [`MIN_ORDER_SIZE_USD`] to
/// [`MAX_ORDER_SIZE_USD`]. Not held to whole cents: Both sides splits a
/// total in half, so a $10.01 start makes $5.005 legs that Edit must keep.
pub fn order_size_usd(s: &str) -> Result<Decimal, String> {
    match decimal(s) {
        Some(v) if (MIN_ORDER_SIZE_USD..=MAX_ORDER_SIZE_USD).contains(&v) => Ok(v),
        _ => Err(format!("Order size must be a dollar amount from ${MIN_ORDER_SIZE_USD} to ${MAX_ORDER_SIZE_USD}.")),
    }
}

/// "Depth ahead of me" in USD — `MarketConfig::min_depth_between` is USDC
/// notional (the quoter compares Σ price·size). Blank = 0 (no requirement); `$`
/// and thousands separators are tolerated.
pub fn depth_usd(s: &str) -> Result<Decimal, String> {
    let t = s.trim().trim_start_matches('$').replace(',', "");
    if t.trim().is_empty() {
        return Ok(dec!(0));
    }
    match decimal(&t) {
        Some(v) if v >= dec!(0) && v <= MAX_MIN_DEPTH_USD => Ok(v),
        _ => Err(format!("Depth ahead must be a dollar amount from 0 to {MAX_MIN_DEPTH_USD}.")),
    }
}

/// Distance below the best bid, entered in cents, returned in price units.
pub fn distance_cents(s: &str) -> Result<Decimal, String> {
    match decimal(s) {
        Some(c) if distance_cents_in_range(c) => Ok(c / dec!(100)),
        _ => Err(distance_out_of_range()),
    }
}

/// A distance below the best bid in price units (computed, not typed), held
/// to the same limit and message as [`distance_cents`].
pub fn distance(d: Decimal) -> Result<Decimal, String> {
    match d.checked_mul(dec!(100)) {
        Some(c) if distance_cents_in_range(c) => Ok(d),
        _ => Err(distance_out_of_range()),
    }
}

/// `value` (price units) if it is a whole number of the market's `tick`s, else
/// "`what` must be in steps of <tick>¢ on this market." The engine rests a leg
/// at best bid − distance rounded down to the tick, so a distance between ticks
/// would quietly rest a tick further away than typed. A tick of 0 or below is
/// passed through: `MarketConfig::validate` refuses that leg with its own message.
pub fn on_tick(value: Decimal, tick: Decimal, what: &str) -> Result<Decimal, String> {
    match value.checked_rem(tick) {
        Some(r) if tick > dec!(0) && !r.is_zero() => {
            Err(format!("{what} must be in steps of {}¢ on this market.", (tick * dec!(100)).normalize()))
        }
        _ => Ok(value),
    }
}

fn distance_cents_in_range(c: Decimal) -> bool {
    c > dec!(0) && c <= MAX_DISTANCE_CENTS
}

fn distance_out_of_range() -> String {
    format!("Distance must be more than 0 and at most {MAX_DISTANCE_CENTS} cents.")
}

/// Optional auto-pause threshold in cents (blank = disabled), in price units.
pub fn volatility_cents(s: &str) -> Result<Option<Decimal>, String> {
    if s.trim().is_empty() {
        return Ok(None);
    }
    match decimal(s) {
        Some(c) if c > dec!(0) && c <= MAX_VOLATILITY_CENTS => Ok(Some(c / dec!(100))),
        _ => Err(format!("Auto-pause must be more than 0 and at most {MAX_VOLATILITY_CENTS} cents.")),
    }
}

/// `"<digits><unit>"` with unit s/m/h/d (any case), e.g. `7d`, `4h`, `90m`;
/// `never` (a far-future sentinel — `MarketConfig::expires_at` isn't optional);
/// blank = 7 days. Between 1 hour and 366 days.
///
/// Built from checked integer maths and bounds-tested *before* any `chrono`
/// call, so no input can overflow `Duration`/`DateTime` (both panic on overflow).
pub fn expiry(s: &str) -> Result<DateTime<Utc>, String> {
    let s = s.trim();
    if s.eq_ignore_ascii_case("never") {
        return Ok(Utc::now() + Duration::days(36_500));
    }
    let s = if s.is_empty() { "7d" } else { s };
    let invalid = || "Invalid expiry — use a whole number and a unit, e.g. 7d or 12h.".to_string();

    // Split off the LAST CHARACTER (not byte: it may be multibyte).
    let mut chars = s.chars();
    let unit = chars.next_back().ok_or_else(invalid)?.to_ascii_lowercase();
    let digits = chars.as_str();
    if digits.is_empty() || digits.len() > 9 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid());
    }
    let n: i64 = digits.parse().map_err(|_| invalid())?; // ≤ 999,999,999
    let per_unit: i64 = match unit {
        's' => 1,
        'm' => 60,
        'h' => 3_600,
        'd' => 86_400,
        _ => return Err("Invalid expiry unit — use s, m, h or d.".to_string()),
    };
    let secs = n * per_unit; // ≤ 8.7e13: fits i64 comfortably
    if !(MIN_EXPIRY_SECS..=MAX_EXPIRY_SECS).contains(&secs) {
        return Err("Expiry must be between 1 hour and 1 year.".to_string());
    }
    Ok(Utc::now() + Duration::seconds(secs))
}

/// The "Expires" choice from a form: a preset handled by
/// [`expiry`] (`1d`, `7d`, `never`, …), or `custom` with a whole number of
/// hours or days the user typed (`custom_n`, `custom_unit` = `h` | `d`).
pub fn expiry_choice(choice: &str, custom_n: &str, custom_unit: &str) -> Result<DateTime<Utc>, String> {
    if !choice.trim().eq_ignore_ascii_case("custom") {
        return expiry(choice);
    }
    let n = custom_n.trim();
    if n.is_empty() {
        return Err("Enter how long to keep quoting: at least 1 hour.".to_string());
    }
    let unit = match custom_unit.trim() {
        "h" | "H" => 'h',
        "d" | "D" => 'd',
        _ => return Err("Invalid expiry unit — choose hours or days.".to_string()),
    };
    expiry(&format!("{n}{unit}"))
}

/// A search string, cut to [`MAX_SEARCH_LEN`] characters.
pub fn search_text(q: &str) -> String {
    q.trim().chars().take(MAX_SEARCH_LEN).collect()
}

/// A pagination cursor, or `None` if absent / implausibly long.
pub fn cursor(c: Option<&str>) -> Option<String> {
    c.filter(|c| !c.is_empty() && c.len() <= MAX_CURSOR_LEN).map(str::to_string)
}

/// Order-book grouping step: the market's tick up to one full unit (1.0); any
/// other value (garbage, zero, tiny, huge) falls back to the tick.
pub fn book_group(raw: Option<&str>, tick: Decimal) -> Decimal {
    raw.and_then(decimal).filter(|g| *g >= tick && *g <= dec!(1)).unwrap_or(tick)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prices_are_bounded_in_cents_and_returned_in_price_units() {
        assert_eq!(price_cents("18").unwrap(), dec!(0.18));
        assert_eq!(price_cents(" 0.01 ").unwrap(), dec!(0.0001));
        assert_eq!(price_cents("99.99").unwrap(), dec!(0.9999));
        for bad in ["", "0", "-5", "100", "99.995", "0.001", "abc", "1e3", "18¢", &"9".repeat(40)] {
            assert!(price_cents(bad).is_err(), "{bad:?}");
        }
        // a vanishingly small price would make size/price overflow Decimal
        assert!(price_cents("0.0000000000000000000000000001").is_err());
    }

    #[test]
    fn order_size_has_a_ceiling() {
        assert_eq!(order_size_usd("100").unwrap(), dec!(100));
        assert_eq!(order_size_usd("1000000").unwrap(), dec!(1000000));
        for bad in ["0", "-1", "1000000.01", "79228162514264337593543950335", "", "x"] {
            assert!(order_size_usd(bad).is_err(), "{bad:?}");
        }
    }

    /// Start and Edit take any size from $0.01: a Both sides total of $10.01
    /// makes $5.005 legs, and Edit must keep saving them. Whether the market
    /// takes an order that small is Start's and Edit's own check against
    /// Polymarket's minimum.
    #[test]
    fn order_size_starts_at_one_cent_at_any_precision() {
        assert_eq!(order_size_usd("0.01").unwrap(), dec!(0.01));
        assert_eq!(order_size_usd("0.05").unwrap(), dec!(0.05));
        assert_eq!(order_size_usd("5.005").unwrap(), dec!(5.005));
        assert_eq!(order_size_usd("37.555").unwrap(), dec!(37.555));
        for bad in ["0.009", "0.005", "0"] {
            assert!(order_size_usd(bad).is_err(), "{bad:?}");
        }
    }

    /// The size the user types (Start, saved defaults) is whole cents from
    /// $0.01; Edit also keeps a leg's saved size, which can be finer.
    #[test]
    fn every_size_box_starts_at_one_cent() {
        for (name, html, step) in [
            ("market_view", include_str!("../../templates/market_view.html"), "0.01"),
            ("_defaults_panel", include_str!("../../templates/_defaults_panel.html"), "0.01"),
            ("_edit_drawer", include_str!("../../templates/_edit_drawer.html"), "any"),
        ] {
            let at = html.find(r#"name="order_size""#).unwrap();
            let tag = &html[html[..at].rfind('<').unwrap()..at + html[at..].find('>').unwrap()];
            assert!(tag.contains(&format!(r#"step="{step}""#)) && tag.contains(r#"min="0.01""#), "{name}: {tag}");
        }
    }

    /// A refusal states the range a value is accepted in.
    #[test]
    fn refusals_state_the_accepted_range() {
        assert_eq!(order_size_usd("0").unwrap_err(), "Order size must be a dollar amount from $0.01 to $1000000.");
        assert_eq!(depth_usd("-1").unwrap_err(), "Depth ahead must be a dollar amount from 0 to 100000000.");
        assert_eq!(distance_cents("0").unwrap_err(), "Distance must be more than 0 and at most 50 cents.");
        assert_eq!(volatility_cents("0").unwrap_err(), "Auto-pause must be more than 0 and at most 100 cents.");
    }

    #[test]
    fn depth_distance_and_volatility_are_bounded() {
        assert_eq!(depth_usd("").unwrap(), dec!(0));
        assert_eq!(depth_usd("$1,250.50").unwrap(), dec!(1250.50));
        assert!(depth_usd("-1").is_err());
        assert!(depth_usd("100000001").is_err());
        assert!(depth_usd("79228162514264337593543950335").is_err());

        assert_eq!(distance_cents("2").unwrap(), dec!(0.02));
        assert!(distance_cents("0").is_err() && distance_cents("50.01").is_err() && distance_cents("x").is_err());

        assert_eq!(volatility_cents("").unwrap(), None);
        assert_eq!(volatility_cents("5").unwrap(), Some(dec!(0.05)));
        assert!(volatility_cents("0").is_err() && volatility_cents("101").is_err());
    }

    /// A computed distance gets the same bounds and message as a typed one.
    #[test]
    fn a_computed_distance_has_the_typed_limit() {
        let refusal = distance_cents("50.01").unwrap_err();
        assert_eq!(distance(dec!(0.50)), Ok(dec!(0.50)));
        assert_eq!(distance(dec!(0.0001)), Ok(dec!(0.0001)));
        assert_eq!(distance(dec!(0.5001)), Err(refusal.clone()));
        assert_eq!(distance(dec!(0)), Err(refusal.clone()));
        assert_eq!(distance(dec!(-0.01)), Err(refusal.clone()));
        assert_eq!(distance(Decimal::MAX), Err(refusal), "no overflow panic");
    }

    #[test]
    fn values_must_be_whole_ticks() {
        assert_eq!(on_tick(dec!(0.02), dec!(0.01), "Distance"), Ok(dec!(0.02)));
        assert_eq!(on_tick(dec!(0.015), dec!(0.001), "Distance"), Ok(dec!(0.015)));
        assert_eq!(on_tick(dec!(0.0155), dec!(0.0001), "Distance"), Ok(dec!(0.0155)));
        assert_eq!(
            on_tick(dec!(0.535), dec!(0.01), "Your price"),
            Err("Your price must be in steps of 1¢ on this market.".into())
        );
        assert_eq!(
            on_tick(dec!(0.0155), dec!(0.01), "Distance"),
            Err("Distance must be in steps of 1¢ on this market.".into())
        );
        assert_eq!(
            on_tick(dec!(0.0155), dec!(0.001), "Distance"),
            Err("Distance must be in steps of 0.1¢ on this market.".into())
        );
        assert_eq!(
            on_tick(dec!(0.00015), dec!(0.0001), "Distance"),
            Err("Distance must be in steps of 0.01¢ on this market.".into())
        );
        // A broken tick is left to `MarketConfig::validate`; no division by zero.
        assert_eq!(on_tick(dec!(0.0155), dec!(0), "Distance"), Ok(dec!(0.0155)));
        assert_eq!(on_tick(dec!(0.0155), dec!(-0.01), "Distance"), Ok(dec!(0.0155)));
    }

    #[test]
    fn expiry_accepts_the_documented_forms() {
        let near = |d: DateTime<Utc>, secs: i64| (d - Utc::now()).num_seconds().abs_diff(secs) < 5;
        assert!(near(expiry("7d").unwrap(), 7 * 86400));
        assert!(near(expiry("").unwrap(), 7 * 86400), "blank = 7 days");
        assert!(near(expiry("4H").unwrap(), 4 * 3600), "unit is case-insensitive");
        assert!(near(expiry(" 90m ").unwrap(), 90 * 60));
        assert!(near(expiry("1h").unwrap(), 3600), "the minimum");
        assert!(near(expiry("60m").unwrap(), 3600));
        assert!(near(expiry("3600s").unwrap(), 3600));
        assert!(near(expiry("366d").unwrap(), 366 * 86400));
        assert!(expiry("never").unwrap() > Utc::now() + Duration::days(36_000));
        assert!(expiry("NEVER").is_ok());
    }

    #[test]
    fn expiry_rejects_everything_else_without_panicking() {
        for bad in [
            "7日",
            "日",
            "é",
            "7é",
            "٣d",
            "💥",
            "7 d",
            "d",
            "7",
            "-5d",
            "+5d",
            "7.5d",
            "0d",
            "0h",
            "59s",
            "90s",
            "30m",
            "59m",
            "3599s",
            "367d",
            "400d",
            "2x",
            "1e3d",
            "999999999d",
            "9999999999d",
            "99999999999999999999d",
            "９d",
        ] {
            assert!(expiry(bad).is_err(), "{bad:?} must be rejected (not panic)");
        }
        // 9 digits is the widest accepted number; even then the maths cannot overflow.
        assert!(expiry("999999999d").is_err());
    }

    #[test]
    fn custom_expiry_takes_whole_hours_or_days_from_one_hour_to_a_year() {
        let near = |d: DateTime<Utc>, secs: i64| (d - Utc::now()).num_seconds().abs_diff(secs) < 5;
        assert!(near(expiry_choice("custom", "1", "h").unwrap(), 3600), "the minimum");
        assert!(near(expiry_choice("custom", " 12 ", "h").unwrap(), 12 * 3600));
        assert!(near(expiry_choice("CUSTOM", "36", "h").unwrap(), 36 * 3600));
        assert!(near(expiry_choice("custom", "10", "d").unwrap(), 10 * 86400));
        assert!(near(expiry_choice("custom", "8784", "h").unwrap(), 8784 * 3600), "366 days in hours");
        assert!(near(expiry_choice("custom", "366", "D").unwrap(), 366 * 86400));
        // Presets still go through `expiry`; the custom fields are ignored.
        assert!(near(expiry_choice("3d", "999999", "x").unwrap(), 3 * 86400));
        assert!(expiry_choice("never", "", "").unwrap() > Utc::now() + Duration::days(36_000));
        for (n, unit) in [
            ("", "h"),
            ("0", "h"),
            ("0", "d"),
            ("8785", "h"),
            ("367", "d"),
            ("1.5", "h"),
            ("-1", "h"),
            ("1e3", "h"),
            ("12", "m"),
            ("12", "s"),
            ("12", ""),
            ("12", "hours"),
            ("12h", "h"),
            ("１２", "h"),
            ("99999999999999999999", "h"),
            ("💥", "d"),
        ] {
            assert!(expiry_choice("custom", n, unit).is_err(), "{n:?} {unit:?} must be rejected");
        }
    }

    #[test]
    fn free_text_is_bounded() {
        assert_eq!(search_text("  iran  "), "iran");
        assert_eq!(search_text(&"é".repeat(500)).chars().count(), MAX_SEARCH_LEN);
        assert_eq!(cursor(Some("abc")), Some("abc".to_string()));
        assert_eq!(cursor(Some("")), None);
        assert_eq!(cursor(Some(&"x".repeat(MAX_CURSOR_LEN + 1))), None);
        assert_eq!(cursor(None), None);
    }

    #[test]
    fn book_grouping_falls_back_to_the_tick_for_anything_odd() {
        let tick = dec!(0.001);
        assert_eq!(book_group(Some("0.01"), tick), dec!(0.01));
        assert_eq!(book_group(Some("1"), tick), dec!(1));
        for bad in ["0", "-1", "0.0000000000000000000000000001", "5", "abc", ""] {
            assert_eq!(book_group(Some(bad), tick), tick, "{bad:?}");
        }
        assert_eq!(book_group(None, tick), tick);
    }
}

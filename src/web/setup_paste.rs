//! Paste a farm setup: the "Copy for Discord" text of a farm (see
//! `dashboard::discord_text`) read into typed values, then turned into Start
//! farming's starting values on one market.
//!
//! This only fills the form. Nothing here places, saves or changes anything:
//! the user still presses Start, and Start farming validates the submitted
//! form as it does a typed one.
//!
//! The text is read as Discord's "Copy Text" gives it: the raw Markdown,
//! exactly as copied. Discord's rendered plain text is not read.

use std::fmt;

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

use super::dashboard::usd_exact;
use super::defaults::{DefaultsForm, FormDefaults};
use super::input;
use crate::rewards::gamma_resolve::{self, MarketRef};
use crate::rewards::market_data;

/// Longest paste read. A two-leg setup is under 500 bytes.
pub const MAX_PASTE_BYTES: usize = 4096;
/// Pasted text quoted back in a note is cut to this many characters.
const MAX_QUOTE_CHARS: usize = 60;
const LINK_MARK: &str = "polymarket.com/event/";

/// Why a paste can't open a market at all. Anything else unreadable is a note.
#[derive(Debug, PartialEq, Eq)]
pub enum PasteError {
    TooLong,
    NoLink,
}

impl fmt::Display for PasteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TooLong => "That paste is too long for a farm setup (over 4 KB).",
            Self::NoLink => {
                "There's no Polymarket market link (polymarket.com/event/…) in that paste. Copy the farm with Copy \
                 for Discord and paste it again."
            }
        })
    }
}

/// The market a paste names.
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum MarketLink {
    /// `/event/<event>/<market>`: that market.
    Market(String),
    /// `/event/<slug>`: a whole event, or a standalone market's own slug.
    Event(String),
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Depth {
    Off,
    Usd(Decimal),
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum AutoPause {
    Off,
    Cents(Decimal),
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Expiry {
    At(DateTime<Utc>),
    Never,
    /// The leg had expired when it was copied.
    Expired,
}

/// One copied leg. `None` is a value the paste didn't hold or that couldn't be
/// read (each with a note); the owner's default stays for it.
#[derive(Debug, PartialEq, Eq, Clone)]
pub struct PastedLeg {
    /// The outcome as the copy shows it, Discord escapes removed.
    pub side_label: String,
    pub size_usd: Option<Decimal>,
    /// The live bid in cents; `None` when the leg wasn't quoting (paused,
    /// waiting, expired…).
    pub bid_cents: Option<Decimal>,
    pub depth: Option<Depth>,
    pub auto_pause: Option<AutoPause>,
    pub expiry: Option<Expiry>,
}

impl PastedLeg {
    /// The settings a Both sides Start gives both legs (bids differ by side).
    fn same_settings(&self, other: &Self) -> bool {
        (self.size_usd, self.depth, self.auto_pause, self.expiry)
            == (other.size_usd, other.depth, other.auto_pause, other.expiry)
    }
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct PastedSetup {
    pub link: MarketLink,
    pub legs: Vec<PastedLeg>,
    /// The market's reward-zone switch; a copy without a Zone part is off.
    pub zone_on: bool,
    /// What couldn't be read, for the note box.
    pub notes: Vec<String>,
}

/// Read a pasted copy. Only a missing link (or an oversize paste) fails:
/// lines it can't read are skipped and listed in `notes`.
pub fn parse(text: &str) -> Result<PastedSetup, PasteError> {
    if text.len() > MAX_PASTE_BYTES {
        return Err(PasteError::TooLong);
    }
    let link = find_link(text).ok_or(PasteError::NoLink)?;
    let mut setup = PastedSetup { link, legs: Vec::new(), zone_on: false, notes: Vec::new() };
    // A Depth line belongs to the leg line right above it.
    let mut awaiting_settings = false;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if line.to_ascii_lowercase().contains(LINK_MARK) {
            continue;
        }
        let body = line.strip_prefix('>').map_or(line, str::trim_start);
        if let Some(head) = line.strip_prefix("**`") {
            awaiting_settings = match leg_line(head, &mut setup.notes) {
                Some(leg) => {
                    setup.legs.push(leg);
                    true
                }
                None => {
                    setup.notes.push(skipped(line));
                    false
                }
            };
        } else if let Some(rest) = body.strip_prefix("Depth") {
            match setup.legs.last_mut().filter(|_| awaiting_settings) {
                Some(leg) => settings_line(rest, leg, &mut setup.notes),
                None => setup.notes.push(skipped(line)),
            }
            awaiting_settings = false;
        } else if body.starts_with("Rewards:") || body.starts_with("Zone:") {
            match zone_part(body) {
                Some(on) => setup.zone_on = on,
                None => setup.notes.push(skipped(line)),
            }
        } else {
            setup.notes.push(skipped(line));
        }
    }
    Ok(setup)
}

/// The first `polymarket.com/event/…` link: one slug is an event (or a
/// standalone market), two are an event and its market.
fn find_link(text: &str) -> Option<MarketLink> {
    // ASCII lowercasing keeps byte offsets, so `at` indexes `text` too.
    let at = text.to_ascii_lowercase().find(LINK_MARK)? + LINK_MARK.len();
    let path: String =
        text.get(at..)?.chars().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '/')).collect();
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match segs.as_slice() {
        [event] if gamma_resolve::valid_slug(event) => Some(MarketLink::Event((*event).to_string())),
        [_, market] if gamma_resolve::valid_slug(market) => Some(MarketLink::Market((*market).to_string())),
        _ => None,
    }
}

/// A leg's first line after its opening "**`":
/// "$150.00` ~ `333` Yes** @`45¢`", or "… Yes** _paused_" when not quoting.
/// `None` when it isn't shaped like one.
fn leg_line(head: &str, notes: &mut Vec<String>) -> Option<PastedLeg> {
    let (size, rest) = head.split_once('`')?;
    // The share count is shown only; the size in USD is what the form takes.
    let rest = match rest.strip_prefix(" ~ `") {
        Some(shares) => shares.split_once('`')?.1,
        None => rest,
    };
    let (label, state) = unescape_until_bold_end(rest)?;
    let side_label = label.trim().to_string();
    if side_label.is_empty() {
        return None;
    }
    let size_usd = usd(size);
    if size_usd.is_none() {
        notes.push(format!("Couldn't read the size “{}” of {}.", quote(size), quote(&side_label)));
    }
    let state = state.trim();
    let bid_cents = match state.strip_prefix("@`").and_then(|p| p.strip_suffix("¢`")) {
        Some(price) => {
            let bid = plain_decimal(price);
            if bid.is_none() {
                notes.push(format!("Couldn't read the bid “{}” of {}.", quote(price), quote(&side_label)));
            }
            bid
        }
        None => {
            if !(state.len() > 1 && state.starts_with('_') && state.ends_with('_')) {
                notes.push(format!("Couldn't read the status “{}” of {}.", quote(state), quote(&side_label)));
            }
            None
        }
    };
    Some(PastedLeg { side_label, size_usd, bid_cents, depth: None, auto_pause: None, expiry: None })
}

/// Saved text as `dashboard::discord_escape` wrote it, read back up to the
/// unescaped "**" that closes the bold, and the text after it.
fn unescape_until_bold_end(s: &str) -> Option<(String, &str)> {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' => out.push(chars.next()?.1),
            '*' if s.get(i..).is_some_and(|r| r.starts_with("**")) => return Some((out, s.get(i + 2..)?)),
            _ => out.push(c),
        }
    }
    None
}

/// A leg's second line after "Depth":
/// " **`$250.00`** · **`±5¢`** · expires <t:1796523505:R>".
fn settings_line(rest: &str, leg: &mut PastedLeg, notes: &mut Vec<String>) {
    let mut parts = rest.split('·').map(|p| p.trim().trim_start_matches("**`").trim_end_matches("`**"));
    let (depth, vol, expires) = (parts.next(), parts.next(), parts.next());
    let label = quote(&leg.side_label);
    leg.depth = depth.and_then(|d| match d {
        "off" => Some(Depth::Off),
        _ => usd(d).map(Depth::Usd),
    });
    if leg.depth.is_none() {
        notes.push(format!("Couldn't read the depth ahead “{}” of {label}.", quote(depth.unwrap_or_default())));
    }
    leg.auto_pause = vol.and_then(|v| match v {
        "vol off" => Some(AutoPause::Off),
        _ => v.strip_prefix('±').and_then(cents).map(AutoPause::Cents),
    });
    if leg.auto_pause.is_none() {
        notes.push(format!("Couldn't read the auto-pause “{}” of {label}.", quote(vol.unwrap_or_default())));
    }
    leg.expiry = expires.and_then(expiry);
    if leg.expiry.is_none() {
        notes.push(format!("Couldn't read the expiry “{}” of {label}.", quote(expires.unwrap_or_default())));
    }
}

/// "no expiry", "expires <t:TS:R>" or "expired <t:TS:R>" (a Discord timestamp).
fn expiry(s: &str) -> Option<Expiry> {
    if s == "no expiry" {
        return Some(Expiry::Never);
    }
    if let Some(ts) = s.strip_prefix("expired ").and_then(discord_time) {
        return ts.map(|_| Expiry::Expired);
    }
    s.strip_prefix("expires ").and_then(discord_time)?.map(Expiry::At)
}

/// `<t:TS:R>`: `Some(None)` when shaped like one but out of range.
fn discord_time(s: &str) -> Option<Option<DateTime<Utc>>> {
    let ts = s.strip_prefix("<t:")?.strip_suffix(":R>")?;
    if ts.is_empty() || ts.len() > 12 || !ts.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(ts.parse::<i64>().ok().and_then(|t| DateTime::from_timestamp(t, 0)))
}

/// The market's last line: "Rewards: **`$1.14`** · Zone: **yes**", or
/// "Zone: **no**" alone. No Zone part (an older copy) is off; `None` when
/// the part is there but unreadable.
fn zone_part(body: &str) -> Option<bool> {
    let Some((_, zone)) = body.split_once("Zone:") else { return Some(false) };
    match zone.trim().trim_matches('*').trim() {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}

/// "$150.00", "$4,512.37", "$4.3k" or "$1.2M" (as `dashboard::usd` writes them).
fn usd(s: &str) -> Option<Decimal> {
    let t = s.trim().strip_prefix('$')?.replace(',', "");
    let (num, scale) = match t.strip_suffix(['k', 'K']) {
        Some(n) => (n, dec!(1000)),
        None => match t.strip_suffix(['m', 'M']) {
            Some(n) => (n, dec!(1000000)),
            None => (t.as_str(), dec!(1)),
        },
    };
    plain_decimal(num)?.checked_mul(scale)
}

/// "45", "45.4" or "5.0" followed by "¢".
fn cents(s: &str) -> Option<Decimal> {
    plain_decimal(s.trim().strip_suffix('¢')?)
}

/// A non-negative plain decimal: digits and at most one point.
fn plain_decimal(s: &str) -> Option<Decimal> {
    let ok = !s.is_empty()
        && s.len() <= 32
        && s.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && s.bytes().filter(|b| *b == b'.').count() <= 1;
    if !ok {
        return None;
    }
    s.parse::<Decimal>().ok()
}

/// Pasted text quoted in a note, cut short.
fn quote(s: &str) -> String {
    let mut out: String = s.chars().take(MAX_QUOTE_CHARS).collect();
    if s.chars().count() > MAX_QUOTE_CHARS {
        out.push('…');
    }
    out
}

fn skipped(line: &str) -> String {
    format!("Skipped a line it couldn't read: “{}”", quote(line))
}

// ── Filling the form ─────────────────────────────────────────────────────────

/// Start farming's starting values from a paste, checked against one market.
#[derive(Debug, Clone)]
pub struct Prefill {
    /// The pasted outcome, when it is one of this market's.
    pub side: Option<usize>,
    pub both: bool,
    /// The pasted bid in price units, on this market's tick.
    pub bid: Option<Decimal>,
    /// The owner's defaults with every pasted value that passed the form's rules.
    pub form: FormDefaults,
    pub zone_on: bool,
    /// What was filled in, for the note box.
    pub filled: Vec<String>,
    /// What couldn't be read or used.
    pub notes: Vec<String>,
}

/// The form a paste fills on `mr`, or `None` for a link alone (the normal
/// defaults). Every value goes through the same rules as a typed form; one
/// that fails keeps the default and gets a note. Both legs with the same
/// settings fill Both sides with their sizes summed; legs that differ fill
/// the first leg only.
pub fn prefill(setup: &PastedSetup, mr: &MarketRef, defaults: &FormDefaults, now: DateTime<Utc>) -> Option<Prefill> {
    let first = setup.legs.first()?;
    let mut fill = Filler { form: defaults.clone(), filled: Vec::new(), notes: setup.notes.clone() };
    let side = outcome_index(mr, &first.side_label);
    match side.and_then(|i| mr.outcomes.get(i)) {
        Some(outcome) => fill.filled.push(outcome.clone()),
        None => fill.notes.push(format!(
            "{} isn't an outcome of this market, so the outcome and bid weren't filled in.",
            quote(&first.side_label)
        )),
    }
    let both = both_sides(setup, mr, side, &mut fill.notes);
    if both {
        fill.filled.push("Both sides".into());
    }
    if let Some(size) = first.size_usd.and_then(|s| s.checked_mul(if both { dec!(2) } else { dec!(1) })) {
        let note = if size >= dec!(1000) { " (rounded in the copy)" } else { "" };
        fill.set(format!("Size {}{note}", usd_exact(size)), |f| f.order_size = size);
    }
    match first.depth {
        Some(Depth::Off) => fill.set("Depth ahead off".into(), |f| f.min_depth_usd = dec!(0)),
        Some(Depth::Usd(v)) => fill.set(format!("Depth ahead {}", usd_exact(v)), |f| f.min_depth_usd = v),
        None => {}
    }
    match first.auto_pause {
        Some(AutoPause::Off) => fill.set("Auto-pause off".into(), |f| f.auto_pause_cents = None),
        Some(AutoPause::Cents(c)) => {
            fill.set(format!("Auto-pause {}¢", c.normalize()), |f| f.auto_pause_cents = Some(c))
        }
        None => {}
    }
    match first.expiry {
        Some(Expiry::Never) => fill.set("Never expires".into(), |f| f.expires = "never".into()),
        Some(Expiry::At(at)) => fill_expiry(&mut fill, at, now),
        Some(Expiry::Expired) => fill.notes.push("The copied leg had expired, so your default expiry is kept.".into()),
        None => {}
    }
    let bid = side.and_then(|_| bid(first, mr, &mut fill));
    Some(Prefill { side, both, bid, form: fill.form, zone_on: setup.zone_on, filled: fill.filled, notes: fill.notes })
}

impl Prefill {
    /// The zone checkbox's starting state. On a market you already farm the
    /// switch is shared with your legs there, so a paste doesn't flip it.
    pub fn zone_checked(&mut self, farming: bool, current: bool) -> bool {
        if farming {
            if self.zone_on != current {
                self.notes.push(format!(
                    "The copy has the reward-zone fallback {}; yours stays {} because your legs here share it.",
                    on_off(self.zone_on),
                    on_off(current)
                ));
            }
            return current;
        }
        self.filled.push(format!("Reward-zone fallback {}", on_off(self.zone_on)));
        self.zone_on
    }

    /// A warning when the pasted bid is at or above today's best bid on its
    /// side: placed there it would be the top of the book.
    pub fn bid_warning(&self, best_bid: Option<Decimal>, tick: Decimal) -> Option<String> {
        let (bid, best) = (self.bid?, best_bid?);
        (bid >= best).then(|| {
            format!(
                "Best bid is now {}¢; your friend's {}¢ would be at the top of the book.",
                market_data::exact_cents(best, tick),
                market_data::exact_cents(bid, tick)
            )
        })
    }
}

fn on_off(on: bool) -> &'static str {
    if on {
        "on"
    } else {
        "off"
    }
}

/// The form's values so far, what was filled in and the notes.
struct Filler {
    form: FormDefaults,
    filled: Vec<String>,
    notes: Vec<String>,
}

impl Filler {
    /// Apply one pasted value if the whole form still passes the form's rules;
    /// otherwise keep the default and say why.
    fn set(&mut self, what: String, change: impl FnOnce(&mut FormDefaults)) {
        let mut next = self.form.clone();
        change(&mut next);
        match form_rules(&next) {
            Ok(checked) => {
                self.form = checked;
                self.filled.push(what);
            }
            Err(e) => self.notes.push(format!("{what} wasn't filled in: {e}")),
        }
    }
}

/// `d` through the rules every new-order value meets: Start farming's own
/// plus the form inputs' limits, as `FormDefaults::from_fields` applies them
/// to saved defaults. The values go in as the form's text fields.
fn form_rules(d: &FormDefaults) -> Result<FormDefaults, String> {
    let fields = serde_json::json!({
        "order_size": d.size(),
        "min_depth_usd": d.depth(),
        "max_volatility_cents": d.auto_pause(),
        "expires_in": d.expires,
        "expires_custom": d.custom(),
        "expires_custom_unit": d.expires_custom_unit,
    });
    let form: DefaultsForm = serde_json::from_value(fields).map_err(|e| e.to_string())?;
    FormDefaults::from_fields(&form)
}

/// The time left until `at`, in whole hours (at least one), as the form's
/// expiry: a preset when it is one, else a custom number of days or hours.
fn fill_expiry(fill: &mut Filler, at: DateTime<Utc>, now: DateTime<Utc>) {
    let secs = (at - now).num_seconds();
    if secs <= 0 {
        fill.notes.push("The copied leg has expired since, so your default expiry is kept.".into());
        return;
    }
    let hours = ((secs + 1800) / 3600).max(1);
    let (n, unit) = if hours % 24 == 0 { (hours / 24, "d") } else { (hours, "h") };
    let preset = (unit == "d" && matches!(n, 1 | 3 | 7 | 30)).then(|| format!("{n}d"));
    let shown = match (n, unit) {
        (1, "d") => "Expires in 1 day".to_string(),
        (_, "d") => format!("Expires in {n} days"),
        (1, _) => "Expires in 1 hour".to_string(),
        _ => format!("Expires in {n} hours"),
    };
    fill.set(shown, |f| match preset {
        Some(p) => f.expires = p,
        None => {
            f.expires = "custom".into();
            f.expires_custom = u32::try_from(n).ok();
            f.expires_custom_unit = unit.into();
        }
    });
}

/// Whether to fill Both sides: two legs with the same settings on this
/// market's two outcomes. Otherwise only the first leg is filled, with a note.
fn both_sides(setup: &PastedSetup, mr: &MarketRef, side: Option<usize>, notes: &mut Vec<String>) -> bool {
    let [first, second] = setup.legs.as_slice() else {
        if setup.legs.len() > 2 {
            notes.push("The copy has more than two legs, so only the first one was filled in.".into());
        }
        return false;
    };
    let other = outcome_index(mr, &second.side_label);
    let label = quote(&first.side_label);
    if !first.same_settings(second) {
        notes.push(format!("The two legs have different settings, so only the first one ({label}) was filled in."));
        return false;
    }
    if side.is_none() || other.is_none() || side == other {
        notes.push(format!(
            "The two legs aren't this market's two outcomes, so only the first one ({label}) was filled in."
        ));
        return false;
    }
    true
}

/// The pasted bid in price units if the form would take it on `mr`.
fn bid(leg: &PastedLeg, mr: &MarketRef, fill: &mut Filler) -> Option<Decimal> {
    let Some(c) = leg.bid_cents else {
        fill.notes.push("The copied leg wasn't live, so there's no bid to copy: pick one.".into());
        return None;
    };
    let checked = input::price_cents(&c.to_string()).and_then(|p| input::on_tick(p, mr.tick_size, "The bid"));
    match checked {
        Ok(p) => {
            fill.filled.push(format!("Bid {}¢", market_data::exact_cents(p, mr.tick_size)));
            Some(p)
        }
        Err(e) => {
            fill.notes.push(format!("Bid {}¢ wasn't filled in: {e}", c.normalize()));
            None
        }
    }
}

/// The outcome whose name is `label`, ignoring case.
fn outcome_index(mr: &MarketRef, label: &str) -> Option<usize> {
    mr.outcomes.iter().position(|o| o.trim().eq_ignore_ascii_case(label.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINK: &str = "```https://polymarket.com/event/next-french-presidential-election/will-marine-le-pen-win```";

    fn leg(label: &str, bid: Option<Decimal>) -> PastedLeg {
        PastedLeg {
            side_label: label.into(),
            size_usd: Some(dec!(150)),
            bid_cents: bid,
            depth: Some(Depth::Usd(dec!(250))),
            auto_pause: Some(AutoPause::Cents(dec!(5))),
            expiry: Some(Expiry::Never),
        }
    }

    fn market(tick: Decimal) -> MarketRef {
        MarketRef {
            condition_id: "0xabc".into(),
            question: "Q?".into(),
            group_item_title: None,
            market_slug: "m".into(),
            event_slug: "e".into(),
            image: None,
            outcomes: vec!["Yes".into(), "No".into()],
            token_ids: vec!["1".into(), "2".into()],
            outcome_prices: vec![dec!(0.45), dec!(0.55)],
            tick_size: tick,
            rewards_min_size: None,
            rewards_max_spread: None,
            reward_pool: dec!(0),
            volume_24hr: None,
            liquidity: None,
            last_trade_price: None,
            one_day_price_change: None,
            end_date: None,
        }
    }

    fn setup(legs: Vec<PastedLeg>) -> PastedSetup {
        PastedSetup { link: MarketLink::Market("m".into()), legs, zone_on: false, notes: Vec::new() }
    }

    fn fill_at(legs: Vec<PastedLeg>, tick: Decimal, now: DateTime<Utc>) -> Prefill {
        prefill(&setup(legs), &market(tick), &FormDefaults::default(), now).unwrap()
    }

    fn fill(legs: Vec<PastedLeg>, tick: Decimal) -> Prefill {
        fill_at(legs, tick, Utc::now())
    }

    /// The owner's example, exactly as Discord's Copy Text gives it.
    #[test]
    fn reads_the_raw_copy_of_one_leg() {
        let text = "```https://polymarket.com/event/next-french-presidential-election/will-marine-le-pen-win-the-2027-french-presidential-election```\n\
            **`$4.3k` ~ `9815` Yes** @`43.3¢`\n\
            > Depth **`$175.0k`** · **`±4.0¢`** · expires <t:1796523505:R>\n\
            > Rewards: **`$1.14`** · Zone: **yes**";
        let s = parse(text).unwrap();
        assert_eq!(s.link, MarketLink::Market("will-marine-le-pen-win-the-2027-french-presidential-election".into()));
        assert_eq!(
            s.legs,
            vec![PastedLeg {
                side_label: "Yes".into(),
                size_usd: Some(dec!(4300)),
                bid_cents: Some(dec!(43.3)),
                depth: Some(Depth::Usd(dec!(175000))),
                auto_pause: Some(AutoPause::Cents(dec!(4.0))),
                expiry: DateTime::from_timestamp(1796523505, 0).map(Expiry::At),
            }]
        );
        assert!(s.zone_on);
        assert!(s.notes.is_empty(), "{:?}", s.notes);
    }

    /// Surrounding whitespace, blank lines, CRLF and a missing "> " are fine.
    #[test]
    fn tolerates_whitespace_blank_lines_and_a_missing_quote_mark() {
        let text = format!(
            "\n\n  {LINK}  \r\n\r\n   **`$150.00` Yes** @`45¢`   \r\nDepth **`off`** · **`vol off`** · no expiry\n\n>Zone: **no**\n\n"
        );
        let s = parse(&text).unwrap();
        let want =
            PastedLeg { depth: Some(Depth::Off), auto_pause: Some(AutoPause::Off), ..leg("Yes", Some(dec!(45))) };
        assert_eq!(s.legs, vec![want]);
        assert!(!s.zone_on && s.notes.is_empty(), "{:?}", s.notes);
    }

    #[test]
    fn a_link_alone_has_no_legs() {
        let s = parse("https://polymarket.com/event/e/m?tid=12#x").unwrap();
        assert_eq!((s.link, s.legs.len(), s.zone_on, s.notes.len()), (MarketLink::Market("m".into()), 0, false, 0));
        let s = parse("Polymarket.com/Event/e/m").unwrap();
        assert_eq!(s.link, MarketLink::Market("m".into()));
    }

    /// One slug after /event/ is an event page or a standalone market.
    #[test]
    fn an_event_link_names_the_event() {
        let s = parse("```https://polymarket.com/event/fed-decision```").unwrap();
        assert_eq!(s.link, MarketLink::Event("fed-decision".into()));
        assert_eq!(parse("https://polymarket.com/event/e/").unwrap().link, MarketLink::Event("e".into()));
    }

    #[test]
    fn text_without_a_market_link_is_refused() {
        for text in [
            "",
            "   \n\n",
            "hello there",
            "**`$150.00` Yes** @`45¢`",
            "https://polymarket.com/market/m",
            "https://polymarket.com/event/",
            "https://polymarket.com/event/a/b/c",
            "https://example.com/event/e/m",
        ] {
            assert_eq!(parse(text), Err(PasteError::NoLink), "{text:?}");
        }
    }

    #[test]
    fn oversize_input_is_refused() {
        let text = format!("{LINK}\n{}", "x".repeat(MAX_PASTE_BYTES));
        assert_eq!(parse(&text), Err(PasteError::TooLong));
        let exact = format!("{LINK}\n{}", "x".repeat(MAX_PASTE_BYTES - LINK.len() - 1));
        assert_eq!(exact.len(), MAX_PASTE_BYTES);
        assert!(parse(&exact).is_ok());
    }

    #[test]
    fn reads_every_expiry_form() {
        let at = |s: &str| {
            let text = format!("{LINK}\n**`$150.00` Yes** _paused_\n> Depth **`off`** · **`vol off`** · {s}");
            let s = parse(&text).unwrap();
            (s.legs[0].expiry, s.notes.len())
        };
        assert_eq!(at("no expiry"), (Some(Expiry::Never), 0));
        assert_eq!(at("expires <t:1796523505:R>"), (DateTime::from_timestamp(1796523505, 0).map(Expiry::At), 0));
        assert_eq!(at("expired <t:0:R>"), (Some(Expiry::Expired), 0));
        for bad in ["expires soon", "expires <t:-5:R>", "expires <t:99999999999999:R>", "expires <t:12:F>", ""] {
            assert_eq!(at(bad), (None, 1), "{bad:?}");
        }
    }

    /// A leg not quoting has a status instead of a bid: paused, waiting
    /// (its peg), placing… None of them is a bid.
    #[test]
    fn a_paused_or_waiting_leg_has_no_bid() {
        for state in ["_paused_", "_2.0¢ below bid_", "_needs both sides_", "_expired_", "_no balance_"] {
            let s = parse(&format!("{LINK}\n**`$150.00` ~ `300` No** {state}")).unwrap();
            assert_eq!((s.legs[0].bid_cents, s.notes.len()), (None, 0), "{state}");
        }
        let s = parse(&format!("{LINK}\n**`$150.00` No** @`abc¢`")).unwrap();
        assert_eq!((s.legs[0].bid_cents, s.notes.len()), (None, 1));
    }

    /// Labels come back exactly as saved: the escapes `discord_escape` adds are removed.
    #[test]
    fn escaped_labels_are_read_back() {
        for (copied, label) in [
            (r"North\*\* (home)\_x", "North** (home)_x"),
            (r"a\*b\_c\~d\|e\`f\\g\>h", r"a*b_c~d|e`f\g>h"),
            (r"\@everyone \<\@123\>", "@everyone <@123>"),
        ] {
            let s = parse(&format!("{LINK}\n**`$100.00` {copied}** _paused_")).unwrap();
            assert_eq!(s.legs[0].side_label, label);
        }
        // No closing bold: not a leg line.
        let s = parse(&format!("{LINK}\n**`$100.00` Yes\\** _paused_")).unwrap();
        assert!(s.legs.is_empty() && s.notes.len() == 1, "{s:?}");
    }

    #[test]
    fn off_and_vol_off_turn_the_safeguards_off() {
        let s = parse(&format!("{LINK}\n**`$100.00` Yes** _paused_\n> Depth **`off`** · **`vol off`** · no expiry"))
            .unwrap();
        assert_eq!((s.legs[0].depth, s.legs[0].auto_pause), (Some(Depth::Off), Some(AutoPause::Off)));
        // A limit too large to show ("—") is unreadable, not off.
        let s = parse(&format!("{LINK}\n**`$100.00` Yes** _paused_\n> Depth **`—`** · **`—`** · no expiry")).unwrap();
        assert_eq!((s.legs[0].depth, s.legs[0].auto_pause, s.notes.len()), (None, None, 2));
    }

    /// The market's last line carries the zone switch; without one it is off.
    #[test]
    fn reads_the_zone_from_the_last_line() {
        let zone = |last: &str| {
            let s = parse(&format!("{LINK}\n**`$100.00` Yes** _paused_\n{last}")).unwrap();
            (s.zone_on, s.notes.len())
        };
        assert_eq!(zone("> Rewards: **`$1.14`** · Zone: **yes**"), (true, 0));
        assert_eq!(zone("> Rewards: **`$1.14`** · Zone: **no**"), (false, 0));
        assert_eq!(zone("> Zone: **yes**"), (true, 0));
        assert_eq!(zone("Zone: **no**"), (false, 0));
        assert_eq!(zone("> Rewards: **`$1.14`**"), (false, 0), "an older copy");
        assert_eq!(zone(""), (false, 0));
        assert_eq!(zone("> Zone: **maybe**"), (false, 1));
    }

    #[test]
    fn sizes_read_plain_thousands_k_and_m() {
        for (text, want) in [
            ("$150.00", dec!(150)),
            ("$4,512.37", dec!(4512.37)),
            ("$4.3k", dec!(4300)),
            ("$999.9k", dec!(999900)),
            ("$1.2M", dec!(1200000)),
            ("$1.0M", dec!(1000000)),
        ] {
            assert_eq!(usd(text), Some(want), "{text}");
        }
        for bad in ["150", "$", "$-5", "$1e5", "$1.2.3", "$4.3kk", "$ 4", "$NaN"] {
            assert_eq!(usd(bad), None, "{bad}");
        }
    }

    /// Lines it can't read are skipped with a note, never fatal, and a
    /// settings line only belongs to the leg line right above it.
    #[test]
    fn unreadable_lines_become_notes() {
        let text = format!(
            "hey, try this\n{LINK}\n> Depth **`off`** · **`vol off`** · no expiry\n**`$150.00` Yes** @`45¢`\n\
             > Depth **`off`** · **`vol off`** · no expiry\n> Depth **`$9.00`** · **`±1¢`** · no expiry"
        );
        let s = parse(&text).unwrap();
        assert_eq!(s.legs.len(), 1);
        assert_eq!(s.legs[0].depth, Some(Depth::Off));
        assert_eq!(s.notes.len(), 3, "{:?}", s.notes);
        assert!(s.notes[0].contains("“hey, try this”"), "{:?}", s.notes);
    }

    /// A long unreadable line is quoted cut short.
    #[test]
    fn notes_quote_pasted_text_cut_short() {
        let s = parse(&format!("{LINK}\n{}", "é".repeat(500))).unwrap();
        assert!(s.notes[0].chars().count() < 120 && s.notes[0].contains('…'), "{:?}", s.notes);
    }

    #[test]
    fn one_leg_fills_its_outcome_bid_size_and_safeguards() {
        let f = fill(vec![leg("yes", Some(dec!(43.3)))], dec!(0.001));
        assert_eq!((f.side, f.both, f.bid), (Some(0), false, Some(dec!(0.433))));
        assert_eq!(f.form.order_size, dec!(150));
        assert_eq!(f.form.min_depth_usd, dec!(250));
        assert_eq!(f.form.auto_pause_cents, Some(dec!(5)));
        assert_eq!(f.form.expires, "never");
        assert!(f.notes.is_empty(), "{:?}", f.notes);
        assert_eq!(f.filled, ["Yes", "Size $150", "Depth ahead $250", "Auto-pause 5¢", "Never expires", "Bid 43.3¢"]);
    }

    /// Both sides with the same settings fill Both sides with the sizes summed.
    #[test]
    fn both_legs_with_the_same_settings_fill_both_sides() {
        let f = fill(vec![leg("No", None), leg("Yes", Some(dec!(45)))], dec!(0.01));
        assert_eq!((f.side, f.both, f.form.order_size), (Some(1), true, dec!(300)));
        assert!(f.filled.contains(&"Both sides".to_string()), "{:?}", f.filled);
    }

    #[test]
    fn legs_that_differ_fill_the_first_one_only() {
        let other = PastedLeg { size_usd: Some(dec!(90)), ..leg("No", Some(dec!(50))) };
        let f = fill(vec![leg("Yes", Some(dec!(45))), other], dec!(0.01));
        assert_eq!((f.side, f.both, f.form.order_size, f.bid), (Some(0), false, dec!(150), Some(dec!(0.45))));
        assert!(f.notes.iter().any(|n| n.contains("different settings")), "{:?}", f.notes);
        // Two legs on one outcome can't be Both sides either.
        let f = fill(vec![leg("Yes", Some(dec!(45))), leg("YES", Some(dec!(44)))], dec!(0.01));
        assert!(!f.both && f.notes.iter().any(|n| n.contains("two outcomes")), "{:?}", f.notes);
    }

    #[test]
    fn a_link_alone_fills_nothing() {
        assert!(prefill(&setup(vec![]), &market(dec!(0.01)), &FormDefaults::default(), Utc::now()).is_none());
    }

    /// Values the form would refuse keep the owner's default, with a note.
    #[test]
    fn values_out_of_the_forms_bounds_keep_the_defaults() {
        let wild = PastedLeg {
            size_usd: Some(dec!(1000001)),
            bid_cents: Some(dec!(43.3)),
            depth: Some(Depth::Usd(dec!(99999999999))),
            auto_pause: Some(AutoPause::Cents(dec!(0.05))),
            ..leg("Yes", None)
        };
        let f = fill(vec![wild], dec!(0.01));
        let d = FormDefaults::default();
        assert_eq!(f.form.order_size, d.order_size);
        assert_eq!(f.form.min_depth_usd, d.min_depth_usd);
        assert_eq!(f.form.auto_pause_cents, d.auto_pause_cents);
        assert_eq!(f.bid, None, "43.3¢ is off a 1¢ tick");
        assert_eq!(f.notes.len(), 4, "{:?}", f.notes);
        assert!(f.notes.iter().any(|n| n.contains("steps of 1¢")), "{:?}", f.notes);
        // Under $1 is refused too.
        let f = fill(vec![PastedLeg { size_usd: Some(dec!(0.5)), ..leg("Yes", None) }], dec!(0.01));
        assert_eq!(f.form.order_size, d.order_size);
        // $600k a side is fine alone, but both sides would total $1.2M.
        let big = || PastedLeg { size_usd: Some(dec!(600000)), ..leg("Yes", None) };
        let f = fill(vec![big(), PastedLeg { side_label: "No".into(), ..big() }], dec!(0.01));
        assert!(f.both && f.form.order_size == d.order_size, "{:?}", f.form);
    }

    #[test]
    fn an_unknown_outcome_fills_no_side_or_bid() {
        let f = fill(vec![leg("Maybe", Some(dec!(45)))], dec!(0.01));
        assert_eq!((f.side, f.bid, f.form.order_size), (None, None, dec!(150)));
        assert!(f.notes[0].contains("Maybe isn't an outcome"), "{:?}", f.notes);
    }

    /// The hours left become the form's expiry: a preset when one fits, else
    /// custom days or hours; past, expired or over a year keeps the default.
    #[test]
    fn expiry_fills_the_time_left() {
        let now = Utc::now();
        let expiry_in = |e: Option<Expiry>| {
            let f = fill_at(vec![PastedLeg { expiry: e, ..leg("Yes", None) }], dec!(0.01), now);
            (f.form.expires, f.form.expires_custom, f.form.expires_custom_unit)
        };
        let at = |secs: i64| Some(Expiry::At(now + chrono::Duration::seconds(secs)));
        let preset = |p: &str| (p.to_string(), None, "h".to_string());
        let custom = |n: u32, u: &str| ("custom".to_string(), Some(n), u.to_string());
        assert_eq!(expiry_in(at(7 * 86_400 - 60)), preset("7d"));
        assert_eq!(expiry_in(at(86_400)), preset("1d"));
        assert_eq!(expiry_in(at(6 * 86_400)), custom(6, "d"));
        assert_eq!(expiry_in(at(13 * 3600 + 100)), custom(13, "h"));
        assert_eq!(expiry_in(at(60)), custom(1, "h"));
        assert_eq!(expiry_in(Some(Expiry::Never)), preset("never"));
        let default = preset("7d");
        assert_eq!(expiry_in(at(-60)), default);
        assert_eq!(expiry_in(at(400 * 86_400)), default);
        assert_eq!(expiry_in(Some(Expiry::Expired)), default);
        assert_eq!(expiry_in(None), default);
    }

    /// The paste sets the zone box on a market you don't farm; on one you
    /// do, the switch is shared with your legs and stays, with a note.
    #[test]
    fn the_zone_box_follows_the_paste_unless_you_farm_the_market() {
        let pasted = |zone_on| Prefill { zone_on, ..fill(vec![leg("Yes", Some(dec!(45)))], dec!(0.01)) };
        let mut f = pasted(true);
        assert!(f.zone_checked(false, false));
        assert!(f.filled.contains(&"Reward-zone fallback on".to_string()) && f.notes.is_empty());
        let mut f = pasted(true);
        assert!(!f.zone_checked(true, false));
        assert!(f.notes.iter().any(|n| n.contains("yours stays off")), "{:?}", f.notes);
        let mut f = pasted(false);
        assert!(f.zone_checked(true, true) && f.notes.len() == 1);
        let mut f = pasted(true);
        assert!(f.zone_checked(true, true) && f.notes.is_empty());
    }

    #[test]
    fn a_bid_at_or_above_the_best_bid_is_warned_about() {
        let f = fill(vec![leg("Yes", Some(dec!(43.3)))], dec!(0.001));
        let warn = |bb| f.bid_warning(bb, dec!(0.001));
        assert_eq!(
            warn(Some(dec!(0.433))).as_deref(),
            Some("Best bid is now 43.3¢; your friend's 43.3¢ would be at the top of the book.")
        );
        assert!(warn(Some(dec!(0.41))).is_some_and(|w| w.starts_with("Best bid is now 41.0¢")));
        assert_eq!(warn(Some(dec!(0.434))), None);
        assert_eq!(warn(None), None);
        let paused = fill(vec![leg("Yes", None)], dec!(0.001));
        assert_eq!(paused.bid_warning(Some(dec!(0.1)), dec!(0.001)), None);
    }
}

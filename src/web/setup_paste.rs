//! Paste a farm setup: the "Copy for Discord" text of a farm (see
//! `dashboard::discord_text`) read into typed values, then turned into Start
//! farming's starting values on that same market.
//!
//! This only fills the form: the user still presses Start, which validates
//! it as a typed one. The raw Markdown is read, as Discord's "Copy Text"
//! gives it; Discord's rendered plain text is not. Notes name a line or a
//! field, never the pasted text.

use std::fmt;

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

use super::dashboard::usd_unrounded;
use super::defaults::FormDefaults;
use super::input;
use crate::rewards::gamma_resolve::{self, MarketRef};
use crate::rewards::market_data;

/// Longest paste read. A two-leg setup is under 500 bytes.
pub const MAX_PASTE_BYTES: usize = 4096;
const LINK_MARK: &str = "polymarket.com/event/";
/// Why a setup's market opened without it.
pub const SETUP_UNAPPLIED: &str = "The pasted setup wasn't applied: its market couldn't be opened here.";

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

/// The market a paste names, by the last slug of its link.
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum MarketLink {
    /// `/event/<event>/<market>`: that market.
    Market(String),
    /// `/event/<slug>`: a whole event, or a standalone market's own slug.
    Event(String),
}

impl MarketLink {
    /// The copied market's slug (a standalone market's is its event's).
    pub fn slug(&self) -> &str {
        match self {
            Self::Market(s) | Self::Event(s) => s,
        }
    }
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

/// One copied leg. `None` is a value the paste didn't hold or that couldn't
/// be read (with a note); the owner's default stays for it.
#[derive(Debug, PartialEq, Eq, Clone)]
pub struct PastedLeg {
    /// The outcome as copied, Discord escapes removed.
    pub side_label: String,
    pub size_usd: Option<Decimal>,
    /// The size was copied short ("$1.1k"), so rounded. Older copies wrote
    /// sizes from $1,000 up that way.
    pub size_rounded: bool,
    /// The live bid in cents; `None` when the leg wasn't quoting.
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
    /// The link as Polymarket writes it, to open the market without the setup.
    pub url: String,
    pub legs: Vec<PastedLeg>,
    /// The market's reward-zone switch; a copy without a Zone part is off.
    pub zone_on: bool,
    /// What couldn't be read, for the note box.
    pub notes: Vec<String>,
    /// A line that looks like part of a leg (a leg line, even one missing
    /// its opening, or a Depth line with no leg above it) couldn't be read:
    /// a leg was copied at a size we can't see.
    pub unread_leg: bool,
}

impl PastedSetup {
    /// A link and nothing else: the market opens as a pasted link does.
    pub fn link_only(&self) -> bool {
        self.legs.is_empty() && self.notes.is_empty()
    }
}

/// Read a pasted copy of one market. Only a missing link or an oversize
/// paste fails: lines it can't read are skipped with a note. Reading stops
/// at a second market's link.
pub fn parse(text: &str) -> Result<PastedSetup, PasteError> {
    // Line breaks count once: a browser may send a text box's as CRLF. A
    // lone CR is a byte like any other.
    if text.len() - text.matches("\r\n").count() > MAX_PASTE_BYTES {
        return Err(PasteError::TooLong);
    }
    let (link, url) = find_link(text).ok_or(PasteError::NoLink)?;
    let mut setup = PastedSetup { link, url, legs: Vec::new(), zone_on: false, notes: Vec::new(), unread_leg: false };
    let mut seen_link = false;
    // A Depth line belongs to the leg line right above it.
    let mut awaiting_settings = false;
    for (n, line) in text.lines().enumerate().map(|(i, l)| (i + 1, l.trim())).filter(|(_, l)| !l.is_empty()) {
        let links = line.to_ascii_lowercase().matches(LINK_MARK).count();
        if links > 0 {
            // A second link, on its own line or beside the first, starts
            // another market's copy.
            if seen_link || links > 1 || !setup.legs.is_empty() {
                setup.notes.push("Only the first market was read.".into());
                break;
            }
            seen_link = true;
            continue;
        }
        let body = line.strip_prefix('>').map_or(line, str::trim_start);
        if let Some(head) = line.strip_prefix("**`") {
            let leg = leg_line(head, n, &mut setup.notes);
            awaiting_settings = leg.is_some();
            match leg {
                Some(leg) => setup.legs.push(leg),
                None => {
                    setup.unread_leg = true;
                    setup.notes.push(format!("Line {n} couldn't be read."));
                }
            }
        } else if let Some(rest) = body.strip_prefix("Depth") {
            match setup.legs.last_mut().filter(|_| awaiting_settings) {
                Some(leg) => settings_line(rest, n, leg, &mut setup.notes),
                None => {
                    setup.unread_leg = true;
                    setup.notes.push(format!("Line {n} couldn't be read."));
                }
            }
            awaiting_settings = false;
        } else if let Some(on) = (body.starts_with("Rewards:") || body.starts_with("Zone:")).then(|| zone_part(body)) {
            match on {
                Some(on) => setup.zone_on = on,
                None => setup.notes.push(format!("Line {n}: the zone couldn't be read.")),
            }
        } else {
            // An amount or bold text is most likely a leg that lost its
            // opening "**`": treat it as a leg we couldn't read.
            setup.unread_leg |= line.contains('$') || line.contains("**");
            setup.notes.push(format!("Line {n} couldn't be read."));
        }
    }
    Ok(setup)
}

/// The first `polymarket.com/event/…` link and its URL: one slug is an event
/// (or a standalone market), two are an event and its market.
fn find_link(text: &str) -> Option<(MarketLink, String)> {
    // ASCII lowercasing keeps byte offsets, so `at` indexes `text` too.
    let at = text.to_ascii_lowercase().find(LINK_MARK)? + LINK_MARK.len();
    let path: String =
        text.get(at..)?.chars().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '/')).collect();
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let link = match segs.as_slice() {
        [event] if gamma_resolve::valid_slug(event) => MarketLink::Event((*event).to_string()),
        [event, market] if gamma_resolve::valid_slug(event) && gamma_resolve::valid_slug(market) => {
            MarketLink::Market((*market).to_string())
        }
        _ => return None,
    };
    Some((link, format!("https://polymarket.com/event/{}", segs.join("/"))))
}

/// A leg's first line after its opening "**`", line `n`:
/// "$150.00` ~ `333` Yes** @`45¢`", or "… Yes** _paused_" when not quoting.
fn leg_line(head: &str, n: usize, notes: &mut Vec<String>) -> Option<PastedLeg> {
    let (size, rest) = head.split_once('`')?;
    // The share count is shown only; the form takes the size in USD.
    let rest = match rest.strip_prefix(" ~ `") {
        Some(shares) => shares.split_once('`')?.1,
        None => rest,
    };
    let (label, state) = unescape_until_bold_end(rest)?;
    let side_label = label.trim().to_string();
    if side_label.is_empty() {
        return None;
    }
    let mut read = |what: &str, value: Option<Decimal>| {
        if value.is_none() {
            notes.push(format!("Line {n}: the {what} couldn't be read."));
        }
        value
    };
    let size_usd = read("size", usd(size));
    let state = state.trim();
    let bid_cents = match state.strip_prefix("@`").and_then(|p| p.strip_suffix("¢`")) {
        Some(price) => read("bid", plain_decimal(price)),
        // A leg not quoting shows its status or peg in italics instead.
        None => {
            if !(state.len() > 1 && state.starts_with('_') && state.ends_with('_')) {
                notes.push(format!("Line {n}: the status couldn't be read."));
            }
            None
        }
    };
    let size_rounded = size.trim().ends_with(['k', 'K', 'm', 'M']);
    Some(PastedLeg { side_label, size_usd, size_rounded, bid_cents, depth: None, auto_pause: None, expiry: None })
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

/// A leg's second line after "Depth", line `n`:
/// " **`$250.00`** · **`±5¢`** · expires <t:1796523505:R>".
fn settings_line(rest: &str, n: usize, leg: &mut PastedLeg, notes: &mut Vec<String>) {
    let mut parts = rest.split('·').map(|p| p.trim().trim_start_matches("**`").trim_end_matches("`**"));
    let (depth, vol, expires) = (parts.next(), parts.next(), parts.next());
    leg.depth = depth.and_then(|d| if d == "off" { Some(Depth::Off) } else { usd(d).map(Depth::Usd) });
    leg.auto_pause = vol.and_then(|v| match v {
        "vol off" => Some(AutoPause::Off),
        _ => v.strip_prefix('±').and_then(cents).map(AutoPause::Cents),
    });
    leg.expiry = expires.and_then(expiry);
    let read = [
        ("depth ahead", leg.depth.is_some()),
        ("auto-pause", leg.auto_pause.is_some()),
        ("expiry", leg.expiry.is_some()),
    ];
    notes.extend(read.iter().filter(|(_, ok)| !ok).map(|(what, _)| format!("Line {n}: the {what} couldn't be read.")));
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

/// "$150.00", "$4,512.37", or from older copies "$4.3k" or "$1.2M" (as
/// `dashboard::usd` writes them). Commas only group thousands, and never in
/// a compact amount.
fn usd(s: &str) -> Option<Decimal> {
    let t = s.trim().strip_prefix('$')?;
    let (num, scale) = match t.strip_suffix(['k', 'K']) {
        Some(n) => (n, dec!(1000)),
        None => match t.strip_suffix(['m', 'M']) {
            Some(n) => (n, dec!(1000000)),
            None => (t, dec!(1)),
        },
    };
    let (int, frac) = num.split_once('.').unwrap_or((num, ""));
    let mut groups = int.split(',');
    let first = groups.next().unwrap_or_default();
    let grouped =
        !int.contains(',') || (scale == dec!(1) && (1..=3).contains(&first.len()) && groups.all(|g| g.len() == 3));
    if !grouped || frac.contains(',') {
        return None;
    }
    plain_decimal(&num.replace(',', ""))?.checked_mul(scale)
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
    ok.then(|| s.parse::<Decimal>().ok()).flatten()
}

// ── Filling the form ─────────────────────────────────────────────────────────

/// Start farming's starting values from a paste, checked against one market.
#[derive(Debug, Clone)]
pub struct Prefill {
    /// The copied outcome, when it is one of this market's.
    pub side: Option<usize>,
    pub both: bool,
    /// The copied bid in price units, on this market's tick.
    pub bid: Option<Decimal>,
    /// The owner's defaults with every copied value that passed the form's
    /// rules; no size when the copied one couldn't be used.
    pub form: FormDefaults,
    /// The copied zone switch; `None` when no setup values were applied.
    pub zone_on: Option<bool>,
    /// What was filled in, for the note box.
    pub filled: Vec<String>,
    /// What couldn't be read or used.
    pub notes: Vec<String>,
}

/// The owner's defaults, unchanged, with `notes` on why.
pub fn unapplied(defaults: &FormDefaults, notes: Vec<String>) -> Prefill {
    Prefill { side: None, both: false, bid: None, form: defaults.clone(), zone_on: None, filled: Vec::new(), notes }
}

/// The form a paste fills on `mr`. Legs copied from another market are never
/// applied. Every value goes through the same rules as a typed form; one that
/// fails keeps the default and gets a note, except the size, which is left
/// empty with the reason in `form.size_unusable`. Both legs with the same settings
/// fill Both sides with their sizes summed; legs that differ fill the first
/// leg only.
pub fn prefill(setup: &PastedSetup, mr: &MarketRef, defaults: &FormDefaults, now: DateTime<Utc>) -> Prefill {
    if setup.link.slug() != mr.market_slug {
        return unapplied(defaults, vec![SETUP_UNAPPLIED.into()]);
    }
    let Some(first) = setup.legs.first() else {
        let mut none = unapplied(defaults, setup.notes.clone());
        // A leg was copied, at some size we can't see: don't offer the default.
        if setup.unread_leg {
            none.form.size_unusable = Some("The copied leg couldn't be read, so its size wasn't filled in.".into());
        }
        return none;
    };
    let mut fill =
        Filler { form: defaults.clone(), filled: Vec::new(), notes: setup.notes.clone(), size_unusable: None };
    let side = outcome_index(mr, &first.side_label);
    match side.and_then(|i| mr.outcomes.get(i)) {
        Some(outcome) => fill.filled.push(outcome.clone()),
        None => fill.notes.push(
            "The copied outcome doesn't match one of this market's outcomes, so the outcome and bid weren't filled in."
                .into(),
        ),
    }
    let both = both_sides(setup, mr, side, &mut fill.notes);
    if both {
        fill.filled.push("Both sides".into());
    }
    match first.size_usd {
        Some(size) => fill_size(&mut fill, size, first.size_rounded, both),
        // The parser's note names the line; this one goes beside the box.
        None => fill.size_unusable = Some("The copied size couldn't be read.".into()),
    }
    match first.depth {
        Some(Depth::Off) => fill.set("Depth ahead off".into(), |f| f.min_depth_usd = dec!(0)),
        Some(Depth::Usd(v)) => fill.set(format!("Depth ahead {}", usd_unrounded(v, false)), |f| f.min_depth_usd = v),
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
    // Set last: every `Filler::set` checks the form with a size in it.
    let form = FormDefaults { size_unusable: fill.size_unusable, ..fill.form };
    Prefill { side, both, bid, form, zone_on: Some(setup.zone_on), filled: fill.filled, notes: fill.notes }
}

impl Prefill {
    /// The zone checkbox's starting state. On a market you already farm the
    /// switch is shared with your legs there, so a paste doesn't flip it.
    pub fn zone_checked(&mut self, farming: bool, current: bool) -> bool {
        let Some(pasted) = self.zone_on else { return current };
        if !farming {
            self.filled.push(format!("Reward-zone fallback {}", on_off(pasted)));
            return pasted;
        }
        if pasted != current {
            self.notes.push(format!(
                "The copy has the reward-zone fallback {}; yours stays {} because your legs here share it.",
                on_off(pasted),
                on_off(current)
            ));
        }
        current
    }

    /// A warning when the copied bid is at or above today's best bid on its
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
    /// Why the copied size wasn't used: the size box is left empty.
    size_unusable: Option<String>,
}

impl Filler {
    /// Apply one copied value if the whole form still passes the rules saved
    /// defaults meet (Start farming's own plus the form inputs' limits);
    /// otherwise keep the default and say why.
    fn set(&mut self, what: String, change: impl FnOnce(&mut FormDefaults)) {
        if let Err(e) = self.try_set(&what, change) {
            self.notes.push(format!("{what} wasn't filled in: {e}"));
        }
    }

    /// [`Self::set`] that leaves the refusal to the caller.
    fn try_set(&mut self, what: &str, change: impl FnOnce(&mut FormDefaults)) -> Result<(), String> {
        let mut next = self.form.clone();
        change(&mut next);
        self.form = FormDefaults::from_fields(&next.to_fields())?;
        self.filled.push(what.into());
        Ok(())
    }
}

/// The copied size (each leg's), summed for Both sides. A size the form
/// would refuse leaves the size box empty rather than keeping the default:
/// a default nobody chose could be far more than the copy meant.
fn fill_size(fill: &mut Filler, size: Decimal, rounded: bool, both: bool) {
    // Summed before the ticket's rules: two $5.005 legs are a $10.01 ticket.
    let total = if both { size.checked_mul(dec!(2)) } else { Some(size) };
    let total = total.ok_or_else(|| "both sides together are too large.".to_string());
    let rounded = if rounded { " (rounded in the copy)" } else { "" };
    let filled = total.and_then(|total| {
        fill.try_set(&format!("Size {}{rounded}", usd_unrounded(total, false)), |f| f.order_size = total)
    });
    if let Err(e) = filled {
        let why = format!("The size wasn't filled in: {e}");
        fill.notes.push(why.clone());
        fill.size_unusable = Some(why);
    }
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
    let plural = if n == 1 { "" } else { "s" };
    let shown = format!("Expires in {n} {}{plural}", if unit == "d" { "day" } else { "hour" });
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
    let why = if !first.same_settings(second) {
        "have different settings"
    } else if side.is_none() || other.is_none() || side == other {
        "aren't this market's two outcomes"
    } else {
        // Start places the second leg at the first one's distance, so a
        // copied second bid is never used, even an equal one.
        if second.bid_cents.is_some() {
            notes.push("Both sides use one bid distance; the second leg's bid was not used.".into());
        }
        return true;
    };
    notes.push(format!("The two legs {why}, so only the first one was filled in."));
    false
}

/// The copied bid in price units if the form would take it on `mr`.
fn bid(leg: &PastedLeg, mr: &MarketRef, fill: &mut Filler) -> Option<Decimal> {
    let Some(c) = leg.bid_cents else {
        fill.notes.push("The copied leg wasn't live, so there's no bid to copy: pick one.".into());
        return None;
    };
    match input::price_cents(&c.to_string()).and_then(|p| input::on_tick(p, mr.tick_size, "The bid")) {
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

/// The outcome named `label`: the one exact match, else the one match
/// ignoring case; `None` when there is no such single outcome.
fn outcome_index(mr: &MarketRef, label: &str) -> Option<usize> {
    let only = |matches: &dyn Fn(&str) -> bool| {
        let mut found = mr.outcomes.iter().enumerate().filter(|(_, o)| matches(o.trim())).map(|(i, _)| i);
        match (found.next(), found.next()) {
            (Some(i), None) => Some(i),
            _ => None,
        }
    };
    only(&|o| o == label).or_else(|| only(&|o| o.eq_ignore_ascii_case(label)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINK: &str = "```https://polymarket.com/event/next-french-presidential-election/will-marine-le-pen-win```";

    fn leg(label: &str, bid: Option<Decimal>) -> PastedLeg {
        PastedLeg {
            side_label: label.into(),
            size_usd: Some(dec!(150)),
            size_rounded: false,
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
        PastedSetup {
            link: MarketLink::Market("m".into()),
            url: "https://polymarket.com/event/e/m".into(),
            legs,
            zone_on: false,
            notes: Vec::new(),
            unread_leg: false,
        }
    }

    fn fill_at(legs: Vec<PastedLeg>, tick: Decimal, now: DateTime<Utc>) -> Prefill {
        prefill(&setup(legs), &market(tick), &FormDefaults::default(), now)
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
                size_rounded: true,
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
        assert_eq!(s.notes[0], "Line 1 couldn't be read.");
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
        let f = prefill(&setup(vec![]), &market(dec!(0.01)), &FormDefaults::default(), Utc::now());
        assert!(f.filled.is_empty() && f.notes.is_empty() && f.zone_on.is_none() && f.bid.is_none());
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
        // Under a cent is refused too.
        let f = fill(vec![PastedLeg { size_usd: Some(dec!(0.005)), ..leg("Yes", None) }], dec!(0.01));
        assert_eq!(f.form.order_size, d.order_size);
        // $600k a side is fine alone, but both sides would total $1.2M.
        let big = || PastedLeg { size_usd: Some(dec!(600000)), ..leg("Yes", None) };
        let f = fill(vec![big(), PastedLeg { side_label: "No".into(), ..big() }], dec!(0.01));
        assert!(f.both && f.form.order_size == d.order_size, "{:?}", f.form);
    }

    /// A copied size under a dollar is a size Start takes, so it fills.
    #[test]
    fn a_size_under_a_dollar_fills() {
        let f = fill(vec![PastedLeg { size_usd: Some(dec!(0.05)), ..leg("Yes", None) }], dec!(0.01));
        assert_eq!((f.form.order_size, f.form.size()), (dec!(0.05), "0.05".to_string()));
        assert!(f.filled.contains(&"Size $0.05".to_string()), "{:?}", f.filled);
    }

    /// A copied size that can't be used leaves the size box empty, so Start
    /// can't go at a size nobody chose; the reason goes beside the box.
    #[test]
    fn a_size_that_cant_be_used_leaves_the_size_box_empty() {
        let cases = [
            (Some(dec!(1000001)), "The size wasn't filled in: Order size must be a dollar amount"),
            (Some(dec!(0.005)), "The size wasn't filled in: Order size must be a dollar amount"),
            (None, "The copied size couldn't be read."),
        ];
        for (size, why) in cases {
            let f = fill(vec![PastedLeg { size_usd: size, ..leg("Yes", Some(dec!(45))) }], dec!(0.01));
            assert_eq!(f.form.size(), "", "{size:?}");
            assert!(f.form.size_unusable.as_deref().is_some_and(|n| n.starts_with(why)), "{size:?}: {:?}", f.form);
            // Everything else still fills.
            assert_eq!((f.form.min_depth_usd, f.bid), (dec!(250), Some(dec!(0.45))), "{size:?}");
        }
        let big = || PastedLeg { size_usd: Some(dec!(600000)), ..leg("Yes", None) };
        let f = fill(vec![big(), PastedLeg { side_label: "No".into(), ..big() }], dec!(0.01));
        assert_eq!(f.form.size(), "", "both sides together are over the limit");
        let f = fill(vec![leg("Yes", None)], dec!(0.01));
        assert_eq!((f.form.size(), f.form.size_unusable), ("150".to_string(), None));
    }

    /// A leg line that is there but can't be read has a size nobody can
    /// see: Size stays empty. A link alone still opens with the defaults.
    #[test]
    fn an_unreadable_leg_line_leaves_the_size_box_empty() {
        let open =
            |text: &str| prefill(&parse(text).unwrap(), &market(dec!(0.01)), &FormDefaults::default(), Utc::now());
        for broken in ["**`$0.05` Yes", "**`$0.05`", "**`"] {
            let f = open(&format!("```https://polymarket.com/event/e/m```\n{broken}"));
            assert_eq!(f.form.size(), "", "{broken}");
            assert_eq!(
                f.form.size_unusable.as_deref(),
                Some("The copied leg couldn't be read, so its size wasn't filled in."),
                "{broken}"
            );
            assert!(f.notes.contains(&"Line 2 couldn't be read.".to_string()), "{:?}", f.notes);
        }
        let f = open("```https://polymarket.com/event/e/m```\n> Zone: **yes**");
        assert_eq!((f.form.size(), f.form.size_unusable), ("100".to_string(), None), "no leg line at all");
        let f = open("```https://polymarket.com/event/e/m```");
        assert_eq!((f.form.size(), f.form.size_unusable), ("100".to_string(), None), "a link alone");
    }

    /// Any line that looks like part of a leg (an amount, a Depth line)
    /// means a leg was copied, even when its opening "**`" is lost. Other
    /// chat around the link doesn't.
    #[test]
    fn a_damaged_leg_without_its_opening_leaves_the_size_box_empty() {
        let open = |rest: &str| {
            let text = format!("```https://polymarket.com/event/e/m```\n{rest}");
            prefill(&parse(&text).unwrap(), &market(dec!(0.01)), &FormDefaults::default(), Utc::now())
        };
        for broken in [
            "*$0.05 Yes** _paused_\n> Depth **`$250.00`** · **`±5¢`** · no expiry",
            "*$0.05 Yes** _paused_",
            "> Depth **`off`** · **`vol off`** · no expiry",
            "$0.05 Yes",
        ] {
            let f = open(broken);
            assert_eq!(f.form.size(), "", "{broken}");
            assert_eq!(
                f.form.size_unusable.as_deref(),
                Some("The copied leg couldn't be read, so its size wasn't filled in."),
                "{broken}"
            );
        }
        let f = open("hey, try this one\n> Zone: **no**");
        assert_eq!((f.form.size(), f.form.size_unusable), ("100".to_string(), None), "chat, no leg");
    }

    /// Both sides legs are summed before the ticket's whole-cent rule: two
    /// $5.005 legs are the $10.01 ticket they came from. One alone isn't a
    /// size the ticket takes.
    #[test]
    fn both_sides_sum_before_the_whole_cent_rule() {
        let half = || PastedLeg { size_usd: Some(dec!(5.005)), ..leg("Yes", None) };
        let f = fill(vec![half(), PastedLeg { side_label: "No".into(), ..half() }], dec!(0.01));
        assert!(f.both);
        assert_eq!((f.form.size(), f.form.size_unusable), ("10.01".to_string(), None));
        let f = fill(vec![half()], dec!(0.01));
        assert_eq!(f.form.size(), "");
        assert!(f.form.size_unusable.as_deref().is_some_and(|n| n.contains("whole cents")), "{:?}", f.form);
    }

    /// Only a short amount ("$1.1k") was rounded by the copy; an exact one
    /// of the same size wasn't.
    #[test]
    fn only_a_short_size_is_called_rounded() {
        let filled = |size: &str| {
            let text = format!("```https://polymarket.com/event/e/m```\n**`{size}` Yes** _paused_");
            prefill(&parse(&text).unwrap(), &market(dec!(0.01)), &FormDefaults::default(), Utc::now()).filled
        };
        assert!(filled("$1,050.00").contains(&"Size $1,050".to_string()), "{:?}", filled("$1,050.00"));
        assert!(filled("$1050.00").contains(&"Size $1,050".to_string()), "{:?}", filled("$1050.00"));
        assert!(filled("$1.1k").contains(&"Size $1,100 (rounded in the copy)".to_string()), "{:?}", filled("$1.1k"));
    }

    #[test]
    fn an_unknown_outcome_fills_no_side_or_bid() {
        let f = fill(vec![leg("Maybe", Some(dec!(45)))], dec!(0.01));
        assert_eq!((f.side, f.bid, f.form.order_size), (None, None, dec!(150)));
        assert!(f.notes[0].contains("doesn't match one of this market's outcomes"), "{:?}", f.notes);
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
        let pasted = |zone_on| Prefill { zone_on: Some(zone_on), ..fill(vec![leg("Yes", Some(dec!(45)))], dec!(0.01)) };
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

    /// Two farms pasted together: only the first market's legs and zone are read.
    #[test]
    fn two_copies_read_the_first_market_only() {
        let text = "```https://polymarket.com/event/a/m```\n\
            **`$100.00` Yes** @`45¢`\n\
            > Depth **`off`** · **`vol off`** · no expiry\n\
            > Zone: **no**\n\n\
            ```https://polymarket.com/event/b/other```\n\
            **`$100.00` No** @`30¢`\n\
            > Depth **`off`** · **`vol off`** · no expiry\n\
            > Zone: **yes**";
        let s = parse(text).unwrap();
        assert_eq!(s.link, MarketLink::Market("m".into()));
        assert_eq!(s.legs.len(), 1, "{s:?}");
        assert_eq!(s.legs[0].side_label, "Yes");
        assert!(!s.zone_on, "the second market's zone");
        assert_eq!(s.notes, ["Only the first market was read."]);
        let f = prefill(&s, &market(dec!(0.01)), &FormDefaults::default(), Utc::now());
        assert_eq!((f.both, f.form.order_size), (false, dec!(100)));
    }

    /// Two links on one line are two markets too: nothing after them is read.
    #[test]
    fn two_links_on_one_line_read_no_legs() {
        let text = "```https://polymarket.com/event/a``` https://polymarket.com/event/b/other\n\
            **`$100.00` Yes** @`45¢`\n\
            > Depth **`off`** · **`vol off`** · no expiry";
        let s = parse(text).unwrap();
        assert_eq!(s.link, MarketLink::Event("a".into()));
        assert!(s.legs.is_empty(), "{s:?}");
        assert_eq!(s.notes, ["Only the first market was read."]);
    }

    /// Only a CRLF pair counts as one byte; a lone CR counts like any byte.
    #[test]
    fn only_crlf_pairs_count_once_toward_the_limit() {
        let link = "https://polymarket.com/event/a/m";
        let fill = |sep: &str| format!("{link}{}", sep.repeat((MAX_PASTE_BYTES - link.len()) / sep.len() + 1));
        assert_eq!(parse(&fill("\r")), Err(PasteError::TooLong));
        assert!(parse(&format!("{link}{}", "\r\n".repeat(MAX_PASTE_BYTES - link.len()))).is_ok());
        assert_eq!(
            parse(&format!("{link}{}", "\r\n".repeat(MAX_PASTE_BYTES - link.len() + 1))),
            Err(PasteError::TooLong)
        );
    }

    /// Commas only group thousands; anything else is unreadable, with a note.
    #[test]
    fn commas_must_group_thousands() {
        for good in ["$1,325.35", "$4,300", "$1,000,000", "$999"] {
            assert!(usd(good).is_some(), "{good}");
        }
        for bad in ["$4,3k", "$43,00", "$1,0000", "$,100", "$1.2,3", "$1,,000", "$1,000k"] {
            assert_eq!(usd(bad), None, "{bad}");
        }
        let s = parse(&format!("{LINK}\n**`$4,3k` Yes** _paused_")).unwrap();
        assert_eq!(s.legs[0].size_usd, None);
        assert_eq!(s.notes, ["Line 2: the size couldn't be read."]);
    }

    /// Each copied amount meets the money bound before Both sides sums it,
    /// and a refused size always says so.
    #[test]
    fn an_oversized_amount_is_refused_before_summing() {
        let huge = || PastedLeg { size_usd: Some(Decimal::MAX), ..leg("Yes", Some(dec!(45))) };
        let f = fill(vec![huge(), PastedLeg { side_label: "No".into(), ..huge() }], dec!(0.01));
        assert_eq!(f.form.order_size, FormDefaults::default().order_size);
        assert!(f.notes.iter().any(|n| n.starts_with("The size wasn't filled in")), "{:?}", f.notes);
    }

    /// A unique exact match wins, then a unique case-insensitive one;
    /// otherwise no outcome and no bid, with a note.
    #[test]
    fn outcome_prefers_a_unique_exact_match() {
        let mr = MarketRef { outcomes: vec!["Up".into(), "UP".into()], ..market(dec!(0.01)) };
        let open = |label: &str| {
            let s = setup(vec![leg(label, Some(dec!(45)))]);
            prefill(&s, &mr, &FormDefaults::default(), Utc::now())
        };
        assert_eq!((open("UP").side, open("UP").bid), (Some(1), Some(dec!(0.45))));
        assert_eq!(open("Up").side, Some(0));
        let f = open("up");
        assert_eq!((f.side, f.bid), (None, None));
        assert!(f.notes.iter().any(|n| n.contains("outcome")), "{:?}", f.notes);
    }

    #[test]
    fn both_sides_notes_an_unused_second_bid() {
        let f = fill(vec![leg("Yes", Some(dec!(45))), leg("No", Some(dec!(52)))], dec!(0.01));
        assert!(f.both);
        assert!(f.notes.contains(&"Both sides use one bid distance; the second leg's bid was not used.".to_string()));
        let f = fill(vec![leg("Yes", None), leg("No", None)], dec!(0.01));
        assert!(f.both && !f.notes.iter().any(|n| n.contains("bid distance")), "{:?}", f.notes);
    }

    /// Equal copied bids still sit at different distances once placed.
    #[test]
    fn both_sides_notes_an_equal_second_bid_too() {
        let f = fill(vec![leg("Yes", Some(dec!(45))), leg("No", Some(dec!(45)))], dec!(0.01));
        assert!(f.both && f.notes.iter().any(|n| n.contains("bid distance")), "{:?}", f.notes);
    }

    /// Notes name a line or a field, never the pasted text.
    #[test]
    fn notes_name_lines_not_pasted_text() {
        let s = parse(&format!("hey, try this\n{LINK}\n**`$1x` Yes** @`4z¢`\n> Depth **`lots`** · **`±q¢`** · soon"))
            .unwrap();
        assert_eq!(
            s.notes,
            [
                "Line 1 couldn't be read.",
                "Line 3: the size couldn't be read.",
                "Line 3: the bid couldn't be read.",
                "Line 4: the depth ahead couldn't be read.",
                "Line 4: the auto-pause couldn't be read.",
                "Line 4: the expiry couldn't be read.",
            ]
        );
    }

    /// A browser may send a box's line breaks as CRLF: they count once.
    #[test]
    fn line_breaks_count_once_toward_the_limit() {
        let lines = format!("{LINK}\n{}", "x\n".repeat((MAX_PASTE_BYTES - LINK.len() - 1) / 2));
        assert!(lines.len() <= MAX_PASTE_BYTES);
        assert!(parse(&lines.replace('\n', "\r\n")).is_ok());
    }

    /// Legs copied from one market are never applied to another.
    #[test]
    fn a_setup_is_never_applied_to_another_market() {
        let s = PastedSetup { link: MarketLink::Event("other".into()), ..setup(vec![leg("Yes", Some(dec!(45)))]) };
        let f = prefill(&s, &market(dec!(0.01)), &FormDefaults::default(), Utc::now());
        assert_eq!((f.side, f.bid, f.both), (None, None, false));
        assert_eq!(f.form, FormDefaults::default());
        assert!(f.filled.is_empty() && f.notes.iter().any(|n| n.contains("wasn't applied")), "{:?}", f.notes);
    }
}

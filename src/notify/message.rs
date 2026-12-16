use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{json, Value};

use crate::types::{AlertKind, AlertLevel, Attention};

// Discord's limits, counted in UTF-16 units so astral characters cannot push
// a payload over them.
const MAX_EMBEDS: usize = 10;
/// Title, description, footer and fields of all embeds in one message together.
const MAX_TOTAL: usize = 6000;
const MAX_TITLE: usize = 256;
const MAX_DESCRIPTION: usize = 4096;
const MAX_FOOTER: usize = 2048;
const MAX_FIELD_NAME: usize = 256;
const MAX_FIELD_VALUE: usize = 1024;
const MAX_FIELDS: usize = 25;

const GREEN: u32 = 0x23A55A;
const YELLOW: u32 = 0xF0B232;
const RED: u32 = 0xF23F43;
const BLUE: u32 = 0x5865F2;
const GREY: u32 = 0x80848E;

/// Discord rejects a field with an empty name or value, and with it the
/// whole message: a blank part shows as a zero-width space instead.
const BLANK: &str = "\u{200b}";

/// An alert that has already passed the caller's notification filters,
/// ready to show as one Discord embed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outgoing {
    pub ts: DateTime<Utc>,
    pub level: AlertLevel,
    pub kind: AlertKind,
    /// A problem told before has cleared ([`crate::types::Alert::resolves`]).
    pub resolves: bool,
    /// "Auto-paused", "Order filled", "Bot started".
    pub title: String,
    /// May be empty.
    pub detail: String,
    pub market: Option<MarketRef>,
    /// Shown inline, three per row (the daily summary); empty otherwise.
    pub fields: Vec<(String, String)>,
}

/// The market an alert is about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarketRef {
    pub label: String,
    /// The outcome the leg trades, e.g. "Yes".
    pub side: Option<String>,
    /// The market's page on the owner's dashboard.
    pub url: Option<String>,
}

impl Outgoing {
    /// For any alert without structure: title and detail split from its text.
    ///
    /// A first line "Head · Label" gives the title Head and the market Label;
    /// "Head · Label: BUY …" also starts the detail with "BUY …". Market
    /// questions can hold ": " and " · " themselves, so the title ends at the
    /// first " · " and the label at the last ": " followed by the word BUY or
    /// SELL, which only our own text puts there. The daily summary is not
    /// about a market, so its first line stays whole. Otherwise the first line
    /// is the title and the other lines are the detail.
    ///
    /// A title too long for the embed would lose its end, which is often the
    /// point (an exchange error, a count): it stays the title, cut there, and
    /// is also shown whole as the first line of the detail.
    pub fn from_text(ts: DateTime<Utc>, level: AlertLevel, kind: AlertKind, text: &str) -> Self {
        let (first, rest) = text.split_once('\n').unwrap_or((text, ""));
        let head_and_label = match kind {
            AlertKind::Summary => None,
            _ => first.split_once(" · ").filter(|(head, label)| !head.is_empty() && !label.is_empty()),
        };
        let (title, market, detail) = match head_and_label {
            Some((head, tail)) => {
                let (label, lead) = split_order_side(tail);
                let market = MarketRef { label: label.to_owned(), side: None, url: None };
                let detail = match (lead.is_empty(), rest.is_empty()) {
                    (true, _) => rest.to_owned(),
                    (false, true) => lead.to_owned(),
                    (false, false) => format!("{lead}\n{rest}"),
                };
                (head, Some(market), detail)
            }
            None => (first, None, rest.to_owned()),
        };
        let detail = match (escape_markdown(title).encode_utf16().count() > MAX_TITLE, detail.is_empty()) {
            (false, _) => detail,
            (true, true) => title.to_owned(),
            (true, false) => format!("{title}\n{detail}"),
        };
        Self { ts, level, kind, resolves: false, title: title.to_owned(), detail, market, fields: Vec::new() }
    }
}

/// Split "Label: BUY …" at the last ": " followed by the word BUY or SELL.
fn split_order_side(tail: &str) -> (&str, &str) {
    let is_side = |after: &str| {
        ["BUY", "SELL"]
            .iter()
            .any(|word| after.strip_prefix(word).is_some_and(|next| !next.starts_with(|c: char| c.is_alphanumeric())))
    };
    for (at, sep) in tail.rmatch_indices(": ") {
        let after = &tail[at + sep.len()..];
        if is_side(after) {
            return (&tail[..at], after);
        }
    }
    (tail, "")
}

/// The embed's stripe: the app's colour for the alert's [`Attention`], and
/// blue for a summary, news from Polyfarmer rather than an event. Anything
/// that needs the owner is red, a summary included.
fn colour(item: &Outgoing) -> u32 {
    match (item.kind, Attention::of_resolving(item.kind, item.level, item.resolves)) {
        (_, Attention::Action) => RED,
        (AlertKind::Summary, _) => BLUE,
        (_, Attention::HeadsUp) => YELLOW,
        (_, Attention::Resolved) => GREEN,
        (_, Attention::Routine) => GREY,
    }
}

fn payload(content: Option<String>, embeds: Vec<Value>) -> String {
    let mut body = json!({"username": "Polyfarmer", "allowed_mentions": {"parse": []}, "embeds": embeds});
    if let Some(content) = content {
        body["content"] = Value::String(content);
    }
    body.to_string()
}

/// The Discord request body of the Settings page's test message.
pub(super) fn test_message(ts: DateTime<Utc>) -> String {
    let item = Outgoing {
        ts,
        level: AlertLevel::Info,
        // Blue, like the summary: news from Polyfarmer, not a problem.
        kind: AlertKind::Summary,
        resolves: false,
        title: "Polyfarmer test message".into(),
        detail: "Notifications are working.".into(),
        market: None,
        fields: Vec::new(),
    };
    payload(None, vec![embed(&item).0])
}

/// Render alerts in order as Discord request bodies, one embed each,
/// splitting between embeds, after a note of `dropped` alerts if any.
pub(super) fn batch(items: &[Outgoing], dropped: u32) -> Vec<String> {
    let mut note = (dropped > 0).then(|| format!("{dropped} alerts were dropped (too many at once)."));
    let mut messages = Vec::new();
    let mut embeds = Vec::new();
    let mut size = 0;
    for item in items {
        let (embed, units) = embed(item);
        // One embed alone always fits: `embed` keeps it within MAX_TOTAL.
        if embeds.len() == MAX_EMBEDS || size + units > MAX_TOTAL {
            messages.push(payload(note.take(), std::mem::take(&mut embeds)));
            size = 0;
        }
        embeds.push(embed);
        size += units;
    }
    if !embeds.is_empty() || note.is_some() {
        messages.push(payload(note, embeds));
    }
    messages
}

/// One embed and the UTF-16 units it counts towards [`MAX_TOTAL`], which it
/// never exceeds: each part is cut to its own limit and to what is left.
fn embed(item: &Outgoing) -> (Value, usize) {
    let mut left = MAX_TOTAL;
    let side = item.market.as_ref().and_then(|market| market.side.as_deref());
    // Discord shows footer text as it is, without Markdown: an escape would show.
    let footer = match side {
        Some(side) => format!("{side} · Polyfarmer"),
        None => "Polyfarmer".to_owned(),
    };
    let (footer, units) = clip(&footer, MAX_FOOTER.min(left));
    left -= units;
    let (title, units) = clip(&escape_markdown(&item.title), MAX_TITLE.min(left));
    left -= units;
    let (description, units) = description(item, MAX_DESCRIPTION.min(left));
    left -= units;
    let mut fields = Vec::new();
    for (name, value) in item.fields.iter().take(MAX_FIELDS) {
        // A field needs at least one unit for its name and one for its value.
        if left < 2 {
            break;
        }
        let (name, units) = clip(&escape_or_blank(name), MAX_FIELD_NAME.min(left - 1));
        left -= units;
        let (value, units) = clip(&escape_or_blank(value), MAX_FIELD_VALUE.min(left));
        left -= units;
        fields.push(json!({"name": name, "value": value, "inline": true}));
    }

    let mut embed = json!({
        "color": colour(item),
        "footer": {"text": footer},
        "timestamp": item.ts.to_rfc3339_opts(SecondsFormat::Secs, true),
    });
    if !title.is_empty() {
        embed["title"] = Value::String(title);
    }
    if !description.is_empty() {
        embed["description"] = Value::String(description);
    }
    if !fields.is_empty() {
        embed["fields"] = Value::Array(fields);
    }
    (embed, MAX_TOTAL - left)
}

/// The market line (its label, linked when there is a url), then the detail
/// on the next line, within `limit` units. The label is cut on its own, so a
/// long detail can't cut the link in half.
fn description(item: &Outgoing, limit: usize) -> (String, usize) {
    let detail = escape_markdown(&item.detail);
    let Some(market) = item.market.as_ref().filter(|market| !market.label.is_empty()) else {
        return clip(&detail, limit);
    };
    // "[" + label + "](" + url + ")", when at least one unit of label fits.
    let link = market
        .url
        .as_deref()
        .map(link_safe)
        .map(|url| {
            let extra = url.encode_utf16().count() + 4;
            (url, extra)
        })
        .filter(|(_, extra)| *extra < limit);
    let (mut text, mut units) = match link {
        Some((url, extra)) => {
            let (label, units) = clip(&link_label(&market.label), limit - extra);
            (format!("[{label}]({url})"), units + extra)
        }
        None => clip(&escape_markdown(&market.label), limit),
    };
    // The newline takes one unit; the detail needs at least one more.
    if !detail.is_empty() && limit - units >= 2 {
        let (detail, detail_units) = clip(&detail, limit - units - 1);
        text.push('\n');
        text.push_str(&detail);
        units += 1 + detail_units;
    }
    (text, units)
}

/// Percent-encode what could end a Markdown link early: parentheses and whitespace.
fn link_safe(url: &str) -> String {
    let mut out = String::with_capacity(url.len());
    for c in url.chars() {
        if matches!(c, '(' | ')') || c.is_whitespace() {
            let mut bytes = [0; 4];
            for byte in c.encode_utf8(&mut bytes).bytes() {
                out.push_str(&format!("%{byte:02X}"));
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Shows as nothing and joins its neighbours: Discord's mention and URL rules
/// no longer match across it, and no line break falls there.
const WORD_JOINER: char = '\u{2060}';

/// A market title made safe for a masked link's label without backslashes,
/// which Discord shows there as they are. Brackets, which could end the label
/// or start a link, and the marks that format or hide text become lookalikes.
/// A word joiner after "<", "@" and the colon of "://" stops mentions,
/// autolinks and the plain-text fallback Discord uses for a label holding a
/// URL, and leaves the text looking the same. Everything else, "( )" included,
/// can't leave the label and shows as written.
fn link_label(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (at, c) in text.char_indices() {
        out.push(match c {
            '[' => '［',
            ']' => '］',
            '\\' => '⧵',
            '*' => '∗',
            '_' => '＿',
            '~' => '∼',
            '`' => 'ˋ',
            '|' => 'ǀ',
            c => c,
        });
        if matches!(c, '<' | '@') || (c == ':' && text[at + 1..].starts_with("//")) {
            out.push(WORD_JOINER);
        }
    }
    out
}

/// Discord counts a field part of only whitespace as empty, and rejects it.
fn escape_or_blank(text: &str) -> String {
    if text.trim().is_empty() {
        BLANK.to_owned()
    } else {
        escape_markdown(text)
    }
}

/// Alert text can carry market titles and exchange errors, which aren't ours:
/// show their Markdown literally so they can't add links or formatting.
/// Quote, heading and list marks only act at the start of a line, so they are
/// escaped only there. Discord links a bare or <bracketed> URL by itself, so
/// the colon of each "://" is escaped too: the text shows the same, unlinked.
fn escape_markdown(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut line_start = true;
    for (at, c) in text.char_indices() {
        let block = line_start && matches!(c, '>' | '#' | '-');
        let scheme = c == ':' && text[at + 1..].starts_with("//");
        if block || scheme || matches!(c, '\\' | '*' | '_' | '~' | '`' | '|' | '[' | ']' | '(' | ')') {
            out.push('\\');
        }
        out.push(c);
        line_start = c == '\n' || (line_start && c.is_whitespace());
    }
    out
}

/// Cut escaped `text` to at most `limit` UTF-16 units, ending in "…" when
/// cut. Returns the text and its units.
fn clip(text: &str, limit: usize) -> (String, usize) {
    if limit == 0 {
        return (String::new(), 0);
    }
    let (mut kept, mut units, truncated) = fit(text, limit);
    if !truncated {
        return (kept.to_owned(), units);
    }
    // A cut between a backslash and the character it escapes would escape
    // the ellipsis instead.
    let trailing = kept.len() - kept.trim_end_matches('\\').len();
    if trailing % 2 == 1 {
        kept = &kept[..kept.len() - 1];
        units -= 1;
    }
    (format!("{kept}…"), units + 1)
}

fn fit(text: &str, budget: usize) -> (&str, usize, bool) {
    let mut used = 0;
    let mut tail = (0, 0);
    for (i, c) in text.char_indices() {
        if used + c.len_utf16() > budget {
            // If the budget was filled exactly, remove the last whole character for the ellipsis.
            let (end, units) = if used == budget { tail } else { (i, used) };
            return (&text[..end], units, true);
        }
        tail = (i, used);
        used += c.len_utf16();
    }
    (text, used, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TS: &str = "1970-01-01T01:02:03Z";
    const LINK: &str = "http://127.0.0.1:8080/markets/view?slug=fed-cut";

    fn ts() -> DateTime<Utc> {
        DateTime::from_timestamp(3723, 0).unwrap()
    }

    fn alert(text: impl AsRef<str>) -> Outgoing {
        Outgoing::from_text(ts(), AlertLevel::Warn, AlertKind::Engine, text.as_ref())
    }

    fn with_detail(title: &str, detail: impl Into<String>) -> Outgoing {
        Outgoing { title: title.into(), detail: detail.into(), ..alert("") }
    }

    fn parse(body: &str) -> Value {
        serde_json::from_str(body).unwrap()
    }

    fn embeds(body: &str) -> Vec<Value> {
        parse(body)["embeds"].as_array().unwrap().clone()
    }

    fn units(text: &str) -> usize {
        text.encode_utf16().count()
    }

    /// What Discord counts towards the 6000 of a message.
    fn message_units(body: &str) -> usize {
        embeds(body)
            .iter()
            .map(|embed| {
                let text = |value: &Value| value.as_str().map_or(0, units);
                let fields = embed["fields"]
                    .as_array()
                    .map_or(0, |fields| fields.iter().map(|field| text(&field["name"]) + text(&field["value"])).sum());
                text(&embed["title"]) + text(&embed["description"]) + text(&embed["footer"]["text"]) + fields
            })
            .sum()
    }

    #[test]
    fn messages_keep_mentions_literal_and_disable_all_pings() {
        let messages = batch(&[alert("@everyone <@123>")], 0);
        assert_eq!(messages.len(), 1);
        assert_eq!(
            parse(&messages[0]),
            json!({
                "username": "Polyfarmer",
                "allowed_mentions": {"parse": []},
                "embeds": [{
                    "title": "@everyone <@123>",
                    "color": YELLOW,
                    "footer": {"text": "Polyfarmer"},
                    "timestamp": TS,
                }],
            })
        );
    }

    #[test]
    fn markdown_in_alert_text_comes_out_literal() {
        let text = "**bold** [click](https://evil.example) _a_ ~~b~~ `c` ||d|| \\ h - i > j # k\n> e\n # f\n- g";
        let body = parse(&batch(&[alert(text)], 0)[0]);
        let embed = &body["embeds"][0];
        assert_eq!(
            embed["title"],
            "\\*\\*bold\\*\\* \\[click\\]\\(https\\://evil.example\\) \\_a\\_ \\~\\~b\\~\\~ \
             \\`c\\` \\|\\|d\\|\\| \\\\ h - i > j # k"
        );
        assert_eq!(embed["description"], "\\> e\n \\# f\n\\- g");
        assert_eq!(body["allowed_mentions"], json!({"parse": []}));
    }

    #[test]
    fn a_truncated_alert_never_ends_in_half_an_escape() {
        let kept = "x".repeat(MAX_DESCRIPTION - 2);
        let item = with_detail("t", format!("{kept}*{}", "y".repeat(10)));
        let description = embeds(&batch(&[item], 0)[0])[0]["description"].as_str().unwrap().to_owned();
        assert_eq!(description, format!("{kept}…"));
        assert!(units(&description) <= MAX_DESCRIPTION);
    }

    #[test]
    fn messages_split_at_item_boundaries_and_truncate_unicode_safely() {
        let exact = "x".repeat(MAX_DESCRIPTION);
        let unicode = "𐐀".repeat(MAX_DESCRIPTION);
        let items = [with_detail("exact", exact.clone()), alert("between"), with_detail("unicode", unicode)];
        let messages = batch(&items, 0);
        assert_eq!(messages.len(), 2, "the third embed would pass 6000 units");
        let first = embeds(&messages[0]);
        assert_eq!(first.len(), 2);
        assert_eq!(first[0]["description"], exact);
        assert_eq!(first[1]["title"], "between");
        let second = embeds(&messages[1]);
        assert_eq!(second.len(), 1);
        assert_eq!(second[0]["title"], "unicode");
        let kept = (MAX_DESCRIPTION - 1) / 2;
        assert_eq!(second[0]["description"], format!("{}…", "𐐀".repeat(kept)));
        assert!(messages.iter().all(|body| message_units(body) <= MAX_TOTAL));
    }

    #[test]
    fn a_fill_shows_its_linked_market_side_and_detail() {
        let item = Outgoing {
            ts: ts(),
            level: AlertLevel::Warn,
            kind: AlertKind::Fill,
            resolves: false,
            title: "Order filled".into(),
            detail: "BUY No 120 shares at 4.1¢. The leg is paused: resume it when ready.".into(),
            market: Some(MarketRef {
                label: "Will the Fed cut rates?".into(),
                side: Some("No".into()),
                url: Some(LINK.into()),
            }),
            fields: Vec::new(),
        };
        assert_eq!(
            parse(&batch(&[item], 0)[0]),
            json!({
                "username": "Polyfarmer",
                "allowed_mentions": {"parse": []},
                "embeds": [{
                    "title": "Order filled",
                    "description": format!(
                        "[Will the Fed cut rates?]({LINK})\n\
                         BUY No 120 shares at 4.1¢. The leg is paused: resume it when ready."
                    ),
                    "color": YELLOW,
                    "footer": {"text": "No · Polyfarmer"},
                    "timestamp": TS,
                }],
            })
        );
    }

    #[test]
    fn a_market_without_a_link_or_detail_shows_its_label_alone() {
        let market = MarketRef { label: "Will it rain?".into(), side: None, url: None };
        let item = Outgoing { market: Some(market), ..alert("Paused") };
        let embed = &embeds(&batch(&[item], 0)[0])[0];
        assert_eq!(embed["description"], "Will it rain?");
        assert_eq!(embed["footer"]["text"], "Polyfarmer");
    }

    #[test]
    fn a_plain_engine_alert_is_a_grey_title() {
        let item = Outgoing::from_text(ts(), AlertLevel::Info, AlertKind::Engine, "Bot started");
        assert_eq!(
            parse(&batch(&[item], 0)[0]),
            json!({
                "username": "Polyfarmer",
                "allowed_mentions": {"parse": []},
                "embeds": [{
                    "title": "Bot started",
                    "color": GREY,
                    "footer": {"text": "Polyfarmer"},
                    "timestamp": TS,
                }],
            })
        );
    }

    #[test]
    fn the_drop_note_is_plain_content_on_the_first_message_only() {
        let items: Vec<_> = (0..11).map(|i| alert(format!("n{i}"))).collect();
        let messages = batch(&items, 3);
        assert_eq!(messages.len(), 2);
        let first = parse(&messages[0]);
        assert_eq!(first["content"], "3 alerts were dropped (too many at once).");
        assert_eq!(first["embeds"].as_array().unwrap().len(), MAX_EMBEDS);
        assert_eq!(parse(&messages[1]).get("content"), None);

        assert_eq!(
            parse(&batch(&[alert("Bot started")], 2)[0]),
            json!({
                "username": "Polyfarmer",
                "allowed_mentions": {"parse": []},
                "content": "2 alerts were dropped (too many at once).",
                "embeds": [{
                    "title": "Bot started",
                    "color": YELLOW,
                    "footer": {"text": "Polyfarmer"},
                    "timestamp": TS,
                }],
            })
        );
        let only_note = batch(&[], 1);
        assert_eq!(only_note.len(), 1);
        assert_eq!(parse(&only_note[0])["content"], "1 alerts were dropped (too many at once).");
        assert!(batch(&[], 0).is_empty());
    }

    #[test]
    fn the_test_message_is_one_blue_embed() {
        assert_eq!(
            parse(&test_message(ts())),
            json!({
                "username": "Polyfarmer",
                "allowed_mentions": {"parse": []},
                "embeds": [{
                    "title": "Polyfarmer test message",
                    "description": "Notifications are working.",
                    "color": BLUE,
                    "footer": {"text": "Polyfarmer"},
                    "timestamp": TS,
                }],
            })
        );
    }

    #[test]
    fn eleven_embeds_make_two_messages_in_order() {
        let items: Vec<_> = (0..11).map(|i| alert(format!("n{i}"))).collect();
        let titles: Vec<Vec<Value>> = batch(&items, 0)
            .iter()
            .map(|body| embeds(body).iter().map(|embed| embed["title"].clone()).collect())
            .collect();
        let expected: Vec<Value> = (0..11).map(|i| json!(format!("n{i}"))).collect();
        assert_eq!(titles, [expected[..10].to_vec(), expected[10..].to_vec()]);
    }

    #[test]
    fn six_thousand_units_fit_one_message_and_one_more_splits_it() {
        // Each embed: footer "Polyfarmer" (10) + title "a" (1) + detail.
        let half = with_detail("a", "x".repeat(MAX_TOTAL / 2 - 11));
        let messages = batch(&[half.clone(), half.clone()], 0);
        assert_eq!(messages.len(), 1);
        assert_eq!(message_units(&messages[0]), MAX_TOTAL);

        let over = with_detail("a", "x".repeat(MAX_TOTAL / 2 - 10));
        let messages = batch(&[half, over], 0);
        assert_eq!(messages.len(), 2);
        assert!(messages.iter().all(|body| embeds(body).len() == 1));
    }

    #[test]
    fn a_long_description_is_cut_to_4096_units() {
        let item = with_detail("t", "x".repeat(5000));
        let description = embeds(&batch(&[item], 0)[0])[0]["description"].as_str().unwrap().to_owned();
        assert_eq!(units(&description), MAX_DESCRIPTION);
        assert_eq!(description, format!("{}…", "x".repeat(MAX_DESCRIPTION - 1)));
    }

    #[test]
    fn each_part_is_cut_to_its_own_limit_and_astral_characters_stay_whole() {
        let item = Outgoing {
            title: "𐐀".repeat(MAX_TITLE),
            market: Some(MarketRef { label: "m".into(), side: Some("y".repeat(3000)), url: None }),
            fields: vec![("n".repeat(300), "v".repeat(1100))],
            ..alert("")
        };
        let embed = &embeds(&batch(&[item], 0)[0])[0];
        assert_eq!(embed["title"], format!("{}…", "𐐀".repeat((MAX_TITLE - 1) / 2)));
        assert_eq!(units(embed["footer"]["text"].as_str().unwrap()), MAX_FOOTER);
        assert_eq!(units(embed["fields"][0]["name"].as_str().unwrap()), MAX_FIELD_NAME);
        assert_eq!(units(embed["fields"][0]["value"].as_str().unwrap()), MAX_FIELD_VALUE);
    }

    #[test]
    fn an_embed_too_big_on_its_own_is_cut_to_fit_one_message() {
        let fields = (0..30).map(|i| (format!("{i}").repeat(300), "v".repeat(2000))).collect();
        let item = Outgoing { fields, ..with_detail(&"t".repeat(300), "d".repeat(5000)) };
        let messages = batch(&[item], 0);
        assert_eq!(messages.len(), 1);
        assert_eq!(message_units(&messages[0]), MAX_TOTAL);
        let embed = &embeds(&messages[0])[0];
        // 256 title + 10 footer + 4096 description leave 1638: one whole
        // field (256 + 1024) and the next one's name and a cut value.
        let fields = embed["fields"].as_array().unwrap();
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[1]["value"], format!("{}…", "v".repeat(1638 - 1280 - 256 - 1)));
        assert_eq!(fields[0]["inline"], true);

        let many = (0..30).map(|i| (format!("f{i}"), "1".to_owned())).collect();
        let item = Outgoing { fields: many, ..alert("Daily rewards") };
        let fields = embeds(&batch(&[item], 0)[0])[0]["fields"].as_array().unwrap().len();
        assert_eq!(fields, MAX_FIELDS);
    }

    #[test]
    fn empty_field_parts_stay_valid_for_discord() {
        let item = Outgoing { fields: vec![(String::new(), String::new())], ..alert("Daily rewards") };
        let embed = &embeds(&batch(&[item], 0)[0])[0];
        assert_eq!(embed["fields"], json!([{"name": BLANK, "value": BLANK, "inline": true}]));

        // Whitespace alone is empty to Discord too.
        let item = Outgoing { fields: vec![(" ".into(), "\n\t ".into())], ..alert("Daily rewards") };
        let embed = &embeds(&batch(&[item], 0)[0])[0];
        assert_eq!(embed["fields"], json!([{"name": BLANK, "value": BLANK, "inline": true}]));
    }

    #[test]
    fn untrusted_text_everywhere_is_escaped_and_the_link_cannot_be_broken() {
        let hostile = "[x](https://evil) @everyone";
        let item = Outgoing {
            title: "*t*".into(),
            detail: "`d` <@123>".into(),
            market: Some(MarketRef {
                label: hostile.into(),
                side: Some("_Yes_".into()),
                url: Some("http://localhost:8080/markets/view?slug=a) b(c\u{a0}".into()),
            }),
            fields: vec![("**n**".into(), "|v|".into())],
            ..alert("")
        };
        let body = parse(&batch(&[item], 0)[0]);
        let embed = &body["embeds"][0];
        assert_eq!(embed["title"], "\\*t\\*");
        assert_eq!(
            embed["description"],
            "[［x］(https:\u{2060}//evil) @\u{2060}everyone](http://localhost:8080/markets/view?slug=a%29%20b%28c%C2%A0)\n\
             \\`d\\` <@123>"
        );
        // Discord shows footers as plain text: an escape there would show.
        assert_eq!(embed["footer"]["text"], "_Yes_ · Polyfarmer");
        assert_eq!(embed["fields"], json!([{"name": "\\*\\*n\\*\\*", "value": "\\|v\\|", "inline": true}]));
        assert_eq!(body["allowed_mentions"], json!({"parse": []}));
    }

    /// Discord links a bare or <bracketed> URL by itself: in text that isn't
    /// ours its scheme separator is escaped, so it shows as text. Our own
    /// market link, added after escaping, stays a link.
    #[test]
    fn urls_in_untrusted_text_show_unlinked_and_our_link_stays_a_link() {
        let item = Outgoing {
            title: "see https://evil.example".into(),
            detail: "<https://evil.example/a> HTTP://x steam://run a: b // c :// d://".into(),
            market: Some(MarketRef { label: "Visit http://evil?".into(), side: None, url: Some(LINK.into()) }),
            fields: vec![("https://n".into(), "<https://v>".into())],
            ..alert("")
        };
        let embed = &embeds(&batch(&[item], 0)[0])[0];
        assert_eq!(embed["title"], "see https\\://evil.example");
        assert_eq!(
            embed["description"],
            format!(
                "[Visit http:\u{2060}//evil?]({LINK})\n\
                 <https\\://evil.example/a> HTTP\\://x steam\\://run a: b // c \\:// d\\://"
            )
        );
        assert_eq!(embed["fields"], json!([{"name": "https\\://n", "value": "<https\\://v>", "inline": true}]));
    }

    #[test]
    fn a_long_detail_never_cuts_the_link() {
        let market = MarketRef { label: "Will it rain?".into(), side: None, url: Some(LINK.into()) };
        let item = Outgoing { market: Some(market), ..with_detail("t", "x".repeat(5000)) };
        let description = embeds(&batch(&[item], 0)[0])[0]["description"].as_str().unwrap().to_owned();
        assert!(description.starts_with(&format!("[Will it rain?]({LINK})\nxxx")), "{description}");
        assert!(description.ends_with("x…"));
        assert_eq!(units(&description), MAX_DESCRIPTION);
    }

    /// The description of an alert about `label`, linked to [`LINK`], with `detail`.
    fn linked_description(label: &str, detail: &str) -> String {
        let market = MarketRef { label: label.into(), side: None, url: Some(LINK.into()) };
        let item = Outgoing { market: Some(market), ..with_detail("Expired", detail) };
        embeds(&batch(&[item], 0)[0])[0]["description"].as_str().unwrap().to_owned()
    }

    /// The label of a description that is only a link to [`LINK`], checked
    /// to be one: nothing in it can end the label or start a link, autolink,
    /// mention or formatting.
    fn checked_label(description: &str) -> &str {
        let label = description.strip_prefix('[').and_then(|rest| rest.strip_suffix(&format!("]({LINK})")));
        let label = label.unwrap_or_else(|| panic!("not one link: {description}"));
        for structure in ["[", "]", "\\", "://", "@everyone", "@here", "<@", "<#", "<:", "<t:", "*", "_", "~", "`", "|"]
        {
            assert!(!label.contains(structure), "{structure:?} in {label:?}");
        }
        label
    }

    /// Discord shows a masked link's label without unescaping it: a
    /// backslash there shows. The owner's market title reads as written.
    #[test]
    fn a_linked_market_title_reads_as_written() {
        let title = "Will Anthropic (ANT) 2027 revenue be above $100B?";
        let description = linked_description(title, "Order cancelled — edit the leg to extend it");
        assert_eq!(description, format!("[{title}]({LINK})\nOrder cancelled — edit the leg to extend it"));
        let punctuation = "Fed: cut by 0.25%? #1 - 'a' \"b\" > c! {d} & e; f, g. h/i + j = k ^ l";
        assert_eq!(checked_label(&linked_description(punctuation, "")), punctuation);
    }

    /// A title isn't ours: in the label it can't end the link, add a link,
    /// autolink, mention or formatting. Brackets and formatting marks become
    /// lookalikes; a word joiner, which shows as nothing, breaks the rest.
    #[test]
    fn a_hostile_linked_title_cannot_break_or_inject_into_the_link() {
        let cases = [
            ("x](https://evil) [y", "x］(https:\u{2060}//evil) ［y"),
            ("[a](https://evil)", "［a］(https:\u{2060}//evil)"),
            ("@everyone @here", "@\u{2060}everyone @\u{2060}here"),
            (
                "<@123> <@&4> <#5> <:e:6> <t:7>",
                "<\u{2060}@\u{2060}123> <\u{2060}@\u{2060}&4> <\u{2060}#5> <\u{2060}:e:6> <\u{2060}t:7>",
            ),
            ("https://evil <http://e> steam://x", "https:\u{2060}//evil <\u{2060}http:\u{2060}//e> steam:\u{2060}//x"),
            ("**b** __u__ ~~s~~", "∗∗b∗∗ ＿＿u＿＿ ∼∼s∼∼"),
            ("`c` ``d``", "ˋcˋ ˋˋdˋˋ"),
            ("||s||", "ǀǀsǀǀ"),
            ("a \\ b\\", "a ⧵ b⧵"),
        ];
        for (title, shown) in cases {
            assert_eq!(checked_label(&linked_description(title, "")), shown, "{title}");
        }
        // The detail is plain text, escaped as before.
        let description = linked_description("[x]", "[y](https://evil)");
        assert_eq!(description, format!("[［x］]({LINK})\n\\[y\\]\\(https\\://evil\\)"));
    }

    /// A label too long for the description is cut, still inside one link,
    /// whole characters only, within Discord's limit.
    #[test]
    fn a_long_linked_title_is_cut_inside_one_valid_link() {
        let extra = units(LINK) + 4;
        let hostile = "x](https://evil) [y @everyone **".repeat(200);
        let description = linked_description(&hostile, "");
        assert_eq!(units(&description), MAX_DESCRIPTION);
        assert!(checked_label(&description).ends_with('…'), "{description}");

        // An odd budget for two-unit characters: the last one is dropped whole.
        let astral = "𐐀".repeat(MAX_DESCRIPTION);
        let description = linked_description(&astral, "");
        let label = checked_label(&description);
        assert_eq!(label, format!("{}…", "𐐀".repeat((MAX_DESCRIPTION - extra - 1) / 2)));
        assert!(units(&description) <= MAX_DESCRIPTION);
    }

    /// The stripe of an alert of `kind` at `level` that resolves nothing.
    fn colour_of(kind: AlertKind, level: AlertLevel) -> u32 {
        colour(&Outgoing::from_text(ts(), level, kind, "x"))
    }

    #[test]
    fn colours_follow_kind_and_level_and_an_error_is_always_red() {
        use AlertKind::*;
        use AlertLevel::{Error, Info, Warn};
        let cases = [
            (Fill, Warn, YELLOW),
            (Fill, Info, YELLOW),
            (Paused, Warn, YELLOW),
            (Paused, Info, GREY),
            (Expired, Info, YELLOW),
            (Connection, Warn, YELLOW),
            (Engine, Warn, YELLOW),
            (OrderPlaced, Warn, YELLOW),
            (Other, Warn, YELLOW),
            (Rejected, Warn, RED),
            (Rejected, Info, RED),
            (Summary, Info, BLUE),
            (Summary, Warn, BLUE),
            (Connection, Info, GREEN),
            (Engine, Info, GREY),
            (OrderPlaced, Info, GREY),
            (OrderCancelled, Info, GREY),
            (Other, Info, GREY),
        ];
        for (kind, level, expected) in cases {
            assert_eq!(colour_of(kind, level), expected, "{kind:?} {level:?}");
        }
        for kind in [Fill, OrderPlaced, OrderCancelled, Paused, Expired, Rejected, Connection, Engine, Summary, Other] {
            assert_eq!(colour_of(kind, Error), RED, "{kind:?}");
        }
        let item = Outgoing::from_text(ts(), Info, Summary, "Daily rewards");
        assert_eq!(embeds(&batch(&[item], 0)[0])[0]["color"], BLUE);
    }

    /// Discord uses the app's colours: a fill is amber as in the app, green is
    /// only for a problem that cleared, and a manual pause is routine grey.
    #[test]
    fn a_fill_is_amber_like_the_app_and_only_a_recovery_is_green() {
        assert_eq!(colour_of(AlertKind::Fill, AlertLevel::Warn), YELLOW);
        assert_eq!(colour_of(AlertKind::Connection, AlertLevel::Info), GREEN);
        assert_eq!(colour_of(AlertKind::Paused, AlertLevel::Info), GREY);
        assert_eq!(colour_of(AlertKind::Paused, AlertLevel::Warn), YELLOW);
    }

    /// A confirmed cancel the owner was warned about is green on Discord; a
    /// routine cancel of the same kind and level stays grey.
    #[test]
    fn a_resolving_cancel_is_green_and_a_routine_cancel_grey() {
        let cancel = |text: &str| Outgoing::from_text(ts(), AlertLevel::Info, AlertKind::OrderCancelled, text);
        let confirmed = Outgoing { resolves: true, ..cancel("Cancel confirmed · A\nThe leg can quote again.") };
        let routine = cancel("Order cancelled · A\n$75 of Yes — depth ahead fell below your minimum");
        let colours: Vec<Value> =
            embeds(&batch(&[confirmed, routine], 0)[0]).iter().map(|e| e["color"].clone()).collect();
        assert_eq!(colours, [json!(GREEN), json!(GREY)]);
    }

    /// A first line too long for the title is cut there, and shown whole at
    /// the top of the detail, before the other lines: nothing is lost.
    #[test]
    fn a_first_line_too_long_for_the_title_is_kept_whole_in_the_detail() {
        let error: String = (0..500).map(|i| char::from(b'a' + (i % 26) as u8)).collect();
        let first = format!("Order placement failed: {error}");
        let item = Outgoing::from_text(ts(), AlertLevel::Error, AlertKind::Rejected, &first);
        assert_eq!((item.title.as_str(), item.detail.as_str()), (first.as_str(), first.as_str()));
        let embed = &embeds(&batch(&[item], 0)[0])[0];
        let title = embed["title"].as_str().unwrap();
        assert_eq!(units(title), MAX_TITLE);
        assert!(first.starts_with(title.trim_end_matches('…')), "{title}");
        assert_eq!(embed["description"], first);

        let text = format!("{first}\nIt would resume after a restart.");
        let item = Outgoing::from_text(ts(), AlertLevel::Error, AlertKind::Paused, &text);
        assert_eq!(item.detail, text);
        assert_eq!(embeds(&batch(&[item], 0)[0])[0]["description"], text);

        // Escaping counts: what the embed would cut is what moves.
        let fits = "x".repeat(MAX_TITLE);
        assert_eq!(Outgoing::from_text(ts(), AlertLevel::Info, AlertKind::Engine, &fits).detail, "");
        let escaped = "*".repeat(MAX_TITLE / 2 + 1);
        assert_eq!(Outgoing::from_text(ts(), AlertLevel::Info, AlertKind::Engine, &escaped).detail, escaped);
    }

    fn split(kind: AlertKind, text: &str) -> (String, Option<String>, String) {
        let item = Outgoing::from_text(ts(), AlertLevel::Warn, kind, text);
        assert!(item.fields.is_empty());
        if let Some(market) = &item.market {
            assert_eq!((&market.side, &market.url), (&None, &None), "{text}");
        }
        (item.title, item.market.map(|market| market.label), item.detail)
    }

    fn parts(title: &str, label: Option<&str>, detail: &str) -> (String, Option<String>, String) {
        (title.into(), label.map(Into::into), detail.into())
    }

    /// Every shape of alert text in src/engine and src/app.rs.
    #[test]
    fn from_text_splits_each_alert_shape() {
        use AlertKind::*;
        let cases = [
            (Engine, "Bot started", parts("Bot started", None, "")),
            (
                Fill,
                "Order filled · A: BUY @ 21¢ filled again. The leg is paused: resume it when ready.",
                parts("Order filled", Some("A"), "BUY @ 21¢ filled again. The leg is paused: resume it when ready."),
            ),
            (Fill, "Order filled · A: BUY filled.", parts("Order filled", Some("A"), "BUY filled.")),
            (Fill, "Order filled · A: SELL @ 50¢ filled.", parts("Order filled", Some("A"), "SELL @ 50¢ filled.")),
            // Market questions can hold ": " and " · " themselves.
            (
                Fill,
                "Order filled · Fed · Dec: will rates fall? BUY: yes: BUY @ 4¢ filled.",
                parts("Order filled", Some("Fed · Dec: will rates fall? BUY: yes"), "BUY @ 4¢ filled."),
            ),
            (
                Paused,
                "Auto-paused · Club: BUYERS win?\nBest bid moved past your auto-pause limit",
                parts("Auto-paused", Some("Club: BUYERS win?"), "Best bid moved past your auto-pause limit"),
            ),
            (
                Paused,
                "Paused · A\nOrder too small: 5 shares, below Polymarket's minimum. Raise the size in Edit.\n\
                 Polymarket said: size",
                parts(
                    "Paused",
                    Some("A"),
                    "Order too small: 5 shares, below Polymarket's minimum. Raise the size in Edit.\n\
                     Polymarket said: size",
                ),
            ),
            (
                Expired,
                "Expired · A\nOrder cancelled — edit the leg to extend it",
                parts("Expired", Some("A"), "Order cancelled — edit the leg to extend it"),
            ),
            (
                OrderPlaced,
                "Order replaced · A\nBUY 10 Yes shares @ 4¢ ($0.40)",
                parts("Order replaced", Some("A"), "BUY 10 Yes shares @ 4¢ ($0.40)"),
            ),
            (
                OrderCancelled,
                "Cancel confirmed · A\nConfirmed by the reconnect's cancel.",
                parts("Cancel confirmed", Some("A"), "Confirmed by the reconnect's cancel."),
            ),
            (
                Rejected,
                "Can't confirm a cancel · A\nOrder 1 may still be resting on Polymarket.",
                parts("Can't confirm a cancel", Some("A"), "Order 1 may still be resting on Polymarket."),
            ),
            (
                Connection,
                "Can't place · A\nPolymarket or the network keeps failing (x). Still retrying every minute.",
                parts(
                    "Can't place",
                    Some("A"),
                    "Polymarket or the network keeps failing (x). Still retrying every minute.",
                ),
            ),
            (
                Fill,
                "Trade failed · A\nA fill told for order 1 failed on Polymarket and bought nothing.",
                parts("Trade failed", Some("A"), "A fill told for order 1 failed on Polymarket and bought nothing."),
            ),
            // Without structure, the text after " · " reads as the label.
            (
                Other,
                "Tick size changed · A. Prices now follow the new tick.",
                parts("Tick size changed", Some("A. Prices now follow the new tick."), ""),
            ),
            (
                Paused,
                "'A' is paused but the pause could not be saved: disk full\nIt would resume after a restart.",
                parts(
                    "'A' is paused but the pause could not be saved: disk full",
                    None,
                    "It would resume after a restart.",
                ),
            ),
            (Rejected, "Order placement failed: bad price", parts("Order placement failed: bad price", None, "")),
            (
                OrderCancelled,
                "Cancelled 2 order(s) on 'A' that no leg was tracking (placed by hand).",
                parts("Cancelled 2 order(s) on 'A' that no leg was tracking (placed by hand).", None, ""),
            ),
            (
                Connection,
                "Heartbeat failed 3 consecutive times — cancelling orders and pausing",
                parts("Heartbeat failed 3 consecutive times — cancelling orders and pausing", None, ""),
            ),
            (
                Summary,
                "Daily rewards · Dec 2: $14.79 · last 7 days $23.79",
                parts("Daily rewards · Dec 2: $14.79 · last 7 days $23.79", None, ""),
            ),
            (Engine, " · A", parts(" · A", None, "")),
            (Engine, "Head · ", parts("Head · ", None, "")),
            (Engine, "", parts("", None, "")),
        ];
        for (kind, text, expected) in cases {
            assert_eq!(split(kind, text), expected, "{text}");
        }
    }

    /// The reworded texts: a title with no market over its detail, a leg's
    /// title with an empty label, and a bulk removal naming its market.
    #[test]
    fn from_text_splits_the_reworded_alerts() {
        use AlertKind::*;
        let cases = [
            (
                Connection,
                "Price feed lost\nCancelling 3 open orders. Reason: stream ended",
                parts("Price feed lost", None, "Cancelling 3 open orders. Reason: stream ended"),
            ),
            (Connection, "Price feed back", parts("Price feed back", None, "")),
            (
                Engine,
                "Engine stopping\nCancelling open orders.",
                parts("Engine stopping", None, "Cancelling open orders."),
            ),
            (Engine, "Engine started", parts("Engine started", None, "")),
            (
                Other,
                "Removed 1 market · Fed · Dec: will rates fall?",
                parts("Removed 1 market", Some("Fed · Dec: will rates fall?"), ""),
            ),
            (Other, "Removed 2 markets.", parts("Removed 2 markets.", None, "")),
            (
                OrderPlaced,
                "Order moved · A\nBuy 212.5 Yes @ 40¢ · $85",
                parts("Order moved", Some("A"), "Buy 212.5 Yes @ 40¢ · $85"),
            ),
            (
                Rejected,
                "Cancel not confirmed\nOrder 1 is still live. Retrying every 30 s.",
                parts("Cancel not confirmed", None, "Order 1 is still live. Retrying every 30 s."),
            ),
            (
                Summary,
                "Hourly summary: 1 active leg, 2 live orders",
                parts("Hourly summary: 1 active leg, 2 live orders", None, ""),
            ),
        ];
        for (kind, text, expected) in cases {
            assert_eq!(split(kind, text), expected, "{text}");
        }
    }
}

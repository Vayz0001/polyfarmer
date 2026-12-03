use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use crate::types::AlertLevel;

// Count UTF-16 units so astral characters cannot push a payload over Discord's limit.
const LIMIT: usize = 2000;

/// An alert that has already passed the caller's notification filters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outgoing {
    pub ts: DateTime<Utc>,
    pub level: AlertLevel,
    pub text: String,
}

pub(super) fn payload(content: impl Into<String>) -> String {
    let mut body = json!({"username": "Polyfarmer", "allowed_mentions": {"parse": []}});
    body["content"] = Value::String(content.into());
    body.to_string()
}

/// Render alerts in order as Discord request bodies, splitting between
/// alerts, after a note of `dropped` alerts if any.
pub(super) fn batch(items: &[Outgoing], dropped: u32) -> Vec<String> {
    let mut messages = Vec::new();
    let mut content =
        if dropped > 0 { format!("{dropped} alerts were dropped (too many at once).") } else { String::new() };
    let mut size = content.len(); // The drop note is ASCII.
    for item in items {
        let level = match item.level {
            AlertLevel::Info => "INFO",
            AlertLevel::Warn => "WARN",
            AlertLevel::Error => "ERR",
        };
        let prefix = format!("[{level} {} UTC] ", item.ts.format("%H:%M:%S"));
        let escaped = escape_markdown(&item.text);
        let (mut text, mut units, truncated) = fit(&escaped, LIMIT - prefix.len());
        // A cut between a backslash and the character it escapes would
        // escape the ellipsis instead.
        let trailing = text.len() - text.trim_end_matches('\\').len();
        if truncated && trailing % 2 == 1 {
            text = &text[..text.len() - 1];
            units -= 1;
        }
        let line_size = prefix.len() + units + usize::from(truncated);
        if size > 0 && size + 1 + line_size > LIMIT {
            messages.push(payload(std::mem::take(&mut content)));
            size = 0;
        }
        if size > 0 {
            content.push('\n');
            size += 1;
        }
        content.push_str(&prefix);
        content.push_str(text);
        if truncated {
            content.push('…');
        }
        size += line_size;
    }
    if !content.is_empty() {
        messages.push(payload(content));
    }
    messages
}

/// Alert text can carry market titles and exchange errors, which aren't ours:
/// show their Markdown literally so they can't add links or formatting.
/// Quote, heading and list marks only act at the start of a line, so they are
/// escaped only there.
fn escape_markdown(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut line_start = true;
    for c in text.chars() {
        let block = line_start && matches!(c, '>' | '#' | '-');
        if block || matches!(c, '\\' | '*' | '_' | '~' | '`' | '|' | '[' | ']' | '(' | ')') {
            out.push('\\');
        }
        out.push(c);
        line_start = c == '\n' || (line_start && c.is_whitespace());
    }
    out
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

    fn alert(text: String) -> Outgoing {
        Outgoing { ts: DateTime::from_timestamp(3723, 0).unwrap(), level: AlertLevel::Warn, text }
    }

    #[test]
    fn messages_keep_mentions_literal_and_disable_all_pings() {
        let messages = batch(&[alert("@everyone <@123>".into())], 0);
        assert_eq!(messages.len(), 1);
        let body: Value = serde_json::from_str(&messages[0]).unwrap();
        assert_eq!(
            body,
            json!({
                "content": "[WARN 01:02:03 UTC] @everyone <@123>",
                "username": "Polyfarmer",
                "allowed_mentions": {"parse": []},
            })
        );
    }

    #[test]
    fn markdown_in_alert_text_comes_out_literal() {
        let text = "**bold** [click](https://evil.example) _a_ ~~b~~ `c` ||d|| \\ h - i > j # k\n> e\n # f\n- g";
        let body: Value = serde_json::from_str(&batch(&[alert(text.into())], 0)[0]).unwrap();
        assert_eq!(
            body["content"],
            "[WARN 01:02:03 UTC] \\*\\*bold\\*\\* \\[click\\]\\(https://evil.example\\) \\_a\\_ \\~\\~b\\~\\~ \
             \\`c\\` \\|\\|d\\|\\| \\\\ h - i > j # k\n\\> e\n \\# f\n\\- g"
        );
        assert_eq!(body["allowed_mentions"], json!({"parse": []}));
    }

    #[test]
    fn a_truncated_alert_never_ends_in_half_an_escape() {
        let prefix = "[WARN 01:02:03 UTC] ";
        let kept = "x".repeat(LIMIT - prefix.len() - 2);
        let text = format!("{kept}*{}", "y".repeat(10));
        let body: Value = serde_json::from_str(&batch(&[alert(text)], 0)[0]).unwrap();
        let content = body["content"].as_str().unwrap();
        assert_eq!(content, format!("{prefix}{kept}…"));
        assert!(content.encode_utf16().count() <= LIMIT);
    }

    #[test]
    fn messages_split_at_item_boundaries_and_truncate_unicode_safely() {
        let prefix = "[WARN 01:02:03 UTC] ";
        let exact = "x".repeat(LIMIT - prefix.len());
        let unicode = "𐐀".repeat(LIMIT);
        let messages = batch(&[alert(exact.clone()), alert("between".into()), alert(unicode)], 0);
        let content: Vec<_> = messages
            .iter()
            .map(|body| serde_json::from_str::<Value>(body).unwrap()["content"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(content.len(), 3);
        assert_eq!(content[0], format!("{prefix}{exact}"));
        assert_eq!(content[1], format!("{prefix}between"));
        let kept = (LIMIT - prefix.len() - 1) / 2;
        assert_eq!(content[2], format!("{prefix}{}…", "𐐀".repeat(kept)));
        assert!(content.iter().all(|s| s.encode_utf16().count() <= LIMIT));
    }
}

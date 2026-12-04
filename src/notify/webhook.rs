use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::str::FromStr;
use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::header::{CONTENT_TYPE, RETRY_AFTER};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::message;

const HOSTS: [&str; 4] = ["discord.com", "discordapp.com", "canary.discord.com", "ptb.discord.com"];
const SCHEME: &str = "https://";
const PATH: &str = "api/webhooks/";

/// Validated Discord destination. Only serialization and HTTP delivery use the full URL.
#[derive(Clone, PartialEq, Eq)]
pub struct WebhookUrl(String);

impl FromStr for WebhookUrl {
    type Err = &'static str;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let (scheme, rest) = raw.split_once("://").ok_or("Webhook URL must use HTTPS")?;
        if !scheme.eq_ignore_ascii_case("https") {
            return Err("Webhook URL must use HTTPS");
        }
        if rest.contains(['?', '#']) {
            return Err("Webhook URL cannot contain a query or fragment");
        }
        // Inspect the raw input: generic URL parsers can remove :443, empty
        // userinfo, dot segments and other syntax that must be rejected here.
        let (host, path) = rest.split_once('/').ok_or("Webhook URL is missing its path")?;
        if host.contains(['@', ':']) {
            return Err("Webhook URL cannot contain userinfo or a port");
        }
        let host = HOSTS
            .into_iter()
            .find(|candidate| host.eq_ignore_ascii_case(candidate))
            .ok_or("Webhook URL host must be an allowed Discord host")?;
        let (id, token) = path
            .strip_prefix(PATH)
            .and_then(|path| path.split_once('/'))
            .ok_or("Webhook URL path must be /api/webhooks/<id>/<token>")?;
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
            return Err("Webhook ID must contain only digits");
        }
        if !(1..=100).contains(&token.len()) || !token.chars().all(token_char) {
            return Err("Webhook token must be 1–100 characters: A–Z, a–z, 0–9, _ or -");
        }
        Ok(Self(format!("{SCHEME}{host}/{path}")))
    }
}

fn token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-')
}

impl WebhookUrl {
    /// A URL label for the Settings page and logs, with only a short token suffix.
    pub fn masked(&self) -> String {
        let url = &self.0[SCHEME.len()..];
        let prefix = url.trim_end_matches(token_char);
        let token = &url[prefix.len()..];
        let suffix = if token.len() > 4 { &token[token.len() - 4..] } else { "" };
        format!("{prefix}••••{suffix}")
    }
}

impl fmt::Display for WebhookUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Discord webhook (redacted)")
    }
}

impl fmt::Debug for WebhookUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl Serialize for WebhookUrl {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for WebhookUrl {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?.parse().map_err(serde::de::Error::custom)
    }
}

/// One Discord POST outcome. Failure descriptions must not contain credentials.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PostResult {
    Ok,
    RateLimited { retry_after: Duration },
    Rejected(u16),
    Failed(String),
}

/// Deliver a serialized Discord payload. Implementations must not expose the full URL in errors.
pub trait Transport: Send + Sync + 'static {
    fn post<'a>(&'a self, url: &'a WebhookUrl, body: String) -> Pin<Box<dyn Future<Output = PostResult> + Send + 'a>>;
}

/// HTTPS client for Discord destinations that never follows redirects.
#[derive(Clone)]
pub struct HttpTransport(reqwest::Client);

impl HttpTransport {
    /// Build a reusable client with a ten-second total request timeout.
    pub fn new() -> Result<Self, reqwest::Error> {
        reqwest::Client::builder()
            .user_agent(concat!("polyfarmer/", env!("CARGO_PKG_VERSION"), " (+https://github.com/Vayz0001/polyfarmer)"))
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .build()
            .map(Self)
    }
}

impl Transport for HttpTransport {
    fn post<'a>(&'a self, url: &'a WebhookUrl, body: String) -> Pin<Box<dyn Future<Output = PostResult> + Send + 'a>> {
        Box::pin(async move {
            let response = self.0.post(&url.0).header(CONTENT_TYPE, "application/json").body(body).send().await;
            let response = match response {
                Ok(response) => response,
                Err(err) => {
                    let status = if err.is_timeout() { "request timed out" } else { "network request failed" };
                    tracing::warn!(status, webhook = %url.masked(), "Discord delivery failed");
                    return PostResult::Failed(format!("Discord {status}"));
                }
            };
            let status = response.status();
            if status.is_success() {
                return PostResult::Ok;
            }
            tracing::warn!(status = status.as_u16(), webhook = %url.masked(), "Discord delivery failed");
            if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                let header =
                    response.headers().get(RETRY_AFTER).and_then(|value| value.to_str().ok()).and_then(header_delay);
                let body = response.json::<RateLimitBody>().await.ok();
                PostResult::RateLimited { retry_after: retry_after(body, header) }
            } else if status.is_client_error() {
                PostResult::Rejected(status.as_u16())
            } else {
                PostResult::Failed(format!("Discord HTTP {}", status.as_u16()))
            }
        })
    }
}

#[derive(Deserialize)]
struct RateLimitBody {
    retry_after: f64,
}

fn delay(seconds: f64) -> Option<Duration> {
    (seconds.is_finite() && seconds >= 0.0).then(|| Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX))
}

fn header_delay(value: &str) -> Option<Duration> {
    if let Ok(seconds) = value.trim().parse::<f64>() {
        return delay(seconds);
    }
    let when = DateTime::parse_from_rfc2822(value).ok()?;
    Some((when.with_timezone(&Utc) - Utc::now()).to_std().unwrap_or_default())
}

fn retry_after(body: Option<RateLimitBody>, header: Option<Duration>) -> Duration {
    body.and_then(|body| delay(body.retry_after)).or(header).unwrap_or(Duration::from_secs(1))
}

/// Send a single test message immediately, without batching or retries.
pub async fn send_test(transport: &impl Transport, url: &WebhookUrl) -> PostResult {
    transport.post(url, message::test_message(Utc::now())).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_discord_webhook_urls() {
        for host in HOSTS {
            for token in ["A".to_owned(), "aB-_9".repeat(20)] {
                let url = format!("{SCHEME}{host}/{PATH}1234/{token}");
                let parsed: WebhookUrl = url.parse().unwrap();
                assert_eq!(serde_json::to_string(&parsed).unwrap(), format!("\"{url}\""));
            }
        }
        assert_eq!(
            "HTTPS://DISCORD.COM/api/webhooks/12/example".parse::<WebhookUrl>().unwrap(),
            "https://discord.com/api/webhooks/12/example".parse().unwrap()
        );
    }

    #[test]
    fn rejects_disallowed_authorities_paths_and_suffixes() {
        for raw in [
            "http://discord.com/api/webhooks/12/token",
            "https://example.com/api/webhooks/12/token",
            "https://discord.com.example.com/api/webhooks/12/token",
            "https://discord.com./api/webhooks/12/token",
            "https://%64iscord.com/api/webhooks/12/token",
            "https://discord.com:443/api/webhooks/12/token",
            "https://someone@discord.com/api/webhooks/12/token",
            "https://@discord.com/api/webhooks/12/token",
            "https://discord.com/api/webhooks/12/token?",
            "https://discord.com/api/webhooks/12/token#",
            "https://discord.com/no/webhooks/12/token",
            "https://discord.com/api/webhooks/../webhooks/12/token",
            "https://discord.com/api/webhooks/12/token/",
            "https://discord.com/api/webhooks//token",
            "https://discord.com/api/webhooks/1x/token",
            "https://discord.com/api/webhooks/12/",
            "https://discord.com/api/webhooks/12/to+ken",
            "https://discord.com/api/webhooks/12/to%6Ben",
            "https://discord.com/api/webhooks/12/to\\ken",
            "https://discord.com/api/webhooks/12/token ",
        ] {
            assert!(raw.parse::<WebhookUrl>().is_err(), "accepted {raw}");
        }
        assert!(format!("https://discord.com/api/webhooks/12/{}", "a".repeat(101)).parse::<WebhookUrl>().is_err());
    }

    #[test]
    fn debug_display_and_mask_never_expose_the_full_token() {
        let token = "fake-token-ab12";
        let url: WebhookUrl = format!("https://discord.com/api/webhooks/12/{token}").parse().unwrap();
        assert!(!format!("{url:?} {url}").contains(token));
        assert_eq!(url.masked(), "discord.com/api/webhooks/12/••••ab12");
        let short: WebhookUrl = "https://discord.com/api/webhooks/12/stub".parse().unwrap();
        assert_eq!(short.masked(), "discord.com/api/webhooks/12/••••");
    }

    #[test]
    fn retry_after_prefers_fractional_discord_seconds_and_falls_back_to_header() {
        let header = header_delay("4");
        let body = serde_json::from_str(r#"{"retry_after": 0.125}"#).unwrap();
        assert_eq!(retry_after(Some(body), header), Duration::from_millis(125));
        assert_eq!(retry_after(Some(RateLimitBody { retry_after: -1.0 }), header), Duration::from_secs(4));
        assert_eq!(header_delay("Tue, 01 Jan 2002 00:00:00 GMT"), Some(Duration::ZERO));
        assert_eq!(retry_after(None, header_delay("invalid")), Duration::from_secs(1));
    }

    #[tokio::test]
    async fn test_message_posts_once_and_returns_the_result() {
        struct Inspect;
        impl Transport for Inspect {
            fn post<'a>(
                &'a self,
                _url: &'a WebhookUrl,
                body: String,
            ) -> Pin<Box<dyn Future<Output = PostResult> + Send + 'a>> {
                Box::pin(async move {
                    let body: serde_json::Value = serde_json::from_str(&body).unwrap();
                    assert_eq!(body.get("content"), None);
                    let embeds = body["embeds"].as_array().unwrap();
                    assert_eq!(embeds.len(), 1);
                    assert_eq!(embeds[0]["title"], "Polyfarmer test message");
                    assert_eq!(embeds[0]["description"], "Notifications are working.");
                    assert_eq!(embeds[0]["color"], 0x5865F2);
                    assert_eq!(body["allowed_mentions"]["parse"], serde_json::json!([]));
                    PostResult::Rejected(400)
                })
            }
        }
        let url = "https://discord.com/api/webhooks/12/stub".parse().unwrap();
        assert_eq!(send_test(&Inspect, &url).await, PostResult::Rejected(400));
    }
}

//! Builder API credentials and the `POLY_BUILDER_*` HMAC headers that authenticate requests to Polymarket's relayer.
//!
//! The recipe is Polymarket's own, byte for byte (builder-signing-sdk `buildHmacSignature`, ts-sdk `hmac.ts`,
//! `polymarket_client_sdk_v2::auth::hmac`): HMAC-SHA256 over `timestamp + METHOD + path + body`, keyed with the
//! base64-decoded secret, sent as URL-safe base64 with its `=` padding kept.

use base64::engine::general_purpose::URL_SAFE;
use base64::Engine as _;
use hmac::{Hmac, Mac as _};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use secrecy::{ExposeSecret as _, SecretString};
use sha2::Sha256;
use uuid::Uuid;
use zeroize::Zeroizing;

use super::RedeemError;

// HTTP header names are case-insensitive; they go out lower-case, as from every official client.
pub const POLY_BUILDER_API_KEY: HeaderName = HeaderName::from_static("poly_builder_api_key");
pub const POLY_BUILDER_PASSPHRASE: HeaderName = HeaderName::from_static("poly_builder_passphrase");
pub const POLY_BUILDER_SIGNATURE: HeaderName = HeaderName::from_static("poly_builder_signature");
pub const POLY_BUILDER_TIMESTAMP: HeaderName = HeaderName::from_static("poly_builder_timestamp");
/// What [`BuilderCreds::redact`] puts in place of a credential.
pub const REDACTED: &str = "[redacted]";

/// A builder API key. Only the key id is ever printed; the secret and passphrase never leave this type except as
/// request headers.
pub struct BuilderCreds {
    pub key: Uuid,
    secret: SecretString,
    passphrase: SecretString,
}

impl BuilderCreds {
    pub fn new(key: Uuid, secret: SecretString, passphrase: SecretString) -> Self {
        Self { key, secret, passphrase }
    }

    /// `text` with the secret, the passphrase and each of `also` replaced by [`REDACTED`]: for text from a server,
    /// which could echo back what it was sent.
    pub fn redact(&self, text: &str, also: &[&str]) -> String {
        [self.secret.expose_secret(), self.passphrase.expose_secret()]
            .into_iter()
            .chain(also.iter().copied())
            // An empty needle would match between every character.
            .filter(|value| !value.is_empty())
            .fold(text.to_owned(), |text, value| text.replace(value, REDACTED))
    }
}

impl std::fmt::Debug for BuilderCreds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuilderCreds").field("key", &self.key).finish_non_exhaustive()
    }
}

/// HMAC-SHA256 over `message`, keyed with the base64 secret (either alphabet, padded), as URL-safe base64 with its
/// `=` padding kept.
pub fn hmac_signature(secret_b64: &str, message: &str) -> Result<String, RedeemError> {
    // Polymarket's clients take the secret in either alphabet: map the standard one onto the URL-safe one.
    let url_safe = Zeroizing::new(
        secret_b64
            .bytes()
            .map(|b| match b {
                b'+' => b'-',
                b'/' => b'_',
                other => other,
            })
            .collect::<Vec<u8>>(),
    );
    let key = Zeroizing::new(URL_SAFE.decode(url_safe.as_slice()).map_err(|_| bad_secret("isn't valid base64"))?);
    if key.is_empty() {
        return Err(bad_secret("is empty"));
    }
    let mut mac = Hmac::<Sha256>::new_from_slice(&key).map_err(|_| bad_secret("can't key an HMAC"))?;
    mac.update(message.as_bytes());
    Ok(URL_SAFE.encode(mac.finalize().into_bytes()))
}

/// The four `POLY_BUILDER_*` headers for one request. The signed message is `timestamp + method + path + body`,
/// with the body left out when `None`. `method` goes in as given (`GET`, `POST`). Only the path is signed: anything
/// from a `?` on is dropped here, as Polymarket's clients sign the path without its query string.
pub fn builder_headers(
    creds: &BuilderCreds,
    timestamp: i64,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> Result<HeaderMap, RedeemError> {
    let path = path.split_once('?').map_or(path, |(path, _query)| path);
    let message = format!("{timestamp}{method}{path}{}", body.unwrap_or_default());
    let signature = hmac_signature(creds.secret.expose_secret(), &message)?;
    let mut headers = HeaderMap::with_capacity(4);
    headers.insert(POLY_BUILDER_API_KEY, header_value(&creds.key.to_string(), "key id")?);
    headers.insert(POLY_BUILDER_PASSPHRASE, sensitive(header_value(creds.passphrase.expose_secret(), "passphrase")?));
    headers.insert(POLY_BUILDER_SIGNATURE, sensitive(header_value(&signature, "signature")?));
    headers.insert(POLY_BUILDER_TIMESTAMP, HeaderValue::from(timestamp));
    Ok(headers)
}

/// Names what is wrong, never the value or the decoder's error (which quotes the offending character).
fn bad_secret(why: &str) -> RedeemError {
    RedeemError::BuilderKeyUnreadable(format!("the stored builder secret {why}"))
}

/// Only a stored value can fail here (the passphrase); the key id and the signature are always header-safe.
fn header_value(text: &str, what: &str) -> Result<HeaderValue, RedeemError> {
    HeaderValue::from_str(text)
        .map_err(|_| RedeemError::BuilderKeyUnreadable(format!("the builder {what} can't be sent as an HTTP header")))
}

/// Marked so that a debug print of the headers (by us or by the HTTP stack) shows "Sensitive" in its place.
fn sensitive(mut value: HeaderValue) -> HeaderValue {
    value.set_sensitive(true);
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    // Public test values from Polymarket's own clients (builder-signing-sdk tests/hmac.test.ts and
    // tests/config.test.ts, polymarket_client_sdk_v2 0.9.1 auth.rs). Every expected signature below was recomputed
    // with Python's hmac, hashlib and base64 modules, not with this code. The GET vector and the two-alphabet vector
    // come from that Python computation alone.
    const SECRET: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    const KEY_ID: &str = "019894b9-cb40-79c4-b2bd-6aecb6f8c6c5";
    const PASSPHRASE: &str = "1816e5ed89518467ffa78c65a2d6a62d240f6fd6d159cba7b2c4dc510800f75a";
    const ORDER_BODY: &str = r#"{"deferExec":false,"order":{"salt":718139292476,"maker":"0x6e0c80c90ea6c15917308F820Eac91Ce2724B5b5","signer":"0x6e0c80c90ea6c15917308F820Eac91Ce2724B5b5","taker":"0x0000000000000000000000000000000000000000","tokenId":"15871154585880608648532107628464183779895785213830018178010423617714102767076","makerAmount":"5000000","takerAmount":"10000000","side":"BUY","expiration":"0","nonce":"0","feeRateBps":"1000","signatureType":0,"signature":"0x64a2b097cf14f9a24403748b4060bedf8f33f3dbe2a38e5f85bc2a5f2b841af633a2afcc9c4d57e60e4ff1d58df2756b2ca469f984ecfd46cb0c8baba8a0d6411b"},"owner":"5d1c266a-ed39-b9bd-c1f5-f24ae3e14a7b","orderType":"GTC"}"#;
    /// `GET /v1/account/transactions/params` at 1765800000 with no body (Python, as above).
    const NONCE_GET_SIGNATURE: &str = "NkLXub3BCmkJpK52xb-nimhtmtPsCqaVRnyPpG-gfnQ=";

    fn creds() -> BuilderCreds {
        BuilderCreds::new(
            KEY_ID.parse().unwrap(),
            SecretString::from(SECRET.to_owned()),
            SecretString::from(PASSPHRASE.to_owned()),
        )
    }

    fn header<'a>(headers: &'a HeaderMap, name: &HeaderName) -> &'a str {
        headers.get(name).unwrap_or_else(|| panic!("missing {name}")).to_str().unwrap()
    }

    #[test]
    fn hmac_matches_the_builder_signing_sdk_vector() {
        let message = r#"1000000test-sign/orders{"hash": "0x123"}"#;
        assert_eq!(hmac_signature(SECRET, message).unwrap(), "ZwAdJKvoYRlEKDkNMwd5BuwNNtg93kNaR_oU2HrfVvc=");
    }

    #[test]
    fn hmac_matches_the_rust_sdk_vector() {
        let message = r#"1000000test-sign/orders{"hash":"0x123"}"#;
        assert_eq!(hmac_signature(SECRET, message).unwrap(), "4gJVbox-R6XlDK4nlaicig0_ANVL1qdcahiL8CXfXLM=");
    }

    #[test]
    fn headers_match_the_builder_signing_sdk_config_vector() {
        let headers = builder_headers(&creds(), 1_758_744_060, "POST", "/order", Some(ORDER_BODY)).unwrap();
        assert_eq!(headers.len(), 4);
        assert_eq!(header(&headers, &POLY_BUILDER_API_KEY), KEY_ID);
        assert_eq!(header(&headers, &POLY_BUILDER_PASSPHRASE), PASSPHRASE);
        assert_eq!(header(&headers, &POLY_BUILDER_TIMESTAMP), "1758744060");
        assert_eq!(header(&headers, &POLY_BUILDER_SIGNATURE), "8xh8d0qZHhBcLLYbsKNeiOW3Z0W2N5yNEq1kCVMe5QE=");
    }

    #[test]
    fn header_names_are_the_documented_ones() {
        // Sent lower-case; HTTP compares names without case.
        let headers = builder_headers(&creds(), 1, "GET", "/x", None).unwrap();
        for name in
            ["POLY_BUILDER_API_KEY", "POLY_BUILDER_PASSPHRASE", "POLY_BUILDER_SIGNATURE", "POLY_BUILDER_TIMESTAMP"]
        {
            assert!(headers.contains_key(name.to_ascii_lowercase().as_str()), "{name}");
        }
    }

    #[test]
    fn both_base64_alphabets_of_one_secret_give_the_same_signature() {
        // The same 32 key bytes in the standard and the URL-safe alphabet (Python: CkPu…cak=).
        let standard = "+/+/+/+/+/+/+/+/+/+/+/+/+/+/+/+/+/+/+/+/+/A=";
        let url_safe = "-_-_-_-_-_-_-_-_-_-_-_-_-_-_-_-_-_-_-_-_-_A=";
        let expected = "CkPuJQmYo8u9XUcQqbt4Ze4GV4cjdCQzsBsAAeLzcak=";
        assert_eq!(hmac_signature(standard, "1GET/x").unwrap(), expected);
        assert_eq!(hmac_signature(url_safe, "1GET/x").unwrap(), expected);
    }

    #[test]
    fn a_secret_that_is_not_base64_is_an_error_that_does_not_echo_it() {
        // Not base64, a stray symbol, unpadded (Polymarket's secrets are padded), and empty.
        for bad in ["not base64!", "AAAA*AAA", "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", ""] {
            let err = hmac_signature(bad, "1GET/x").expect_err(bad);
            let text = format!("{err} {err:?}");
            assert!(text.contains("builder secret"), "{text}");
            if !bad.is_empty() {
                assert!(!text.contains(bad), "{text}");
            }
        }
        let creds = BuilderCreds::new(
            Uuid::nil(),
            SecretString::from("%%%%-not-a-secret-%%%%".to_owned()),
            SecretString::from(PASSPHRASE.to_owned()),
        );
        let err = builder_headers(&creds, 1, "GET", "/x", None).unwrap_err();
        assert!(!format!("{err} {err:?}").contains("not-a-secret"));
    }

    #[test]
    fn the_timestamp_is_signed_and_sent() {
        let path = "/v1/account/transactions/params";
        let headers = builder_headers(&creds(), 1_765_800_000, "GET", path, None).unwrap();
        assert_eq!(header(&headers, &POLY_BUILDER_TIMESTAMP), "1765800000");
        assert_eq!(header(&headers, &POLY_BUILDER_SIGNATURE), NONCE_GET_SIGNATURE);
        let later = builder_headers(&creds(), 1_765_800_001, "GET", path, None).unwrap();
        assert_eq!(header(&later, &POLY_BUILDER_TIMESTAMP), "1765800001");
        assert_ne!(header(&later, &POLY_BUILDER_SIGNATURE), NONCE_GET_SIGNATURE);
    }

    #[test]
    fn a_get_signs_no_body() {
        let path = "/v1/account/transactions/params";
        let expected = hmac_signature(SECRET, &format!("1765800000GET{path}")).unwrap();
        assert_eq!(expected, NONCE_GET_SIGNATURE);
        let with_body = builder_headers(&creds(), 1_765_800_000, "GET", path, Some("{}")).unwrap();
        assert_ne!(header(&with_body, &POLY_BUILDER_SIGNATURE), NONCE_GET_SIGNATURE);
    }

    #[test]
    fn the_query_string_is_not_signed() {
        let path = "/v1/account/transactions/params?address=0x6e0c80c90ea6c15917308F820Eac91Ce2724B5b5&type=WALLET";
        let headers = builder_headers(&creds(), 1_765_800_000, "GET", path, None).unwrap();
        assert_eq!(header(&headers, &POLY_BUILDER_SIGNATURE), NONCE_GET_SIGNATURE);
    }

    #[test]
    fn debug_output_shows_the_key_id_only() {
        let creds = creds();
        let shown = format!("{creds:?} {creds:#?}");
        assert!(shown.contains(KEY_ID), "{shown}");
        assert!(!shown.contains(SECRET) && !shown.contains(PASSPHRASE), "{shown}");
        assert_eq!(creds.passphrase.expose_secret(), PASSPHRASE);
        // The passphrase and the signature are marked sensitive, so a debug print of the headers hides them too.
        let headers = builder_headers(&creds, 1_758_744_060, "POST", "/order", Some(ORDER_BODY)).unwrap();
        let shown = format!("{headers:?}");
        assert!(!shown.contains(PASSPHRASE) && !shown.contains("8xh8d0qZ"), "{shown}");
        assert!(shown.contains(KEY_ID), "{shown}");
    }

    #[test]
    fn redact_hides_the_secret_the_passphrase_and_the_extras() {
        let signature = "8xh8d0qZHhBcLLYbsKNeiOW3Z0W2N5yNEq1kCVMe5QE=";
        let echoed = format!("bad headers: {PASSPHRASE} / {SECRET} / {signature} / {PASSPHRASE}");
        assert_eq!(
            creds().redact(&echoed, &[signature]),
            "bad headers: [redacted] / [redacted] / [redacted] / [redacted]"
        );
        assert_eq!(creds().redact("nothing to hide", &[signature]), "nothing to hide");
    }

    #[test]
    fn an_unusable_stored_credential_is_an_unreadable_builder_key() {
        for bad in ["not base64!", "", "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"] {
            let err = hmac_signature(bad, "1GET/x").expect_err(bad);
            assert!(matches!(err, RedeemError::BuilderKeyUnreadable(_)), "{bad}: {err:?}");
        }
        // A passphrase that can't be an HTTP header value: a line break.
        let creds = BuilderCreds::new(
            Uuid::nil(),
            SecretString::from(SECRET.to_owned()),
            SecretString::from("zq\nxv".to_owned()),
        );
        let err = builder_headers(&creds, 1, "GET", "/x", None).unwrap_err();
        assert!(matches!(err, RedeemError::BuilderKeyUnreadable(_)), "{err:?}");
        let shown = format!("{err} {err:?}");
        assert!(!shown.contains("zq") && !shown.contains("xv"), "{shown}");
    }

    #[test]
    fn redact_skips_empty_values() {
        // An empty needle would match between every character.
        let empty =
            BuilderCreds::new(Uuid::nil(), SecretString::from(String::new()), SecretString::from(String::new()));
        assert_eq!(empty.redact("abc", &[""]), "abc");
    }
}

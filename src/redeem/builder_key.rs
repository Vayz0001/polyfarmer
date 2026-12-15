//! The Polymarket builder API key the relayer needs, stored encrypted in `data/builder.enc`.
//!
//! Builder keys can't be derived again like the CLOB key: each create makes a new one, so the bot stores the one it
//! made and creates another only when none is stored for this signer. Creating is a write on the owner's Polymarket
//! account, so only a confirmed close-out does it, never the dry run. The bot never revokes a key: the owner does
//! that on polymarket.com.

use std::time::Duration;

use alloy::primitives::Address;
use chrono::{DateTime, Utc};
use polymarket_client_sdk_v2::auth::state::Authenticated;
use polymarket_client_sdk_v2::auth::Normal;
use polymarket_client_sdk_v2::clob::Client;
use tracing::{error, info, warn};
use uuid::Uuid;

use super::RedeemError;
use crate::creds::{BuilderKeyRecord, CredentialStore};

/// Whether a builder key is stored for this signer, for the dry run to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyStatus {
    Stored {
        key: Uuid,
        created_at: DateTime<Utc>,
    },
    /// None is stored for this signer: a confirmed close-out creates one.
    WillCreate,
}

/// Each builder key list or create call.
const CALL_LIMIT: Duration = Duration::from_secs(20);

/// For the dry run: never creates anything.
pub fn stored_status(store: &CredentialStore, signer: Address) -> Result<KeyStatus, RedeemError> {
    Ok(match stored_for(store, signer)? {
        Some(rec) => KeyStatus::Stored { key: rec.key, created_at: rec.created_at },
        None => KeyStatus::WillCreate,
    })
}

/// Held across "check stored, list, create, store", so close-outs asking at once make one key between them.
static CREATING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The most of Polymarket's `error` text passed on.
const MAX_ERROR_CHARS: usize = 200;

/// For a confirmed close-out: the key stored for `signer`, or one key created on Polymarket, stored, and returned.
/// Never retries and never revokes.
pub async fn ensure_builder_key(
    store: &CredentialStore,
    clob: &Client<Authenticated<Normal>>,
    signer: Address,
) -> Result<BuilderKeyRecord, RedeemError> {
    let _creating = CREATING.lock().await;
    let replaced = match load(store)? {
        Some(rec) if rec.signer == signer => return Ok(rec),
        other => other.map(|rec| (rec.key, rec.signer)),
    };

    let listed = match tokio::time::timeout(CALL_LIMIT, clob.builder_api_keys()).await {
        Err(_) => return Err(RedeemError::Timeout("Polymarket's list of builder keys")),
        Ok(Err(e)) => {
            return Err(match failure(&e) {
                Failure::Refused(text) | Failure::NotFound(text) => RedeemError::BuilderKeyRefused(text),
                Failure::SignInRejected => RedeemError::ClobSignInRejected,
                Failure::RateLimited => RedeemError::ClobRateLimited,
                Failure::Other(text) => RedeemError::Transport(text),
            })
        }
        Ok(Ok(listed)) => listed,
    };
    let active: Vec<String> = listed.iter().filter(|k| k.revoked_at.is_none()).map(|k| k.key.to_string()).collect();
    info!(
        "Polymarket lists {} active builder keys for this account ({}); creating one for closing out positions",
        active.len(),
        active.join(", ")
    );

    let created = match tokio::time::timeout(CALL_LIMIT, clob.create_builder_api_key()).await {
        Err(_) => return Err(maybe_created(format!("no reply within {} s", CALL_LIMIT.as_secs()))),
        Ok(Err(e)) => {
            return Err(match failure(&e) {
                Failure::Refused(text) => RedeemError::BuilderKeyRefused(text),
                Failure::SignInRejected => RedeemError::ClobSignInRejected,
                Failure::RateLimited => RedeemError::ClobRateLimited,
                Failure::NotFound(text) | Failure::Other(text) => maybe_created(text),
            })
        }
        Ok(Ok(created)) => created,
    };
    // The SDK's fields are private, so this copies each secret once; `created` wipes its copies when dropped here.
    let rec = BuilderKeyRecord {
        signer,
        key: created.key(),
        secret: created.secret().clone(),
        passphrase: created.passphrase().clone(),
        created_at: Utc::now(),
    };
    drop(created);

    if let Err(e) = store.set_builder_key(&rec) {
        error!("Created Polymarket builder key {} but couldn't save it: {e:#}", rec.key);
        return Err(RedeemError::BuilderKeyStoreFailed { key_id: rec.key.to_string() });
    }
    info!("Created Polymarket builder key {}", rec.key);
    if let Some((key, old_signer)) = replaced {
        warn!(
            "Replaced builder key {key} of signer {old_signer}, which is no longer this bot's signer. Revoke it at \
             polymarket.com/settings?tab=builder unless something else uses it"
        );
    }
    Ok(rec)
}

/// The stored key, if it belongs to `signer`. A key for another signer (the wallet was replaced) counts as none.
fn stored_for(store: &CredentialStore, signer: Address) -> Result<Option<BuilderKeyRecord>, RedeemError> {
    Ok(load(store)?.filter(|r| r.signer == signer))
}

fn load(store: &CredentialStore) -> Result<Option<BuilderKeyRecord>, RedeemError> {
    store.load_builder_key().map_err(|e| RedeemError::BuilderKeyUnreadable(format!("{e:#}")))
}

/// A create that failed without a clear refusal: it may have made a key on the account all the same.
fn maybe_created(why: String) -> RedeemError {
    warn!(
        "Creating a Polymarket builder key failed ({why}); one may have been created anyway. Check \
         polymarket.com/settings?tab=builder and revoke any key not in use"
    );
    RedeemError::BuilderKeyMaybeCreated(why)
}

/// How a builder key call failed, in words safe to show and log.
enum Failure {
    /// A 4xx other than those below: Polymarket refused (not eligible, no builder profile...). Its `error` text,
    /// else the status.
    Refused(String),
    /// A 404. The SDK also reports a `null` 2xx reply this way, so on a create it doesn't prove nothing was made.
    NotFound(String),
    /// 401: Polymarket didn't accept the CLOB sign-in.
    SignInRejected,
    /// 429.
    RateLimited,
    /// Anything else: a 5xx, no reply, or a reply that can't be read.
    Other(String),
}

/// Never passes a response body on whole: it can hold anything, secrets included. Only the status and
/// Polymarket's `error` text are kept.
fn failure(e: &polymarket_client_sdk_v2::error::Error) -> Failure {
    use polymarket_client_sdk_v2::error::{Kind, Status, StatusCode};
    let Some(status) = e.downcast_ref::<Status>().filter(|_| e.kind() == Kind::Status) else {
        return Failure::Other(format!("no usable reply ({:?})", e.kind()));
    };
    let code = status.status_code.as_u16();
    let text = error_text(&status.message);
    match status.status_code {
        StatusCode::UNAUTHORIZED => Failure::SignInRejected,
        StatusCode::TOO_MANY_REQUESTS => Failure::RateLimited,
        StatusCode::NOT_FOUND => Failure::NotFound(text.unwrap_or_else(|| format!("HTTP {code}"))),
        c if c.is_client_error() => Failure::Refused(text.unwrap_or_else(|| format!("HTTP {code}"))),
        _ => Failure::Other(text.map_or_else(|| format!("HTTP {code}"), |t| format!("HTTP {code}: {t}"))),
    }
}

/// The `error` string of a Polymarket error body: control characters made spaces, trimmed, at most
/// [`MAX_ERROR_CHARS`]. `None` when there is none.
fn error_text(body: &str) -> Option<String> {
    let body: serde_json::Value = serde_json::from_str(body).ok()?;
    let text: String = body.get("error")?.as_str()?.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let text = text.trim();
    (!text.is_empty()).then(|| text.chars().take(MAX_ERROR_CHARS).collect())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use alloy::signers::local::PrivateKeySigner;
    use alloy::signers::Signer as _;
    use polymarket_client_sdk_v2::clob::Config as ClobConfig;
    use secrecy::{ExposeSecret, SecretString};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::engine::test_support::Captured;
    use crate::redeem::POLYGON_CHAIN_ID;

    const SECRET: &str = "dGVzdC1idWlsZGVyLXNlY3JldA==";
    const PASSPHRASE: &str = "test-builder-passphrase-not-real";
    const CREATED: &str = "019894b9-cb40-79c4-b2bd-6aecb6f8c6c5";
    const ACTIVE: [&str; 2] = ["0198aaaa-0000-7000-8000-000000000001", "0198aaaa-0000-7000-8000-000000000002"];
    const REVOKED: &str = "0198aaaa-0000-7000-8000-000000000003";

    fn temp_dir() -> PathBuf {
        std::env::temp_dir().join(format!("polyfarmer-test-{}", Uuid::new_v4()))
    }

    /// A CLOB on loopback with sign-in and the builder key endpoints. `list` and `create` are what
    /// `GET` and `POST /auth/builder-api-key` answer (status line, body).
    struct FakeClob {
        url: String,
        list: (&'static str, String),
        create: (&'static str, String),
        /// Each request as "METHOD /path".
        seen: Mutex<Vec<String>>,
    }

    impl FakeClob {
        async fn start(create: (&'static str, String)) -> Arc<Self> {
            Self::start_with(Self::listed(), create).await
        }

        async fn start_with(list: (&'static str, String), create: (&'static str, String)) -> Arc<Self> {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let clob = Arc::new(Self {
                url: format!("http://{}/", listener.local_addr().unwrap()),
                list,
                create,
                seen: Mutex::new(Vec::new()),
            });
            let serving = Arc::clone(&clob);
            tokio::spawn(async move {
                while let Ok((sock, _)) = listener.accept().await {
                    tokio::spawn(Arc::clone(&serving).answer(sock));
                }
            });
            clob
        }

        /// Two active keys and a revoked one.
        fn listed() -> (&'static str, String) {
            let body = serde_json::json!([
                { "key": ACTIVE[0], "createdAt": "2026-12-01T10:00:00Z", "revokedAt": null },
                { "key": REVOKED, "createdAt": "2026-12-02T10:00:00Z", "revokedAt": "2026-12-03T10:00:00Z" },
                { "key": ACTIVE[1], "createdAt": "2026-12-04T10:00:00Z" },
            ]);
            ("200 OK", body.to_string())
        }

        fn created() -> (&'static str, String) {
            let body = serde_json::json!({ "key": CREATED, "secret": SECRET, "passphrase": PASSPHRASE });
            ("200 OK", body.to_string())
        }

        /// Requests to the builder key endpoints (sign-in is left out).
        fn builder_calls(&self) -> Vec<String> {
            self.seen.lock().unwrap().iter().filter(|r| r.ends_with("/auth/builder-api-key")).cloned().collect()
        }

        async fn answer(self: Arc<Self>, mut sock: tokio::net::TcpStream) {
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            let head_end = loop {
                if let Some(i) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                    break i + 4;
                }
                match sock.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => req.extend_from_slice(&buf[..n]),
                }
            };
            let head = String::from_utf8_lossy(&req[..head_end]).to_string();
            let mut words = head.split_whitespace();
            let (method, target) = (words.next().unwrap().to_string(), words.next().unwrap().to_string());
            let path = target.split('?').next().unwrap().to_string();
            self.seen.lock().unwrap().push(format!("{method} {path}"));
            let (status, body) = match (method.as_str(), path.as_str()) {
                ("POST", "/auth/api-key") => (
                    "200 OK",
                    serde_json::json!({
                        "apiKey": Uuid::new_v4().to_string(),
                        "secret": hex::encode([7u8; 24]),
                        "passphrase": "pass",
                    })
                    .to_string(),
                ),
                ("GET", "/auth/builder-api-key") => self.list.clone(),
                ("POST", "/auth/builder-api-key") => self.create.clone(),
                _ => ("404 Not Found", "{}".to_string()),
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(reply.as_bytes()).await;
        }
    }

    /// Signed in to the fake CLOB with a throwaway key.
    async fn signed_in(clob: &FakeClob) -> (Client<Authenticated<Normal>>, Address) {
        let signer = PrivateKeySigner::random().with_chain_id(Some(POLYGON_CHAIN_ID));
        let client =
            Client::new(&clob.url, ClobConfig::default()).unwrap().authentication_builder(&signer).authenticate();
        (client.await.unwrap(), signer.address())
    }

    fn record(signer: Address) -> BuilderKeyRecord {
        BuilderKeyRecord {
            signer,
            key: Uuid::new_v4(),
            secret: SecretString::from(SECRET),
            passphrase: SecretString::from(PASSPHRASE),
            created_at: DateTime::parse_from_rfc3339("2026-12-16T09:58:00Z").unwrap().with_timezone(&Utc),
        }
    }

    fn assert_no_secret(text: &str) {
        assert!(!text.contains(SECRET) && !text.contains(PASSPHRASE), "a secret leaked: {text}");
    }

    #[test]
    fn stored_status_is_will_create_unless_a_key_is_stored_for_this_signer() {
        let dir = temp_dir();
        let store = CredentialStore::open(&dir).unwrap();
        let signer = Address::repeat_byte(0xab);
        assert_eq!(stored_status(&store, signer).unwrap(), KeyStatus::WillCreate, "no file");

        store.set_builder_key(&record(Address::repeat_byte(0xcd))).unwrap();
        assert_eq!(stored_status(&store, signer).unwrap(), KeyStatus::WillCreate, "another signer's key");

        let rec = record(signer);
        store.set_builder_key(&rec).unwrap();
        assert_eq!(
            stored_status(&store, signer).unwrap(),
            KeyStatus::Stored { key: rec.key, created_at: rec.created_at }
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The signer is compared as an address, whatever case the file holds it in.
    #[test]
    fn a_signer_stored_in_another_case_is_the_same_signer() {
        let dir = temp_dir();
        let store = CredentialStore::open(&dir).unwrap();
        let signer = Address::repeat_byte(0xab);
        let key = Uuid::new_v4();
        let master = std::fs::read(dir.join("master.key")).unwrap();
        let plaintext = serde_json::json!({
            "version": 1, "signer": format!("{signer:#x}").to_uppercase().replacen("0X", "0x", 1),
            "key": key.to_string(), "secret": SECRET, "passphrase": PASSPHRASE, "created_at": "2026-12-16T09:58:00Z",
        });
        let blob =
            crate::creds::encrypt(&<[u8; 32]>::try_from(master).unwrap(), plaintext.to_string().as_bytes()).unwrap();
        std::fs::write(dir.join("builder.enc"), blob).unwrap();
        assert!(matches!(stored_status(&store, signer).unwrap(), KeyStatus::Stored { key: k, .. } if k == key));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A builder.enc that can't be read is an error, not "none stored": that would create another key.
    #[test]
    fn an_unreadable_builder_file_is_an_error_not_will_create() {
        let dir = temp_dir();
        let store = CredentialStore::open(&dir).unwrap();
        std::fs::write(dir.join("builder.enc"), b"not an encrypted record").unwrap();
        let e = stored_status(&store, Address::repeat_byte(0xab)).unwrap_err();
        assert!(e.to_string().contains("builder.enc"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The owner is told the saved key is the problem, not the network, and that nothing was sent.
    #[test]
    fn an_unreadable_builder_file_says_so_to_the_owner() {
        let dir = temp_dir();
        let store = CredentialStore::open(&dir).unwrap();
        std::fs::write(dir.join("builder.enc"), b"not an encrypted record").unwrap();
        let shown = stored_status(&store, Address::repeat_byte(0xab)).unwrap_err().to_string();
        assert!(shown.starts_with("The saved builder key (data/builder.enc) can't be read: "), "{shown}");
        assert!(shown.ends_with(". Nothing was sent."), "{shown}");
        assert!(!shown.contains("Couldn't reach Polymarket"), "{shown}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn creates_one_key_logs_the_listed_count_stores_it_and_then_reuses_it() {
        let dir = temp_dir();
        let store = CredentialStore::open(&dir).unwrap();
        let clob = FakeClob::start(FakeClob::created()).await;
        let (client, signer) = signed_in(&clob).await;
        // Another signer's key counts as none.
        store.set_builder_key(&record(Address::repeat_byte(0xcd))).unwrap();

        let logs = Captured::default();
        let rec = {
            let _guard = logs.install();
            ensure_builder_key(&store, &client, signer).await.unwrap()
        };

        assert_eq!(clob.builder_calls(), ["GET /auth/builder-api-key", "POST /auth/builder-api-key"]);
        assert_eq!((rec.signer, rec.key.to_string()), (signer, CREATED.to_string()));
        assert_eq!((rec.secret.expose_secret(), rec.passphrase.expose_secret()), (SECRET, PASSPHRASE));
        let stored = store.load_builder_key().unwrap().unwrap();
        assert_eq!((stored.signer, stored.key), (signer, rec.key));
        assert_eq!(stored.secret.expose_secret(), SECRET);

        let text = logs.text();
        assert!(text.contains("2 active builder keys"), "{text}");
        assert!(ACTIVE.iter().all(|k| text.contains(k)) && !text.contains(REVOKED), "{text}");
        assert!(text.contains(&format!("Created Polymarket builder key {CREATED}")), "{text}");
        assert_no_secret(&text);
        assert_no_secret(&format!("{rec:?}"));

        // A second close-out uses the stored key: no call at all.
        let again = ensure_builder_key(&store, &client, signer).await.unwrap();
        assert_eq!(again.key, rec.key);
        assert_eq!(clob.builder_calls().len(), 2, "{:?}", clob.builder_calls());
        assert!(!clob.seen.lock().unwrap().iter().any(|r| r.starts_with("DELETE")), "never revokes");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_refused_create_carries_polymarkets_text_and_the_hint_and_stores_nothing() {
        let dir = temp_dir();
        let store = CredentialStore::open(&dir).unwrap();
        let refusal = r#"{"error":"account is not eligible for builder api keys"}"#;
        let clob = FakeClob::start(("403 Forbidden", refusal.to_string())).await;
        let (client, signer) = signed_in(&clob).await;

        let e = ensure_builder_key(&store, &client, signer).await.unwrap_err();
        let RedeemError::BuilderKeyRefused(ref text) = e else { panic!("{e:?}") };
        assert_eq!(text, "account is not eligible for builder api keys");
        let shown = e.to_string();
        assert!(shown.contains("account is not eligible for builder api keys"), "{shown}");
        assert_eq!(shown.matches("Create a builder profile at polymarket.com/settings?tab=builder").count(), 1);
        assert_eq!(clob.builder_calls(), ["GET /auth/builder-api-key", "POST /auth/builder-api-key"]);
        assert!(store.load_builder_key().unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A key made but not saved is named, so the owner can revoke it; the bot never revokes it itself.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_key_that_cannot_be_stored_is_named_and_not_revoked() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir();
        let store = CredentialStore::open(&dir).unwrap();
        let clob = FakeClob::start(FakeClob::created()).await;
        let (client, signer) = signed_in(&clob).await;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        if std::fs::write(dir.join("probe"), b"").is_ok() {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            eprintln!("skipped: permissions aren't enforced for this user (root?)");
            return;
        }

        let logs = Captured::default();
        let result = {
            let _guard = logs.install();
            ensure_builder_key(&store, &client, signer).await
        };
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        let e = result.unwrap_err();
        assert!(matches!(&e, RedeemError::BuilderKeyStoreFailed { key_id } if key_id == CREATED), "{e:?}");
        assert!(e.to_string().contains(CREATED), "{e}");
        assert_eq!(clob.builder_calls(), ["GET /auth/builder-api-key", "POST /auth/builder-api-key"]);
        assert!(!clob.seen.lock().unwrap().iter().any(|r| r.starts_with("DELETE")), "never revokes");
        assert!(store.load_builder_key().unwrap().is_none());
        assert_no_secret(&logs.text());
        assert_no_secret(&format!("{e:?} {e}"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What the owner sees and the log holds after `ensure_builder_key` fails against `clob`.
    async fn failure(clob: &FakeClob) -> (String, String) {
        let dir = temp_dir();
        let store = CredentialStore::open(&dir).unwrap();
        let (client, signer) = signed_in(clob).await;
        let logs = Captured::default();
        let e = {
            let _guard = logs.install();
            ensure_builder_key(&store, &client, signer).await.unwrap_err()
        };
        assert!(store.load_builder_key().unwrap().is_none(), "nothing stored");
        let _ = std::fs::remove_dir_all(&dir);
        (format!("{e} | {e:?}"), logs.text())
    }

    /// A create that fails without a clear refusal may still have made a key: the owner is told so, and where to
    /// check, instead of "couldn't reach Polymarket".
    #[tokio::test]
    async fn a_create_that_may_have_made_a_key_says_so() {
        let creates = [
            ("200 OK", "not json".to_string()),
            ("200 OK", "{}".to_string()),
            // The SDK reports a `null` reply as a 404 it makes up, though the POST reached Polymarket.
            ("200 OK", "null".to_string()),
            ("404 Not Found", String::new()),
            ("502 Bad Gateway", String::new()),
        ];
        for create in creates {
            let clob = FakeClob::start(create.clone()).await;
            let (shown, logged) = failure(&clob).await;
            assert_eq!(clob.builder_calls(), ["GET /auth/builder-api-key", "POST /auth/builder-api-key"], "{create:?}");
            for text in [&shown, &logged] {
                assert!(text.contains("may have been created"), "{create:?}: {text}");
                assert!(text.contains("polymarket.com/settings?tab=builder"), "{create:?}: {text}");
            }
            assert!(!shown.contains("Couldn't reach Polymarket"), "{shown}");
        }
    }

    /// Polymarket's error bodies are never passed on whole: only the status and its `error` text.
    #[tokio::test]
    async fn error_bodies_never_reach_errors_or_logs() {
        let leaky =
            serde_json::json!({ "error": "bad\nrequest", "secret": SECRET, "passphrase": PASSPHRASE }).to_string();
        let bare = serde_json::json!({ "secret": SECRET, "passphrase": PASSPHRASE }).to_string();
        let cases = [
            (FakeClob::listed(), ("400 Bad Request", leaky.clone()), "bad request"),
            (FakeClob::listed(), ("500 Internal Server Error", leaky.clone()), "HTTP 500: bad request"),
            (FakeClob::listed(), ("400 Bad Request", bare.clone()), "HTTP 400"),
            (FakeClob::listed(), ("500 Internal Server Error", bare.clone()), "HTTP 500"),
            (("500 Internal Server Error", leaky.clone()), FakeClob::created(), "HTTP 500: bad request"),
            (("500 Internal Server Error", bare), FakeClob::created(), "HTTP 500"),
        ];
        for (list, create, expected) in cases {
            let clob = FakeClob::start_with(list, create).await;
            let (shown, logged) = failure(&clob).await;
            assert!(shown.contains(expected), "{expected}: {shown}");
            assert_no_secret(&shown);
            assert_no_secret(&logged);
        }
        // Long texts are cut short.
        let long = serde_json::json!({ "error": "x".repeat(1000) }).to_string();
        let clob = FakeClob::start(("400 Bad Request", long)).await;
        let (shown, _) = failure(&clob).await;
        assert!(shown.contains(&"x".repeat(200)) && !shown.contains(&"x".repeat(201)), "{shown}");
    }

    /// Only one key is created however many close-outs ask at once.
    #[tokio::test]
    async fn concurrent_calls_create_one_key() {
        let dir = temp_dir();
        let store = CredentialStore::open(&dir).unwrap();
        let clob = FakeClob::start(FakeClob::created()).await;
        let (client, signer) = signed_in(&clob).await;
        let (a, b) =
            tokio::join!(ensure_builder_key(&store, &client, signer), ensure_builder_key(&store, &client, signer));
        assert_eq!((a.unwrap().key, b.unwrap().key), (CREATED.parse().unwrap(), CREATED.parse().unwrap()));
        assert_eq!(clob.builder_calls(), ["GET /auth/builder-api-key", "POST /auth/builder-api-key"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The owner learns which key was replaced (another signer's), so it can be revoked.
    #[tokio::test]
    async fn replacing_another_signers_key_names_it() {
        let dir = temp_dir();
        let store = CredentialStore::open(&dir).unwrap();
        let clob = FakeClob::start(FakeClob::created()).await;
        let (client, signer) = signed_in(&clob).await;
        let old = record(Address::repeat_byte(0xcd));
        store.set_builder_key(&old).unwrap();

        let logs = Captured::default();
        {
            let _guard = logs.install();
            ensure_builder_key(&store, &client, signer).await.unwrap();
        }
        let text = logs.text();
        let line = text.lines().find(|l| l.contains(&old.key.to_string())).unwrap_or_else(|| panic!("{text}"));
        assert!(line.contains("WARN") && line.contains(&old.signer.to_string()), "{line}");
        assert_no_secret(&text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A 4xx on the list means the account can't use builder keys: the same hint as a refused create.
    #[tokio::test]
    async fn a_refused_list_carries_the_hint() {
        let refusal = serde_json::json!({ "error": "account is not eligible for builder api keys" }).to_string();
        let clob = FakeClob::start_with(("403 Forbidden", refusal), FakeClob::created()).await;
        let (shown, _) = failure(&clob).await;
        assert!(shown.contains("account is not eligible for builder api keys"), "{shown}");
        assert!(shown.contains("Create a builder profile at polymarket.com/settings?tab=builder"), "{shown}");
        assert!(!shown.contains("Couldn't reach Polymarket"), "{shown}");
        assert_eq!(clob.builder_calls(), ["GET /auth/builder-api-key"], "nothing created");
    }

    /// A 401 or 429 is not about the builder profile: the owner gets the real reason, and on a create no "may have
    /// been created" warning, since Polymarket turned the request away.
    #[tokio::test]
    async fn sign_in_and_rate_limit_answers_say_so() {
        let cases = [
            ("401 Unauthorized", "Polymarket didn't accept the bot's sign-in"),
            ("429 Too Many Requests", "Try again in a minute"),
        ];
        for (status, expected) in cases {
            let answer = (status, serde_json::json!({ "error": "nope" }).to_string());
            for (list, create) in [(answer.clone(), FakeClob::created()), (FakeClob::listed(), answer.clone())] {
                let clob = FakeClob::start_with(list, create).await;
                let (shown, logged) = failure(&clob).await;
                assert!(shown.contains(expected), "{status}: {shown}");
                assert!(!shown.contains("Create a builder profile"), "{status}: {shown}");
                assert!(
                    !shown.contains("may have been created") && !logged.contains("may have been created"),
                    "{shown}"
                );
                assert!(!shown.contains("Couldn't reach Polymarket"), "{shown}");
            }
        }
    }
}

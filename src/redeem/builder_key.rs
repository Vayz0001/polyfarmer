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

/// For a confirmed close-out: the key stored for `signer`, or one key created on Polymarket, stored, and returned.
/// Never retries and never revokes. The caller runs it at most once per close-out.
pub async fn ensure_builder_key(
    store: &CredentialStore,
    clob: &Client<Authenticated<Normal>>,
    signer: Address,
) -> Result<BuilderKeyRecord, RedeemError> {
    if let Some(rec) = stored_for(store, signer)? {
        return Ok(rec);
    }

    let listed = match tokio::time::timeout(CALL_LIMIT, clob.builder_api_keys()).await {
        Err(_) => return Err(RedeemError::Timeout("Polymarket's list of builder keys")),
        Ok(Err(e)) => return Err(RedeemError::Transport(e.to_string())),
        Ok(Ok(listed)) => listed,
    };
    let active: Vec<String> = listed.iter().filter(|k| k.revoked_at.is_none()).map(|k| k.key.to_string()).collect();
    info!(
        "Polymarket lists {} active builder keys for this account ({}); creating one for closing out positions",
        active.len(),
        active.join(", ")
    );

    let created = match tokio::time::timeout(CALL_LIMIT, clob.create_builder_api_key()).await {
        Err(_) => {
            warn!(
                "Creating a Polymarket builder key timed out; one may have been made anyway. Any key not in use can \
                 be revoked at polymarket.com/settings?tab=builder"
            );
            return Err(RedeemError::Timeout("Polymarket to create a builder key"));
        }
        Ok(Err(e)) => return Err(create_error(&e)),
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
    Ok(rec)
}

/// The stored key, if it belongs to `signer`. A key for another signer (the wallet was replaced) counts as none.
fn stored_for(store: &CredentialStore, signer: Address) -> Result<Option<BuilderKeyRecord>, RedeemError> {
    let rec = store.load_builder_key().map_err(|e| RedeemError::BuilderKeyUnreadable(format!("{e:#}")))?;
    Ok(rec.filter(|r| r.signer == signer))
}

/// A 4xx from the create is Polymarket refusing (not eligible, no builder profile...), with its text. Anything else
/// is a transport problem.
fn create_error(e: &polymarket_client_sdk_v2::error::Error) -> RedeemError {
    use polymarket_client_sdk_v2::error::{Kind, Status};
    match e.downcast_ref::<Status>() {
        Some(status) if e.kind() == Kind::Status && status.status_code.is_client_error() => {
            RedeemError::BuilderKeyRefused(polymarket_text(&status.message, status.status_code.as_u16()))
        }
        _ => RedeemError::Transport(e.to_string()),
    }
}

/// The `error` text of a Polymarket error body, else the body itself, else the HTTP status.
fn polymarket_text(body: &str, status: u16) -> String {
    let error = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("error").and_then(serde_json::Value::as_str).map(str::to_owned));
    match error.unwrap_or_else(|| body.trim().to_owned()) {
        text if text.is_empty() => format!("HTTP {status}"),
        text => text,
    }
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

    /// A CLOB on loopback with sign-in and the builder key endpoints. `create` is what
    /// `POST /auth/builder-api-key` answers (status line, body).
    struct FakeClob {
        url: String,
        create: (&'static str, String),
        /// Each request as "METHOD /path".
        seen: Mutex<Vec<String>>,
    }

    impl FakeClob {
        async fn start(create: (&'static str, String)) -> Arc<Self> {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let clob = Arc::new(Self {
                url: format!("http://{}/", listener.local_addr().unwrap()),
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
                ("GET", "/auth/builder-api-key") => (
                    "200 OK",
                    serde_json::json!([
                        { "key": ACTIVE[0], "createdAt": "2026-12-01T10:00:00Z", "revokedAt": null },
                        { "key": REVOKED, "createdAt": "2026-12-02T10:00:00Z", "revokedAt": "2026-12-03T10:00:00Z" },
                        { "key": ACTIVE[1], "createdAt": "2026-12-04T10:00:00Z" },
                    ])
                    .to_string(),
                ),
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
}

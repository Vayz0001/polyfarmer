//! Static assets (CSS, JS, fonts) embedded into the binary via rust-embed and
//! served under `/assets/*`.
//!
//! Pages link scripts and styles through [`url`], which adds `?v=<content hash>`.
//! A request with exactly one `v`, matching the file being served, is kept in
//! the browser's cache for a year (`private, immutable`): new content gets a new
//! URL, so navigation never re-checks it. Anything else (no `v`, an old `v`, two
//! `v`s, fonts linked from the CSS) is served with a
//! content-hash `ETag` and `Cache-Control: no-cache` (always revalidate):
//! browsers keep it but ask "changed?" each time and get a body-less `304` when
//! not. An old `v` is never cached as immutable, so it cannot pin new content to
//! an old URL. Path traversal is impossible by construction: rust-embed only
//! resolves paths inside its embedded folder (the filesystem-backed debug build
//! canonicalises and rejects escapes).

use axum::{
    extract::{Path, RawQuery},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use rust_embed::RustEmbed;

#[derive(RustEmbed)]
#[folder = "assets/"]
struct Assets;

/// Hex digits of the content hash that make up an asset's version.
const VERSION_LEN: usize = 12;

/// `private`: the session layer re-saves the cookie on every request, so a
/// logged-in user's asset response carries `Set-Cookie`. A shared cache (proxy,
/// CDN) must never store that; the browser's own cache may.
const IMMUTABLE: &str = "private, max-age=31536000, immutable";

fn version(content: &rust_embed::EmbeddedFile) -> String {
    let mut hex = hex::encode(content.metadata.sha256_hash());
    hex.truncate(VERSION_LEN);
    hex
}

/// `href` (e.g. `/assets/app.css`) with its content version added, for
/// templates. Templates pass the full served path so their source still names
/// the file a test or a reader looks for. A path that is not an embedded asset
/// comes back unchanged.
pub fn url(href: &str) -> String {
    match href.strip_prefix("/assets/").and_then(Assets::get) {
        Some(content) => format!("{href}?v={}", version(&content)),
        None => href.to_string(),
    }
}

/// The value of the query's `v` parameter if it has exactly one. With two
/// (`?v=A&v=B`) the URL names no single build, so it gets none.
fn only_version(query: &str) -> Option<&str> {
    let mut versions = query.split('&').filter_map(|pair| match pair.split_once('=') {
        Some(("v", value)) => Some(value),
        None if pair == "v" => Some(""),
        _ => None,
    });
    let first = versions.next()?;
    versions.next().is_none().then_some(first)
}

/// Serve an embedded asset by path, with a guessed content-type and an ETag.
pub async fn serve(Path(path): Path<String>, RawQuery(query): RawQuery, headers: HeaderMap) -> Response {
    let Some(content) = Assets::get(&path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let etag = format!("\"{}\"", hex::encode(content.metadata.sha256_hash()));
    let versioned = query.as_deref().is_some_and(|q| only_version(q) == Some(version(&content).as_str()));
    let policy = if versioned { IMMUTABLE } else { "no-cache" };
    let cache = [(header::ETAG, etag.clone()), (header::CACHE_CONTROL, policy.to_string())];

    let unchanged = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|inm| inm.split(',').any(|t| t.trim().trim_start_matches("W/") == etag));
    if unchanged {
        return (StatusCode::NOT_MODIFIED, cache).into_response();
    }
    let mime = mime_guess::from_path(&path).first_or_octet_stream();
    ([(header::CONTENT_TYPE, mime.as_ref().to_string())], cache, content.data).into_response()
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, http::Request, routing::get, Router};
    use tower::ServiceExt;

    use super::*;

    fn app() -> Router {
        Router::new().route("/assets/{*path}", get(serve))
    }

    async fn fetch(uri: &str, if_none_match: Option<&str>) -> Response {
        let mut req = Request::builder().uri(uri);
        if let Some(etag) = if_none_match {
            req = req.header(header::IF_NONE_MATCH, etag);
        }
        app().oneshot(req.body(Body::empty()).unwrap()).await.unwrap()
    }

    fn header_of(res: &Response, name: header::HeaderName) -> &str {
        res.headers().get(name).and_then(|v| v.to_str().ok()).unwrap_or_default()
    }

    #[test]
    fn the_url_carries_the_first_hex_digits_of_the_content_hash() {
        let content = Assets::get("app.css").unwrap();
        let full = hex::encode(content.metadata.sha256_hash());
        assert_eq!(url("/assets/app.css"), format!("/assets/app.css?v={}", &full[..12]));
        assert_eq!(url("/assets/nope.css"), "/assets/nope.css", "a missing file gets no version");
        assert_eq!(url("app.css"), "app.css", "only paths under /assets/ are versioned");
    }

    /// A script or stylesheet linked without its version would be re-checked on
    /// every navigation again.
    #[test]
    fn layouts_link_scripts_and_styles_with_their_version() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("templates");
        for name in ["base.html", "base_card.html", "launching.html"] {
            let html = std::fs::read_to_string(dir.join(name)).unwrap();
            let mut versioned = 0;
            for (i, _) in html.match_indices("\"/assets/") {
                let link = html[i + 1..].split('"').next().unwrap_or_default();
                if link.ends_with(".js") || link.ends_with(".css") {
                    assert!(html[..i].ends_with("crate::web::assets::url("), "{name}: {link} has no version");
                    versioned += 1;
                }
            }
            assert!(versioned > 0, "{name}: expected versioned links");
        }
    }

    #[tokio::test]
    async fn the_current_version_is_cached_as_immutable() {
        let res = fetch(&url("/assets/app.css"), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(header_of(&res, header::CACHE_CONTROL), "private, max-age=31536000, immutable");
        assert!(header_of(&res, header::CONTENT_TYPE).contains("css"));
        // Other query parameters next to it do not matter.
        let res = fetch(&format!("{}&x=1", url("/assets/app.js")), None).await;
        assert_eq!(header_of(&res, header::CACHE_CONTROL), IMMUTABLE);
    }

    #[tokio::test]
    async fn a_missing_or_old_version_must_revalidate() {
        let v = version(&Assets::get("app.css").unwrap());
        let last = if v.ends_with('0') { '1' } else { '0' };
        let old = format!("/assets/app.css?v={}{last}", &v[..VERSION_LEN - 1]);
        for uri in ["/assets/app.css", "/assets/app.css?v=", "/assets/app.css?v=000000000000", old.as_str()] {
            let res = fetch(uri, None).await;
            assert_eq!(res.status(), StatusCode::OK, "{uri}");
            assert_eq!(header_of(&res, header::CACHE_CONTROL), "no-cache", "{uri}");
            assert!(header_of(&res, header::ETAG).starts_with('"'), "{uri}");
        }
        // A longer prefix of the hash is not the version either.
        let content = Assets::get("app.css").unwrap();
        let full = hex::encode(content.metadata.sha256_hash());
        let res = fetch(&format!("/assets/app.css?v={full}"), None).await;
        assert_eq!(header_of(&res, header::CACHE_CONTROL), "no-cache");
    }

    /// `?v=A&v=B` names two builds at once: neither may pin it as immutable.
    #[tokio::test]
    async fn conflicting_versions_must_revalidate() {
        let v = version(&Assets::get("app.css").unwrap());
        for uri in [
            format!("/assets/app.css?v={v}&v=000000000000"),
            format!("/assets/app.css?v=000000000000&v={v}"),
            format!("/assets/app.css?v={v}&v={v}"),
            format!("/assets/app.css?v&v={v}"),
        ] {
            let res = fetch(&uri, None).await;
            assert_eq!(res.status(), StatusCode::OK, "{uri}");
            assert_eq!(header_of(&res, header::CACHE_CONTROL), "no-cache", "{uri}");
        }
    }

    #[tokio::test]
    async fn a_matching_etag_still_gets_a_304_with_or_without_the_version() {
        let etag = header_of(&fetch("/assets/app.css", None).await, header::ETAG).to_string();
        for (uri, policy) in [(url("/assets/app.css"), IMMUTABLE), ("/assets/app.css".to_string(), "no-cache")] {
            let res = fetch(&uri, Some(&etag)).await;
            assert_eq!(res.status(), StatusCode::NOT_MODIFIED, "{uri}");
            assert_eq!(header_of(&res, header::CACHE_CONTROL), policy, "{uri}");
            let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
            assert!(body.is_empty(), "{uri}");
        }
    }
}

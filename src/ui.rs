use std::sync::OnceLock;

use axum::{
    extract::Path,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};

pub(crate) const INDEX_HTML_TEMPLATE: &str = include_str!("ui.html");
const DASHBOARD_CSS: &str = include_str!("dashboard.css");
const DASHBOARD_JS: &str = include_str!("dashboard.js");
const LEGACY_CSS_REF: &str = "/assets/dashboard.css?v=2.10.1";
const LEGACY_JS_REF: &str = "/assets/dashboard.js?v=2.10.0";
const IMMUTABLE_CACHE_CONTROL: &str = "public, max-age=31536000, immutable";

// Pure-Rust FIPS 180-4 SHA-256 (first 64 bits hex) for deterministic, cross-build
// content-addressed asset URLs without adding any external crate dependency.
pub(crate) fn content_hash_16(bytes: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (bytes.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((bytes.len() + 9).div_ceil(64) * 64);
    padded.extend_from_slice(bytes);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    }
    format!("{:08x}{:08x}", h[0], h[1])
}

struct EmbeddedAsset {
    filename: String,
    path: String,
    etag: HeaderValue,
    body: &'static str,
    content_type: &'static str,
}

impl EmbeddedAsset {
    fn new(stem: &str, ext: &str, body: &'static str, content_type: &'static str) -> Self {
        let hash = content_hash_16(body.as_bytes());
        let filename = format!("{stem}.{hash}.{ext}");
        let path = format!("/assets/{filename}");
        let etag = HeaderValue::from_str(&format!("W/\"{hash}\"")).unwrap();
        Self {
            filename,
            path,
            etag,
            body,
            content_type,
        }
    }
}

fn css_asset() -> &'static EmbeddedAsset {
    static ASSET: OnceLock<EmbeddedAsset> = OnceLock::new();
    ASSET.get_or_init(|| {
        EmbeddedAsset::new("dashboard", "css", DASHBOARD_CSS, "text/css; charset=utf-8")
    })
}

fn js_asset() -> &'static EmbeddedAsset {
    static ASSET: OnceLock<EmbeddedAsset> = OnceLock::new();
    ASSET.get_or_init(|| {
        EmbeddedAsset::new(
            "dashboard",
            "js",
            DASHBOARD_JS,
            "text/javascript; charset=utf-8",
        )
    })
}

pub(crate) fn dashboard_css_path() -> &'static str {
    &css_asset().path
}

pub(crate) fn dashboard_js_path() -> &'static str {
    &js_asset().path
}

pub(crate) fn preload_link_header() -> HeaderValue {
    static LINK: OnceLock<HeaderValue> = OnceLock::new();
    LINK.get_or_init(|| {
        HeaderValue::from_str(&format!(
            "<{}>; rel=preload; as=style, <{}>; rel=preload; as=script",
            dashboard_css_path(),
            dashboard_js_path()
        ))
        .unwrap()
    })
    .clone()
}

pub(crate) fn index_html() -> &'static str {
    static HTML: OnceLock<String> = OnceLock::new();
    HTML.get_or_init(|| {
        assert!(
            INDEX_HTML_TEMPLATE.contains(LEGACY_CSS_REF)
                && INDEX_HTML_TEMPLATE.contains(LEGACY_JS_REF),
            "ui.html must contain the expected asset references"
        );
        INDEX_HTML_TEMPLATE
            .replacen(LEGACY_CSS_REF, dashboard_css_path(), 1)
            .replacen(LEGACY_JS_REF, dashboard_js_path(), 1)
    })
}

pub(crate) async fn security_headers(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let is_api = request.uri().path().starts_with("/api/") || request.uri().path() == "/health";
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        "content-security-policy",
        HeaderValue::from_static(
            "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; font-src 'self'; connect-src 'self'; object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        ),
    );
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("x-frame-options", HeaderValue::from_static("DENY"));
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    // Respect explicit handler Cache-Control (e.g. immutable on content-hashed assets
    // or no-store on dynamic HTML/404s); default unhashed assets to no-cache and APIs to no-store.
    headers
        .entry(header::CACHE_CONTROL)
        .or_insert_with(|| HeaderValue::from_static(if is_api { "no-store" } else { "no-cache" }));
    response
}

fn serve_asset(request: HeaderMap, asset: &EmbeddedAsset, cache_control: &'static str) -> Response {
    let opaque = asset.etag.to_str().unwrap().trim_start_matches("W/");
    let matches = request.get_all(header::IF_NONE_MATCH).iter().any(|value| {
        value.to_str().is_ok_and(|value| {
            value.split(',').any(|tag| {
                let tag = tag.trim();
                tag == "*" || tag.strip_prefix("W/").unwrap_or(tag) == opaque
            })
        })
    });
    let mut response = if matches {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        ([(header::CONTENT_TYPE, asset.content_type)], asset.body).into_response()
    };
    let headers = response.headers_mut();
    headers.insert(header::ETAG, asset.etag.clone());
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control),
    );
    response
}

// Compatibility routes retain safe revalidation for bookmarks and pre-f14 pages.
pub(crate) async fn dashboard_css(headers: HeaderMap) -> Response {
    serve_asset(headers, css_asset(), "no-cache")
}

pub(crate) async fn dashboard_js(headers: HeaderMap) -> Response {
    serve_asset(headers, js_asset(), "no-cache")
}

// Content-hashed asset route: serves immutable bytes only for an exact hash match.
pub(crate) async fn hashed_asset(Path(file): Path<String>, headers: HeaderMap) -> Response {
    if file == css_asset().filename {
        return serve_asset(headers, css_asset(), IMMUTABLE_CACHE_CONTROL);
    }
    if file == js_asset().filename {
        return serve_asset(headers, js_asset(), IMMUTABLE_CACHE_CONTROL);
    }
    let mut response = StatusCode::NOT_FOUND.into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_hash_is_deterministic_and_sensitive_to_changes() {
        // Known FIPS 180-4 SHA-256 prefix for "abc".
        assert_eq!(content_hash_16(b"abc"), "ba7816bf8f01cfea");
        assert_eq!(content_hash_16(b"body-a"), content_hash_16(b"body-a"));
        assert_ne!(content_hash_16(b"body-a"), content_hash_16(b"body-b"));
    }

    #[test]
    fn index_html_rewrites_asset_urls_to_current_content_hashes() {
        let html = index_html();
        assert!(html.contains(dashboard_css_path()));
        assert!(html.contains(dashboard_js_path()));
        assert!(!html.contains(LEGACY_CSS_REF));
        assert!(!html.contains(LEGACY_JS_REF));
    }
}

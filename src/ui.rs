use std::{collections::HashSet, fmt::Write as _, sync::OnceLock};

use axum::{
    extract::Path,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};

use crate::{
    models::{LastAttempt, PriceResponse, PriceStatus, QuoteKind, SourceFreshness},
    news::FeedResponse,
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

fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_json_for_script(json: &str) -> String {
    json.replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

fn format_usd(value: f64) -> String {
    let negative = value.is_sign_negative() && value != 0.0;
    let rounded = format!("{:.2}", value.abs());
    let (int_part, frac_part) = rounded.split_once('.').unwrap_or((&rounded, "00"));
    let mut grouped = String::with_capacity(int_part.len() + int_part.len() / 3);
    let len = int_part.len();
    for (i, ch) in int_part.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            grouped.push('\u{2009}');
        }
        grouped.push(ch);
    }
    if negative {
        format!("-${grouped}.{frac_part}")
    } else {
        format!("${grouped}.{frac_part}")
    }
}

fn quote_kind_label(kind: QuoteKind) -> &'static str {
    match kind {
        QuoteKind::Aggregate => "aggregate",
        QuoteKind::Spot => "spot",
        QuoteKind::LastTrade => "last trade",
        QuoteKind::Bid => "bid",
        QuoteKind::Unknown => "unknown",
    }
}

fn status_label(status: PriceStatus) -> &'static str {
    match status {
        PriceStatus::Live => "LIVE",
        PriceStatus::Degraded => "DEGRADED",
        PriceStatus::Stale => "STALE",
        PriceStatus::Unavailable => "UNAVAILABLE",
    }
}

pub(crate) fn render_index_html(
    price: Option<&PriceResponse>,
    news: Option<&FeedResponse>,
) -> String {
    let mut html = index_html().to_string();

    if let Some(data) = price
        && !data.sources.is_empty()
    {
        let label = status_label(data.status);
        let pill_class = match data.status {
            PriceStatus::Unavailable => "status-pill status-bad",
            PriceStatus::Degraded | PriceStatus::Stale => "status-pill status-warn",
            PriceStatus::Live => "status-pill",
        };
        html = html.replacen(
            r#"<span class="status-pill" id="status" role="status" aria-live="polite" aria-atomic="true">Connecting</span>"#,
            &format!(
                r#"<span class="{pill_class}" id="status" role="status" aria-live="polite" aria-atomic="true">{label}</span>"#
            ),
            1,
        );

        let fallback_mean = if data.average_price.is_none() {
            let stale_vals: Vec<f64> = data
                .sources
                .iter()
                .filter(|s| s.freshness == SourceFreshness::Stale)
                .map(|s| s.quote.price_usd)
                .collect();
            if stale_vals.is_empty() {
                None
            } else {
                Some(stale_vals.iter().sum::<f64>() / stale_vals.len() as f64)
            }
        } else {
            None
        };
        let (avg_class, avg_text) = match (data.average_price, fallback_mean) {
            (Some(avg), _) => ("hero-price", format_usd(avg)),
            (None, Some(stale_avg)) => ("hero-price hero-price--stale", format_usd(stale_avg)),
            (None, None) => ("hero-price", "Unavailable".to_string()),
        };
        html = html.replacen(
            r#"<p class="hero-price" id="avg">Loading...</p>"#,
            &format!(
                r#"<p class="{avg_class}" id="avg">{}</p>"#,
                escape_html(&avg_text)
            ),
            1,
        );

        let coverage_text = if data.coverage.fresh_source_count > 0 {
            format!(
                "{} of {} sources contribute · Fresh for less than {}s",
                data.coverage.fresh_source_count,
                data.coverage.configured_source_count,
                data.source_max_age_seconds
            )
        } else if fallback_mean.is_some() {
            format!(
                "0 of {} sources fresh · Showing last stored average{}",
                data.coverage.configured_source_count,
                if data.refreshing {
                    " while updating"
                } else {
                    ""
                }
            )
        } else {
            format!(
                "0 of {} sources contribute · Fresh for less than {}s",
                data.coverage.configured_source_count, data.source_max_age_seconds
            )
        };
        html = html.replacen(
            r#"<p class="hero-caption" id="coverage">Waiting for source coverage…</p>"#,
            &format!(
                r#"<p class="hero-caption" id="coverage">{}</p>"#,
                escape_html(&coverage_text)
            ),
            1,
        );

        let spread_text = data
            .spread
            .map(format_usd)
            .unwrap_or_else(|| "-".to_string());
        html = html.replacen(
            r#"<span class="value" id="spread">-</span>"#,
            &format!(
                r#"<span class="value" id="spread">{}</span>"#,
                escape_html(&spread_text)
            ),
            1,
        );

        html = html.replacen(
            r#"<dd class="value" id="viewers">0</dd>"#,
            &format!(
                r#"<dd class="value" id="viewers">{}</dd>"#,
                data.active_viewers
            ),
            1,
        );

        let mut names = Vec::new();
        let mut seen = HashSet::new();
        for s in &data.sources {
            if seen.insert(s.quote.source.as_str()) {
                names.push(s.quote.source.as_str());
            }
        }
        for h in &data.provider_health {
            if seen.insert(h.source.as_str()) {
                names.push(h.source.as_str());
            }
        }
        let mut cards = String::new();
        for name in names {
            let source = data.sources.iter().find(|s| s.quote.source == name);
            let health = data
                .provider_health
                .iter()
                .find(|h| h.source == name)
                .map(|h| &h.last_attempt);
            let value = source
                .map(|s| format_usd(s.quote.price_usd))
                .unwrap_or_else(|| "No quote".to_string());
            let unit = source.map_or_else(
                || "Waiting for a successful quote".to_string(),
                |s| format!("USD / BTC · {}", quote_kind_label(s.quote.quote_kind)),
            );
            let age = source
                .and_then(|s| s.age_seconds)
                .map_or_else(|| "Age unknown".to_string(), |secs| format!("{secs}s"));
            let _ = write!(
                cards,
                r#"<article class="source-card"><div class="panel source-card__surface"><h3 class="label">{}</h3><p class="value">{}</p><p class="source-unit">{}</p><p class="source-detail">{}</p>"#,
                escape_html(name),
                escape_html(&value),
                escape_html(&unit),
                escape_html(&age),
            );
            match health {
                Some(LastAttempt::Failure { error, .. }) => {
                    let _ = write!(
                        cards,
                        r#"<p class="source-error">Latest attempt failed: {}</p>"#,
                        escape_html(&error.message)
                    );
                }
                Some(LastAttempt::Success { .. }) => {}
                _ => {
                    cards.push_str(r#"<p class="source-detail">Latest attempt unknown</p>"#);
                }
            }
            cards.push_str("</div></article>");
        }
        if !cards.is_empty() {
            html = html.replacen(
                r#"<div class="sources-grid" id="sources"><p class="empty-state">Waiting for provider quotes…</p></div>"#,
                &format!(r#"<div class="sources-grid" id="sources">{cards}</div>"#),
                1,
            );
        }

        let note_text = if data.coverage.fresh_source_count > 0 {
            format!(
                "Showing {} contributing sources. Ages advance between server updates.",
                data.coverage.fresh_source_count
            )
        } else {
            "No fresh quotes qualify for the average. Retained quotes are shown with their ages."
                .to_string()
        };
        html = html.replacen(
            r#"<span id="note">Connecting to the price feed. Updates run while this tab is visible.</span>"#,
            &format!(r#"<span id="note">{}</span>"#, escape_html(&note_text)),
            1,
        );

        let mut warn_items = String::new();
        if data.warnings.is_empty() {
            warn_items.push_str("<li>None</li>");
        } else {
            for w in &data.warnings {
                let _ = write!(warn_items, "<li>{}</li>", escape_html(w));
            }
        }
        html = html.replacen(
            r#"<ul class="warnings" id="warnings"><li>Waiting for the first report…</li></ul>"#,
            &format!(r#"<ul class="warnings" id="warnings">{warn_items}</ul>"#),
            1,
        );
    }

    if let Some(feed) = news
        && let Some(items) = feed.items.as_deref()
        && !items.is_empty()
    {
        let mut list_html = String::new();
        for item in items.iter().take(30) {
            if !(item.link.starts_with("https://") || item.link.starts_with("http://")) {
                continue;
            }
            let _ = write!(
                list_html,
                r#"<li><a href="{}" target="_blank" rel="noopener noreferrer">{}</a></li>"#,
                escape_html(&item.link),
                escape_html(&item.title),
            );
        }
        if !list_html.is_empty() {
            let status_text = if feed.refreshing {
                "Bitcoin.com · Refreshing cached headlines"
            } else if feed.stale {
                "Bitcoin.com · Cached headlines — refresh temporarily unavailable"
            } else {
                "Bitcoin.com · RSS · Updates every 5 minutes"
            };
            html = html.replacen(
                r#"<p class="feed-status" id="feed-status" role="status">Loading Bitcoin.com RSS…</p>"#,
                &format!(
                    r#"<p class="feed-status" id="feed-status" role="status">{status_text}</p>"#
                ),
                1,
            );
            html = html.replacen(
                r#"<ul class="feed-list" id="feed-list"></ul>"#,
                &format!(r#"<ul class="feed-list" id="feed-list">{list_html}</ul>"#),
                1,
            );
        }
    }

    if price.is_some() || news.is_some() {
        let boot = serde_json::json!({
            "price": price,
            "news": news,
        });
        if let Ok(raw_json) = serde_json::to_string(&boot) {
            let safe_json = escape_json_for_script(&raw_json);
            let script_tag = format!(
                "<script id=\"initial-state\" type=\"application/json\">{safe_json}</script>\n    <script src=\"{}\" defer></script>",
                dashboard_js_path()
            );
            let needle = format!(r#"<script src="{}" defer></script>"#, dashboard_js_path());
            html = html.replacen(&needle, &script_tag, 1);
        }
    }

    html
}

pub(crate) async fn security_headers(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let path = request.uri().path();
    let is_api = path.starts_with("/api/") || path == "/health" || path == "/ready";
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

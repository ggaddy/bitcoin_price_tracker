use std::{collections::HashSet, future::Future, sync::Arc, time::Duration};

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode},
};
use serde::{Deserialize, Serialize};

use crate::state::AppState;

pub(crate) const NEWS_REFRESH_INTERVAL: Duration = Duration::from_secs(300);
const MAX_FEED_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const NEWS_REFRESH_TIMEOUT: Duration = Duration::from_secs(12);
pub(crate) const MAX_HEADLINES: usize = 30;
const MAX_TITLE_BYTES: usize = 2048;
const MAX_LINK_BYTES: usize = 4096;
const MAX_DATE_BYTES: usize = 128;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct NewsItem {
    pub(crate) title: String,
    pub(crate) link: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) pub_date: Option<String>,
}

impl NewsItem {
    pub(crate) fn valid(&self) -> bool {
        !self.title.trim().is_empty()
            && self.title.len() <= MAX_TITLE_BYTES
            && self.link.len() <= MAX_LINK_BYTES
            && self
                .pub_date
                .as_ref()
                .is_none_or(|date| date.len() <= MAX_DATE_BYTES)
            && reqwest::Url::parse(&self.link)
                .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.host().is_some())
    }
}

fn serialize_arc_items<S>(
    items: &Option<Arc<Vec<NewsItem>>>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match items {
        Some(list) => serializer.serialize_some(list.as_slice()),
        None => serializer.serialize_none(),
    }
}

#[derive(Serialize, PartialEq)]
pub(crate) struct FeedResponse {
    #[serde(serialize_with = "serialize_arc_items")]
    pub(crate) items: Option<Arc<Vec<NewsItem>>>,
    pub(crate) stale: bool,
    pub(crate) refreshing: bool,
}

fn strip_xml_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while !rest.is_empty() {
        let cdata = rest.find("<![CDATA[");
        let comment = rest.find("<!--");
        match (cdata, comment) {
            (Some(c), Some(m)) if c < m => {
                if let Some(end) = rest[c + 9..].find("]]>") {
                    let after = c + 9 + end + 3;
                    out.push_str(&rest[..after]);
                    rest = &rest[after..];
                } else {
                    out.push_str(rest);
                    break;
                }
            }
            (_, Some(m)) => {
                out.push_str(&rest[..m]);
                if let Some(end) = rest[m + 4..].find("-->") {
                    rest = &rest[m + 4 + end + 3..];
                } else {
                    break;
                }
            }
            _ => {
                out.push_str(rest);
                break;
            }
        }
    }
    out
}

fn decode_xml_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp + 1..];
        if let Some(semi) = rest.find(';') {
            let entity = &rest[..semi];
            let decoded = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => {
                    entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &rest[semi + 1..];
                continue;
            }
        }
        out.push('&');
    }
    out.push_str(rest);
    out
}

fn extract_element_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while !rest.is_empty() {
        if let Some(start) = rest.find("<![CDATA[") {
            out.push_str(&decode_xml_entities(&rest[..start]));
            let after_start = &rest[start + 9..];
            if let Some(end) = after_start.find("]]>") {
                out.push_str(&after_start[..end]);
                rest = &after_start[end + 3..];
            } else {
                out.push_str(after_start);
                break;
            }
        } else {
            out.push_str(&decode_xml_entities(rest));
            break;
        }
    }
    out.trim().to_string()
}

fn find_open_tag(haystack: &str, tag: &str) -> Option<(usize, usize)> {
    let needle = format!("<{tag}");
    let mut offset = 0;
    while let Some(rel) = haystack[offset..].find(&needle) {
        let start = offset + rel;
        let after_name = start + needle.len();
        let next_byte = haystack.as_bytes().get(after_name).copied();
        if matches!(next_byte, Some(b'>' | b' ' | b'\t' | b'\r' | b'\n' | b'/')) {
            if let Some(close_rel) = haystack[after_name..].find('>') {
                let end = after_name + close_rel + 1;
                if haystack[after_name..end].trim_end().ends_with("/>") {
                    offset = end;
                    continue;
                }
                return Some((start, end));
            }
            return None;
        }
        offset = after_name;
    }
    None
}

fn extract_tag_inner<'a>(block: &'a str, tag: &str) -> Option<&'a str> {
    let (_, content_start) = find_open_tag(block, tag)?;
    let close_tag = format!("</{tag}>");
    let rest = &block[content_start..];
    // Skip past CDATA blocks so a literal closing tag inside CDATA cannot truncate.
    let mut scan = 0;
    while scan < rest.len() {
        let next_cdata = rest[scan..].find("<![CDATA[").map(|i| scan + i);
        let next_close = rest[scan..].find(&close_tag).map(|i| scan + i);
        match (next_cdata, next_close) {
            (Some(c), Some(k)) if c < k => {
                let end = rest[c + 9..].find("]]>")?;
                scan = c + 9 + end + 3;
            }
            (_, Some(k)) => return Some(&rest[..k]),
            _ => return None,
        }
    }
    None
}

pub(crate) fn parse_rss_items(xml: &str) -> Result<Vec<NewsItem>, String> {
    if !xml.contains("<rss") || !xml.contains("<channel") {
        return Err("Upstream did not return an RSS feed".into());
    }
    let cleaned = strip_xml_comments(xml);
    let (_, channel_start) = find_open_tag(&cleaned, "channel")
        .ok_or_else(|| "Upstream did not return an RSS channel".to_string())?;
    let channel_rest = &cleaned[channel_start..];
    let channel = match channel_rest.rfind("</channel>") {
        Some(end) => &channel_rest[..end],
        None => channel_rest,
    };

    let mut items = Vec::new();
    let mut seen = HashSet::new();
    let mut rest = channel;
    while items.len() < MAX_HEADLINES {
        let Some((_, item_start)) = find_open_tag(rest, "item") else {
            break;
        };
        let after_open = &rest[item_start..];
        let Some(item_end) = after_open.find("</item>") else {
            break;
        };
        let block = &after_open[..item_end];
        rest = &after_open[item_end + 7..];

        let Some(raw_title) = extract_tag_inner(block, "title") else {
            continue;
        };
        let Some(raw_link) = extract_tag_inner(block, "link") else {
            continue;
        };
        let title = extract_element_text(raw_title);
        let link_text = extract_element_text(raw_link);
        if title.is_empty() || link_text.is_empty() {
            continue;
        }
        let Ok(url) = reqwest::Url::parse(&link_text) else {
            continue;
        };
        let item = NewsItem {
            title,
            link: url.to_string(),
            pub_date: extract_tag_inner(block, "pubDate")
                .map(extract_element_text)
                .filter(|text| !text.is_empty() && text.len() <= MAX_DATE_BYTES),
        };
        if item.valid() && seen.insert(item.link.clone()) {
            items.push(item);
        }
    }

    if items.is_empty() {
        return Err("RSS feed contained no valid headlines".into());
    }
    Ok(items)
}

async fn fetch_feed(client: &reqwest::Client, endpoint: &str) -> Result<Vec<NewsItem>, String> {
    let mut response = client
        .get(endpoint)
        .timeout(NEWS_REFRESH_TIMEOUT)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
        if bytes.len() + chunk.len() > MAX_FEED_BYTES {
            return Err("RSS response exceeded size limit".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    let xml = String::from_utf8(bytes).map_err(|error| error.to_string())?;
    parse_rss_items(&xml)
}

pub(crate) async fn bitcoin_news(
    State(state): State<AppState>,
) -> (StatusCode, HeaderMap, Json<FeedResponse>) {
    let client = state.client.clone();
    let endpoints = state.endpoints.clone();
    news_response(
        &state,
        async move { fetch_feed(&client, &endpoints.news).await },
    )
    .await
}

pub(crate) async fn trigger_news_refresh(state: &AppState) {
    let _ = trigger_or_read_news(state).await;
}

pub(crate) async fn trigger_or_read_news(state: &AppState) -> FeedResponse {
    let client = state.client.clone();
    let endpoints = state.endpoints.clone();
    let (_, _, Json(feed)) =
        news_response(
            state,
            async move { fetch_feed(&client, &endpoints.news).await },
        )
        .await;
    feed
}

pub(crate) fn project_published_news(
    state: &AppState,
    published: &crate::state::PublishedState,
) -> FeedResponse {
    let cache = &published.news;
    let expired = cache.checked_at.is_none_or(|at| {
        state.clock.now_monotonic().saturating_duration_since(at) >= NEWS_REFRESH_INTERVAL
    });
    FeedResponse {
        items: cache.items.clone(),
        stale: cache.stale || expired,
        refreshing: cache.refreshing,
    }
}

pub(crate) fn cached_news_snapshot(state: &AppState) -> Option<FeedResponse> {
    let published = state.published_state();
    let cache = &published.news;
    let items = cache.items.clone()?;
    let expired = cache.checked_at.is_none_or(|at| {
        state.clock.now_monotonic().saturating_duration_since(at) >= NEWS_REFRESH_INTERVAL
    });
    Some(FeedResponse {
        items: Some(items),
        stale: cache.stale || expired,
        refreshing: cache.refreshing,
    })
}

async fn news_response(
    state: &AppState,
    fetch: impl Future<Output = Result<Vec<NewsItem>, String>> + Send + 'static,
) -> (StatusCode, HeaderMap, Json<FeedResponse>) {
    // Fast lock-free read path via tokio::sync::watch; only contact StateActor
    // when the feed is expired and not already refreshing.
    let fast = state.published_state();
    let fast_expired = fast.news.checked_at.is_none_or(|at| {
        state.clock.now_monotonic().saturating_duration_since(at) >= NEWS_REFRESH_INTERVAL
    });
    let published = if fast_expired && !fast.news.refreshing && !state.is_stopping() {
        state.inspect_news(Box::pin(fetch)).await
    } else {
        fast
    };
    let cache = &published.news;
    let expired = cache.checked_at.is_none_or(|at| {
        state.clock.now_monotonic().saturating_duration_since(at) >= NEWS_REFRESH_INTERVAL
    });
    let mut headers = HeaderMap::new();
    let stale = cache.stale || expired;
    if cache.refreshing {
        let retry_after = if cache.items.is_none() { "1" } else { "2" };
        headers.insert("retry-after", HeaderValue::from_static(retry_after));
    }
    (
        if cache.items.is_some() {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        headers,
        Json(FeedResponse {
            items: cache.items.clone(),
            stale,
            refreshing: cache.refreshing,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_items(title: &str) -> Vec<NewsItem> {
        vec![NewsItem {
            title: title.into(),
            link: "https://news.bitcoin.com/story/".into(),
            pub_date: Some("Sat, 05 Dec 2026 10:00:00 +0000".into()),
        }]
    }

    #[test]
    fn parse_rss_items_trims_validates_deduplicates_and_preserves_literal_cdata() {
        let xml = r#"<?xml version="1.0"?>
        <rss version="2.0"><channel>
            <title>Channel Title Ignored</title>
            <!-- <item><title>Commented Out</title><link>https://example.com/x</link></item> -->
            <item>
                <title><![CDATA[Bitcoin <img src=x onerror=alert(1)>]]></title>
                <link>https://news.bitcoin.com/example/</link>
                <pubDate>Mon, 21 Sep 2026 12:00:00 GMT</pubDate>
                <description><![CDATA[huge unused description]]></description>
            </item>
            <item>
                <title>Unsafe link</title>
                <link>javascript:alert(1)</link>
            </item>
            <item>
                <title>Duplicate link ignored</title>
                <link>https://news.bitcoin.com/example/</link>
            </item>
            <item>
                <title>BTC &amp; Lightning &#x2014; Q4 &quot;Update&quot;</title>
                <link>http://news.bitcoin.com/q4?a=1&amp;b=2</link>
            </item>
        </channel></rss>"#;
        let items = parse_rss_items(xml).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title, "Bitcoin <img src=x onerror=alert(1)>");
        assert_eq!(items[0].link, "https://news.bitcoin.com/example/");
        assert_eq!(
            items[0].pub_date.as_deref(),
            Some("Mon, 21 Sep 2026 12:00:00 GMT")
        );
        assert_eq!(items[1].title, "BTC & Lightning \u{2014} Q4 \"Update\"");
        assert_eq!(items[1].link, "http://news.bitcoin.com/q4?a=1&b=2");
        assert_eq!(items[1].pub_date, None);
    }

    #[test]
    fn parse_rss_items_caps_at_thirty_and_rejects_empty_feeds() {
        let mut body = String::from("<rss><channel>");
        for i in 0..45 {
            body.push_str(&format!(
                "<item><title>Item {i}</title><link>https://news.bitcoin.com/{i}</link></item>"
            ));
        }
        body.push_str("</channel></rss>");
        let items = parse_rss_items(&body).unwrap();
        assert_eq!(items.len(), MAX_HEADLINES);
        assert_eq!(items[0].title, "Item 0");
        assert_eq!(items[29].title, "Item 29");
        assert!(parse_rss_items("<rss><channel/></rss>").is_err());
        assert!(parse_rss_items("not rss").is_err());
    }

    #[tokio::test]
    async fn cached_feed_and_failures_are_served_without_refetching() {
        use crate::state::PublishedNews;
        use std::time::Instant;

        let cached = Arc::new(sample_items("Cached headline"));
        for (items, stale, expected_status) in [
            (Some(cached.clone()), false, StatusCode::OK),
            (Some(cached.clone()), true, StatusCode::OK),
            (None, true, StatusCode::SERVICE_UNAVAILABLE),
        ] {
            let app = crate::test_support::TestApp::new().await;
            app.state
                .set_news_cache(PublishedNews {
                    checked_at: Some(Instant::now()),
                    items: items.clone(),
                    stale,
                    refreshing: false,
                })
                .await;
            let (status, headers, Json(body)) = bitcoin_news(State(app.state)).await;
            assert_eq!(status, expected_status);
            assert_eq!(body.items, items);
            assert_eq!(body.stale, stale);
            assert!(!body.refreshing);
            assert!(headers.get("cloudflare-cdn-cache-control").is_none());
        }
    }

    async fn settled(state: &AppState) {
        tokio::time::timeout(Duration::from_secs(1), async {
            while state.published_state().news.refreshing {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn cold_start_and_expired_readers_return_while_one_refresh_is_held() {
        use crate::state::PublishedNews;
        use tokio::sync::oneshot;
        let old = Arc::new(sample_items("Old headline"));
        let updated = sample_items("New headline");
        for previous in [None, Some(old.clone())] {
            let app = crate::test_support::TestApp::new().await;
            app.state
                .set_news_cache(PublishedNews {
                    checked_at: None,
                    items: previous.clone(),
                    stale: false,
                    refreshing: false,
                })
                .await;
            let (entered, started) = oneshot::channel();
            let (release, held) = oneshot::channel();
            let next = updated.clone();
            let (status, headers, Json(body)) = news_response(&app.state, async move {
                entered.send(()).unwrap();
                held.await.unwrap();
                Ok(next)
            })
            .await;
            started.await.unwrap();
            assert_eq!(
                status,
                if previous.is_some() {
                    StatusCode::OK
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                }
            );
            assert_eq!(
                headers["retry-after"],
                if previous.is_some() { "2" } else { "1" }
            );
            assert!(headers.get("cloudflare-cdn-cache-control").is_none());
            assert_eq!(body.items, previous);
            assert!(body.stale && body.refreshing);
            for _ in 0..64 {
                let (_, _, Json(body)) = tokio::time::timeout(
                    Duration::from_millis(100),
                    news_response(&app.state, std::future::pending()),
                )
                .await
                .unwrap();
                assert_eq!(body.items, previous);
                assert!(body.refreshing);
            }
            release.send(()).unwrap();
            settled(&app.state).await;
            let (_, headers, Json(body)) = news_response(&app.state, std::future::pending()).await;
            assert_eq!(body.items.as_deref(), Some(&updated));
            assert!(!body.stale && !body.refreshing);
            assert!(headers.get("cloudflare-cdn-cache-control").is_none());
        }
    }

    #[tokio::test]
    async fn failure_preserves_cached_feed_and_retries_only_after_backoff() {
        use crate::state::PublishedNews;
        let app = crate::test_support::TestApp::new().await;
        let old = Arc::new(sample_items("Old headline"));
        let recovered = sample_items("Recovered headline");
        app.state
            .set_news_cache(PublishedNews {
                checked_at: None,
                items: Some(old.clone()),
                stale: false,
                refreshing: false,
            })
            .await;
        let _ = news_response(&app.state, async { Err("fixture failure".into()) }).await;
        settled(&app.state).await;
        app.clock
            .advance_monotonic(NEWS_REFRESH_INTERVAL - Duration::from_secs(1));
        let (_, _, Json(body)) = news_response(&app.state, std::future::pending()).await;
        assert_eq!(body.items, Some(old));
        assert!(body.stale && !body.refreshing);
        app.clock.advance_monotonic(Duration::from_secs(1));
        let next = recovered.clone();
        let _ = news_response(&app.state, async move { Ok(next) }).await;
        settled(&app.state).await;
        let (_, _, Json(body)) = news_response(&app.state, std::future::pending()).await;
        assert_eq!(body.items.as_deref(), Some(&recovered));
        assert!(!body.stale && !body.refreshing);
    }

    #[tokio::test(start_paused = true)]
    async fn refresh_deadline_releases_single_flight_and_starts_failure_backoff() {
        let app = crate::test_support::TestApp::new().await;
        let _ = news_response(&app.state, std::future::pending()).await;
        tokio::task::yield_now().await;
        tokio::time::advance(NEWS_REFRESH_TIMEOUT).await;
        settled(&app.state).await;
        let (_, headers, Json(body)) = news_response(&app.state, std::future::pending()).await;
        assert!(body.stale && !body.refreshing);
        assert!(headers.is_empty());
    }

    #[tokio::test]
    async fn lease_failure_keeps_news_stale_without_fetching() {
        let app = crate::test_support::TestApp::new().await;
        app.rqlite.set_quorum_lost(true);
        let _ = news_response(&app.state, async { panic!("fetch without lease") }).await;
        settled(&app.state).await;
        let (_, _, Json(body)) =
            news_response(&app.state, async { panic!("bypassed backoff") }).await;
        assert!(body.stale && !body.refreshing);
        app.rqlite.set_quorum_lost(false);
        app.clock.advance(NEWS_REFRESH_INTERVAL);
        let _ = news_response(&app.state, async { Ok(sample_items("Recovered")) }).await;
        settled(&app.state).await;
        assert!(!cached_news_snapshot(&app.state).unwrap().stale);
    }

    #[tokio::test]
    async fn restored_news_keeps_its_original_age_and_revalidates_invalid_times() {
        use crate::test_support::{TEST_NOW, TestApp};
        for age in [299_i64, 300, 3600, -60, TEST_NOW] {
            let mut app = TestApp::new().await;
            app.state
                .rqlite
                .store_news(&sample_items("Stored"), TEST_NOW - age, false)
                .await
                .unwrap();
            app.restart().await;
            assert_eq!(cached_news_snapshot(&app.state).unwrap().stale, age != 299);
            app.clock.advance(Duration::from_secs(1));
            let (_, _, Json(body)) =
                news_response(&app.state, async { Ok(sample_items("Fresh")) }).await;
            assert!(body.stale && body.refreshing);
            assert_eq!(body.items.unwrap()[0].title, "Stored");
            settled(&app.state).await;
            assert_eq!(
                cached_news_snapshot(&app.state).unwrap().items.unwrap()[0].title,
                "Fresh"
            );
        }
    }

    #[tokio::test]
    async fn peer_sync_respects_age_and_newer_checks_of_identical_news() {
        use crate::test_support::{TEST_NOW, TestApp};
        let app = TestApp::new().await;
        for (age, stale) in [(3600, true), (100, false)] {
            app.state
                .rqlite
                .store_news(&sample_items("Same"), TEST_NOW - age, false)
                .await
                .unwrap();
            let mut rx = app.state.subscribe_state();
            rx.borrow_and_update();
            app.state.trigger_cluster_sync();
            tokio::time::timeout(Duration::from_secs(2), rx.changed())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(cached_news_snapshot(&app.state).unwrap().stale, stale);
        }
        app.clock.advance(Duration::from_secs(200));
        assert!(cached_news_snapshot(&app.state).unwrap().stale);
    }
}

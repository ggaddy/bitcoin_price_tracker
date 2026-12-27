use std::time::Duration;

use reqwest::{Client, ClientBuilder};

pub(crate) const REFRESH_INTERVAL_SECONDS: i64 = 10;
pub(crate) const SOURCE_MAX_AGE_SECONDS: u64 = 90;
pub(crate) const VIEWER_TTL_SECONDS: i64 = 15;
pub(crate) const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
pub(crate) const UPSTREAM_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const UPSTREAM_BODY_LIMIT: usize = 64 * 1024;
pub(crate) const RQLITE_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
pub(crate) const RQLITE_REQUEST_TIMEOUT: Duration = Duration::from_secs(4);
pub(crate) const DEFAULT_RQLITE_URL: &str = "http://127.0.0.1:4001";

pub(crate) fn upstream_client_builder() -> ClientBuilder {
    bounded_client_builder().https_only(true)
}

pub(crate) fn rqlite_client_builder() -> ClientBuilder {
    // Cluster-internal rqlite communication runs over Cilium WireGuard HTTP
    // without proxy environment inheritance or redirect following.
    Client::builder()
        .user_agent("bitcoin-price-tracker/0.1")
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(RQLITE_CONNECT_TIMEOUT)
        .timeout(RQLITE_REQUEST_TIMEOUT)
}

fn bounded_client_builder() -> ClientBuilder {
    Client::builder()
        .user_agent("bitcoin-price-tracker/0.1")
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(UPSTREAM_CONNECT_TIMEOUT)
        .timeout(UPSTREAM_REQUEST_TIMEOUT)
}

pub(crate) struct UpstreamEndpoints {
    pub(crate) coingecko: String,
    pub(crate) coinbase: String,
    pub(crate) kraken: String,
    pub(crate) gemini: String,
    pub(crate) news: String,
}

impl Default for UpstreamEndpoints {
    fn default() -> Self {
        Self {
            coingecko:
                "https://api.coingecko.com/api/v3/simple/price?ids=bitcoin&vs_currencies=usd"
                    .to_string(),
            coinbase: "https://api.coinbase.com/v2/prices/BTC-USD/spot".to_string(),
            kraken: "https://api.kraken.com/0/public/Ticker?pair=XBTUSD".to_string(),
            gemini: "https://api.gemini.com/v2/ticker/btcusd".to_string(),
            news: "https://news.bitcoin.com/feed/".to_string(),
        }
    }
}

pub(crate) fn validate_rqlite_url(raw: &str) -> Result<String, String> {
    let invalid =
        || "RQLITE_URL must be an HTTP(S) origin with a host and optional port only".to_string();
    let trimmed = raw.trim();
    let authority = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .ok_or_else(invalid)?
        .trim_end_matches('/');
    // Also disallow empty userinfo and paths that the URL parser would normalize away.
    if authority.is_empty()
        || authority.contains(['@', '/', '\\', '?', '#'])
        || authority.ends_with(':')
        || authority
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(invalid());
    }
    let url = reqwest::Url::parse(trimmed).map_err(|_| invalid())?;
    if url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.port() == Some(0)
    {
        return Err(invalid());
    }
    Ok(url.origin().ascii_serialization())
}

fn default_instance_id() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty() && value.len() <= 128)
        .unwrap_or_else(|| format!("tracker-{}", std::process::id()))
}

#[derive(Clone, Debug)]
pub(crate) struct RuntimeConfig {
    pub(crate) bind_address: std::net::SocketAddr,
    pub(crate) rqlite_url: String,
    pub(crate) instance_id: String,
    pub(crate) max_viewers: usize,
    pub(crate) requests_per_second: usize,
    pub(crate) concurrency: usize,
    pub(crate) max_connections: usize,
    pub(crate) shutdown_seconds: u64,
    pub(crate) background_refresh: bool,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            bind_address: "0.0.0.0:3000".parse().unwrap(),
            rqlite_url: DEFAULT_RQLITE_URL.to_string(),
            instance_id: default_instance_id(),
            max_viewers: 1000,
            requests_per_second: 250,
            concurrency: 64,
            max_connections: 512,
            shutdown_seconds: 25,
            background_refresh: true,
        }
    }
}

impl RuntimeConfig {
    // Keep at least one in sixteen origin sockets available for short requests.
    pub(crate) fn max_streams(&self) -> usize {
        self.max_connections - self.max_connections.div_ceil(16)
    }

    pub(crate) fn from_env() -> Result<Self, String> {
        Self::parse(|key| std::env::var(key).ok())
    }

    fn parse(get: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        fn positive(
            get: &impl Fn(&str) -> Option<String>,
            key: &str,
            default: usize,
            max: usize,
        ) -> Result<usize, String> {
            get(key).map_or(Ok(default), |value| {
                value
                    .parse::<usize>()
                    .ok()
                    .filter(|value| (1..=max).contains(value))
                    .ok_or_else(|| format!("{key} must be an integer from 1 to {max}"))
            })
        }
        let defaults = Self::default();
        let bind_address = get("BIND_ADDRESS").map_or(Ok(defaults.bind_address), |value| {
            value
                .parse::<std::net::SocketAddr>()
                .ok()
                .filter(|address| address.port() != 0)
                .ok_or_else(|| {
                    "BIND_ADDRESS must be an IP address and nonzero port, for example 0.0.0.0:3000"
                        .to_string()
                })
        })?;
        let rqlite_url = get("RQLITE_URL").map_or_else(
            || Ok(defaults.rqlite_url.clone()),
            |value| validate_rqlite_url(&value),
        )?;
        let instance_id = get("INSTANCE_ID")
            .or_else(|| get("HOSTNAME"))
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty() && value.len() <= 128)
            .unwrap_or(defaults.instance_id);
        let background_refresh = get("BACKGROUND_REFRESH").map_or(
            Ok(defaults.background_refresh),
            |value| match value.trim().to_ascii_lowercase().as_str() {
                "1" | "true" => Ok(true),
                "0" | "false" => Ok(false),
                _ => Err("BACKGROUND_REFRESH must be true, false, 1, or 0".to_string()),
            },
        )?;
        Ok(Self {
            bind_address,
            rqlite_url,
            instance_id,
            max_viewers: positive(&get, "MAX_VIEWERS", defaults.max_viewers, 100_000)?,
            requests_per_second: positive(
                &get,
                "REQUESTS_PER_SECOND",
                defaults.requests_per_second,
                10_000,
            )?,
            concurrency: positive(&get, "REQUEST_CONCURRENCY", defaults.concurrency, 1024)?,
            max_connections: positive(&get, "MAX_CONNECTIONS", defaults.max_connections, 4096)?,
            shutdown_seconds: positive(
                &get,
                "SHUTDOWN_SECONDS",
                defaults.shutdown_seconds as usize,
                120,
            )? as u64,
            background_refresh,
        })
    }
}

#[cfg(test)]
mod runtime_tests {
    use super::RuntimeConfig;

    #[test]
    fn operational_config_validates_bounds_and_addresses() {
        let defaults = RuntimeConfig::parse(|_| None).unwrap();
        assert_eq!(defaults.max_viewers, 1000);
        assert_eq!(defaults.rqlite_url, "http://127.0.0.1:4001");
        for key in [
            "MAX_VIEWERS",
            "REQUESTS_PER_SECOND",
            "REQUEST_CONCURRENCY",
            "MAX_CONNECTIONS",
            "SHUTDOWN_SECONDS",
        ] {
            for value in ["0", "-1", "bad", "999999999999999999999999"] {
                assert!(RuntimeConfig::parse(|name| (name == key).then(|| value.into())).is_err());
            }
        }
        for address in ["localhost:3000", "0.0.0.0:0", "bad"] {
            assert!(
                RuntimeConfig::parse(|key| (key == "BIND_ADDRESS").then(|| address.into()))
                    .is_err()
            );
        }
        for bad_url in [
            "",
            "ftp://localhost:4001",
            "http://",
            "http://bad host:4001",
            "http://user:pass@example.invalid",
            "https://@example.invalid",
            "https://example.invalid?token=foo",
            "https://example.invalid#fragment",
            "https://example.invalid/path/..",
            "http://example.invalid:99999",
            "http://example.invalid:0",
            "http://example.invalid:bad",
            "http:///example.invalid",
        ] {
            assert!(
                RuntimeConfig::parse(|key| (key == "RQLITE_URL").then(|| bad_url.into())).is_err()
            );
        }
        let custom_url = RuntimeConfig::parse(|key| {
            (key == "RQLITE_URL").then(|| "http://rqlite.bitcoin.svc.cluster.local:4001/".into())
        })
        .unwrap();
        assert_eq!(
            custom_url.rqlite_url,
            "http://rqlite.bitcoin.svc.cluster.local:4001"
        );
        let ipv6 = RuntimeConfig::parse(|key| (key == "BIND_ADDRESS").then(|| "[::1]:4000".into()))
            .unwrap();
        assert_eq!(ipv6.bind_address.port(), 4000);
    }
}

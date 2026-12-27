//! Opt-in process fixture for scripts/load_test.py; absent from production builds.
use std::{path::PathBuf, sync::Arc};

use crate::{
    config::{RuntimeConfig, UpstreamEndpoints, rqlite_client_builder, upstream_client_builder},
    lifecycle::{serve_tracker_until, shutdown_signal},
    rqlite::RqliteStore,
    state::AppState,
    test_support::MockRqlite,
    util::SystemClock,
};

#[tokio::test(flavor = "multi_thread")]
#[ignore = "disposable local server; run through python3 scripts/load_test.py"]
async fn serve() {
    // No production endpoint or persistent database can be supplied to this fixture.
    let directory = PathBuf::from(std::env::var("BTC_LOAD_DIRECTORY").expect("harness directory"));
    assert!(directory.is_dir());
    let upstream: std::net::SocketAddr = std::env::var("BTC_LOAD_UPSTREAM")
        .expect("local mock address")
        .parse()
        .unwrap();
    assert!(upstream.ip().is_loopback());
    let endpoint = |path| format!("http://{upstream}/{path}");
    let endpoints = UpstreamEndpoints {
        coingecko: endpoint("coingecko"),
        coinbase: endpoint("coinbase"),
        kraken: endpoint("kraken"),
        gemini: endpoint("gemini"),
        news: endpoint("news"),
    };
    let client = upstream_client_builder()
        .https_only(false)
        .no_proxy()
        .build()
        .unwrap();
    let mock_rqlite = MockRqlite::start().await;
    let rqlite = RqliteStore::new(rqlite_client_builder().build().unwrap(), mock_rqlite.url());
    rqlite.init_schema().await.unwrap();
    let config = RuntimeConfig {
        rqlite_url: mock_rqlite.url(),
        background_refresh: std::env::var("BTC_LOAD_BACKGROUND_REFRESH").as_deref() == Ok("1"),
        max_connections: if std::env::var("BTC_LOAD_EXTRA_SLOTS").as_deref() == Ok("1") {
            576
        } else {
            RuntimeConfig::default().max_connections
        },
        ..RuntimeConfig::default()
    };
    let state = AppState::with_dependencies(client, rqlite, endpoints, Arc::new(SystemClock))
        .with_config(config.clone());
    state.warm_price_cache().await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ready = serde_json::json!({
        "address": listener.local_addr().unwrap().to_string(),
        "max_viewers": config.max_viewers,
        "requests_per_second": config.requests_per_second,
        "request_concurrency": config.concurrency,
        "max_connections": config.max_connections,
        "max_streams": config.max_streams(),
    });
    std::fs::write(directory.join("ready.json"), ready.to_string()).unwrap();
    serve_tracker_until(listener, state, shutdown_signal())
        .await
        .unwrap();
    drop(mock_rqlite);
}

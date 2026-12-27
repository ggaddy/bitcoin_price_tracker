use std::time::Duration;

use axum::http::StatusCode;
use serde_json::json;

use crate::{
    config::UPSTREAM_REQUEST_TIMEOUT,
    presence::active_viewer_count,
    pricing::UpstreamSource,
    test_support::{FixtureResponse, MockQuoteRow, MockSnapshotMeta, TEST_NOW, TestApp},
};

// Earlier regressions compare retained quote values; age and freshness now
// legitimately change on every response. Dedicated freshness tests assert metadata.
fn quote_values(data: &serde_json::Value) -> serde_json::Value {
    data["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|source| json!({"source": source["source"], "price_usd": source["price_usd"]}))
        .collect()
}

// Exercise the public JSON types on real routes, including empty/error responses.
fn assert_freshness_contract(data: &serde_json::Value, status: &str, fresh: usize) {
    assert_eq!(data["status"], status);
    assert_eq!(data["stale"], status != "LIVE");
    assert_eq!(data["source_max_age_seconds"], 90);
    assert!(data["evaluated_at_unix"].is_i64());
    assert!(data["fetched_at_unix"].is_i64());
    assert!(data["fetched_age_seconds"].is_null() || data["fetched_age_seconds"].is_i64());
    assert!(data["refresh_succeeded"].is_boolean());
    assert!(data["refreshing"].is_boolean());
    assert!(data["warnings"].is_array());
    assert_eq!(data["coverage"]["configured_source_count"], 4);
    assert_eq!(data["coverage"]["fresh_source_count"], fresh);
    assert_eq!(
        data["coverage"]["contributing_sources"]
            .as_array()
            .unwrap()
            .len(),
        fresh
    );
    for key in ["average_price", "spread"] {
        if fresh == 0 {
            assert!(data[key].is_null());
        } else {
            assert!(data[key].is_number());
        }
    }
    for source in data["sources"].as_array().unwrap() {
        assert!(source["source"].is_string());
        assert!(source["price_usd"].as_f64().unwrap() > 0.0);
        assert!(source["quote_kind"].is_string());
        assert!(
            source["last_success_at_unix"].is_null() || source["last_success_at_unix"].is_i64()
        );
        assert!(source["age_seconds"].is_null() || source["age_seconds"].is_i64());
        assert!(source["freshness"].is_string());
    }
}

#[tokio::test]
async fn registration_returns_cached_prices_without_waiting_and_keeps_heartbeats_lightweight() {
    use axum::http::Method;
    let app = TestApp::new().await;
    app.presence(true).await;
    app.refresh_and_price().await;
    let provider = app.upstreams.provider(UpstreamSource::CoinGecko);
    provider.wait_for_request().await;
    let release = provider.hold_responses();
    app.clock.advance(Duration::from_secs(10));
    let (status, startup) = tokio::time::timeout(
        Duration::from_secs(1),
        app.request(
            Method::POST,
            "/api/presence",
            Some(json!({"session_id": "startup", "active": true, "include_price": true})),
        ),
    )
    .await
    .expect("registration returns before provider I/O finishes");
    assert_eq!(status, StatusCode::OK);
    assert_eq!(startup["active_viewers"], 2);
    assert_eq!(startup["price"]["active_viewers"], 2);
    assert_freshness_contract(&startup["price"], "LIVE", 4);
    assert_eq!(startup["price"]["average_price"], 100150.0);
    assert_eq!(startup["price"]["sources"][0]["age_seconds"], 10);
    assert_eq!(startup["price"]["refreshing"], true);
    provider.wait_for_request().await;
    let (_, heartbeat) = app
        .request(
            Method::POST,
            "/api/presence",
            Some(json!({"session_id": "startup", "active": true})),
        )
        .await;
    assert_eq!(heartbeat, json!({"active_viewers": 2}));
    assert_eq!(app.upstreams.request_counts(), [2, 1, 1, 1]);
    release.add_permits(1);
    app.wait_for_refresh().await;
}

#[tokio::test]
async fn startup_cached_quotes_keep_stale_status_while_a_full_refresh_is_held() {
    use axum::http::Method;
    let app = TestApp::new().await;
    app.presence(true).await;
    app.refresh_and_price().await;
    let provider = app.upstreams.provider(UpstreamSource::CoinGecko);
    provider.wait_for_request().await;
    let release = provider.hold_responses();
    app.clock.advance(Duration::from_secs(91));
    let (_, startup) = app
        .request(
            Method::POST,
            "/api/presence",
            Some(json!({"session_id": "startup", "active": true, "include_price": true})),
        )
        .await;
    assert_freshness_contract(&startup["price"], "STALE", 0);
    assert_eq!(startup["price"]["sources"][0]["age_seconds"], 91);
    assert_eq!(startup["price"]["refreshing"], true);
    provider.wait_for_request().await;
    release.add_permits(1);
    app.wait_for_refresh().await;
    assert_eq!(app.price().await.1["status"], "LIVE");
    assert_eq!(app.upstreams.request_counts(), [2; 4]);
}

#[tokio::test]
async fn cold_registration_admits_viewer_and_reports_unavailable_while_background_refresh_runs() {
    use axum::http::Method;
    let app = TestApp::new().await;
    let release = app
        .upstreams
        .provider(UpstreamSource::CoinGecko)
        .hold_responses();
    let (status, startup) = tokio::time::timeout(
        Duration::from_secs(1),
        app.request(
            Method::POST,
            "/api/presence",
            Some(json!({"session_id": "startup", "active": true, "include_price": true})),
        ),
    )
    .await
    .expect("cold registration does not wait for providers");
    assert_eq!(status, StatusCode::OK);
    assert_eq!(startup["active_viewers"], 1);
    assert_freshness_contract(&startup["price"], "UNAVAILABLE", 0);
    assert_eq!(startup["price"]["refreshing"], true);
    app.upstreams
        .provider(UpstreamSource::CoinGecko)
        .wait_for_request()
        .await;
    release.add_permits(1);
    app.wait_for_refresh().await;
    assert_eq!(app.price().await.1["status"], "LIVE");
    assert_eq!(app.upstreams.request_counts(), [1; 4]);
}

#[tokio::test]
async fn startup_snapshot_cannot_bypass_admission_or_activate_an_inactive_viewer() {
    use axum::http::Method;
    let mut app = TestApp::new().await;
    app.configure(crate::config::RuntimeConfig {
        max_viewers: 1,
        ..Default::default()
    });
    for (session_id, active, expected) in [
        ("bad/id", true, StatusCode::BAD_REQUEST),
        ("inactive", false, StatusCode::OK),
    ] {
        let (status, data) = app
            .request(
                Method::POST,
                "/api/presence",
                Some(json!({"session_id": session_id, "active": active, "include_price": true})),
            )
            .await;
        assert_eq!(status, expected);
        assert!(data.get("price").is_none());
        assert_eq!(app.upstreams.request_counts(), [0; 4]);
    }
    app.presence_for("admitted", true).await;
    let (status, denied) = app
        .request(
            Method::POST,
            "/api/presence",
            Some(json!({"session_id": "denied", "active": true, "include_price": true})),
        )
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(denied.get("price").is_none());
    assert_eq!(app.upstreams.request_counts(), [0; 4]);
    assert_eq!(active_viewer_count(&app.state), 1);
}

#[tokio::test]
async fn legacy_database_recovers_through_partial_refresh_and_restart() {
    for with_refreshed_source in [false, true] {
        let mut app = TestApp::with_rqlite_seed(|db| {
            db.snapshot_meta = Some(MockSnapshotMeta {
                fetched_at_unix: 1699999900,
                warnings_json: "[]".to_string(),
                refreshed_source: with_refreshed_source.then(|| "CoinGecko".to_string()),
            });
            for (source, price_usd, kind) in [
                ("CoinGecko", 90000.0, "aggregate"),
                ("Coinbase", 90001.0, "spot"),
                ("Kraken", 90002.0, "last_trade"),
                ("Gemini", 90003.0, "bid"),
            ] {
                db.source_quotes.insert(
                    source.to_string(),
                    MockQuoteRow {
                        price_usd,
                        last_success_at_unix: None,
                        quote_kind: kind.to_string(),
                    },
                );
            }
        })
        .await;
        let (http, legacy) = app.refresh_and_price().await;
        assert_eq!(http, StatusCode::OK);
        assert_freshness_contract(&legacy, "STALE", 0);
        for source in legacy["sources"].as_array().unwrap() {
            assert!(source["last_success_at_unix"].is_null());
            assert_eq!(source["freshness"], "unknown");
        }
        app.restart().await;
        assert_eq!(
            app.refresh_and_price().await.1["sources"],
            legacy["sources"]
        );
        app.upstreams
            .provider(UpstreamSource::Coinbase)
            .set_response(FixtureResponse::json(json!({})));
        app.presence(true).await;
        let (_, partial) = app.refresh_and_price().await;
        assert_freshness_contract(&partial, "DEGRADED", 3);
        assert_eq!(partial["sources"][1]["price_usd"], 90001.0);
        assert!(partial["sources"][1]["last_success_at_unix"].is_null());
        assert_eq!(
            partial["provider_health"][1]["last_attempt"]["outcome"],
            "failure"
        );
        app.restart().await;
        let (_, restarted) = app.refresh_and_price().await;
        assert_freshness_contract(&restarted, "DEGRADED", 3);
        assert_eq!(restarted["sources"], partial["sources"]);
        assert_eq!(restarted["provider_health"], partial["provider_health"]);
        app.clock.advance(Duration::from_secs(90));
        assert_freshness_contract(&app.refresh_and_price().await.1, "STALE", 0);
        app.upstreams
            .provider(UpstreamSource::Coinbase)
            .set_response(FixtureResponse::json(json!({
                "data": {"base": "BTC", "currency": "USD", "amount": "100100.00"}
            })));
        app.presence(true).await;
        let (http, recovered) = app.refresh_and_price().await;
        assert_eq!(http, StatusCode::OK);
        assert_freshness_contract(&recovered, "LIVE", 4);
        assert_eq!(recovered["average_price"], 100150.0);
        for source in recovered["sources"].as_array().unwrap() {
            assert_eq!(source["last_success_at_unix"], TEST_NOW + 90);
            assert_eq!(source["age_seconds"], 0);
        }
        app.restart().await;
        assert_freshness_contract(&app.refresh_and_price().await.1, "LIVE", 4);
        assert_eq!(app.upstreams.request_counts(), [2; 4]);
    }
}

#[tokio::test]
async fn unavailable_and_database_read_failure_expose_consistent_contracts() {
    let app = TestApp::new().await;
    let (http, empty) = app.refresh_and_price().await;
    assert_eq!(http, StatusCode::SERVICE_UNAVAILABLE);
    assert_freshness_contract(&empty, "UNAVAILABLE", 0);
    assert_eq!(empty["sources"], json!([]));
    assert_eq!(empty["provider_health"].as_array().unwrap().len(), 4);
    assert_eq!(empty["fetched_at_unix"], 0);
    assert!(empty["fetched_age_seconds"].is_null());
    for source in UpstreamSource::ALL {
        app.upstreams
            .provider(source)
            .set_response(FixtureResponse::json(json!({})));
    }
    app.presence(true).await;
    let (http, failed) = app.refresh_and_price().await;
    assert_eq!(http, StatusCode::SERVICE_UNAVAILABLE);
    assert_freshness_contract(&failed, "UNAVAILABLE", 0);
    for health in failed["provider_health"].as_array().unwrap() {
        assert_eq!(health["last_attempt"]["outcome"], "failure");
        assert!(health["last_attempt"]["attempted_at_unix"].is_i64());
        assert!(health["last_attempt"]["error"]["message"].is_string());
        assert!(health["last_attempt"]["error"]["http_status"].is_null());
    }
    app.rqlite.mutate_data(|db| {
        db.provider_health
            .get_mut("CoinGecko")
            .unwrap()
            .attempt_outcome = "private_health".to_string();
    });
    app.state.clear_price_cache().await;
    let (http, unreadable) = app.refresh_and_price().await;
    assert_eq!(http, StatusCode::INTERNAL_SERVER_ERROR);
    assert_freshness_contract(&unreadable, "UNAVAILABLE", 0);
    assert_eq!(unreadable["sources"], json!([]));
    assert_eq!(unreadable["provider_health"], json!([]));
    assert_eq!(
        unreadable["warnings"],
        json!(["Failed to load stored price data."])
    );
    assert!(!unreadable.to_string().contains("private_health"));
}

#[tokio::test]
async fn source_expiry_changes_coverage_without_refreshing_retained_quotes() {
    let app = TestApp::new().await;
    app.presence(true).await;
    assert_eq!(app.refresh_and_price().await.1["status"], "LIVE");
    for seconds in [10, 10, 10, 10, 10, 10, 10, 10, 9] {
        app.clock.advance(Duration::from_secs(seconds));
        app.presence(true).await;
    }
    let (_, at_89) = app.refresh_and_price().await;
    assert_eq!(at_89["status"], "LIVE");
    assert_eq!(at_89["sources"][1]["age_seconds"], 89);
    app.clock.advance(Duration::from_secs(1));
    let (_, at_90) = app.refresh_and_price().await;
    assert_eq!(at_90["fetched_age_seconds"], 1);
    assert_eq!(at_90["status"], "DEGRADED");
    assert_eq!(at_90["stale"], true);
    assert_eq!(at_90["average_price"], 100000.0);
    assert_eq!(at_90["spread"], 0.0);
    assert_eq!(at_90["sources"][1]["freshness"], "stale");
    assert_eq!(
        at_90["coverage"],
        json!({"configured_source_count": 4, "fresh_source_count": 1, "contributing_sources": ["CoinGecko"]})
    );
    app.clock.advance(Duration::from_secs(89));
    let (status, expired) = app.refresh_and_price().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(expired["status"], "STALE");
    assert!(expired["average_price"].is_null());
    assert!(expired["spread"].is_null());
    assert_eq!(expired["sources"].as_array().unwrap().len(), 4);
    assert_eq!(app.upstreams.request_counts(), [2, 1, 1, 1]);
}

#[tokio::test]
async fn unknown_and_future_observations_do_not_reuse_snapshot_aggregates() {
    let app = TestApp::new().await;
    app.presence(true).await;
    app.refresh_and_price().await;
    app.presence(false).await;
    app.rqlite.mutate_data(|db| {
        db.source_quotes
            .get_mut("CoinGecko")
            .unwrap()
            .last_success_at_unix = None;
        db.source_quotes
            .get_mut("Coinbase")
            .unwrap()
            .last_success_at_unix = Some(1700000001);
        db.source_quotes
            .get_mut("Kraken")
            .unwrap()
            .last_success_at_unix = Some(1699999910);
        db.source_quotes
            .get_mut("Gemini")
            .unwrap()
            .last_success_at_unix = Some(1699999911);
    });
    app.state.clear_price_cache().await;
    let (_, data) = app.refresh_and_price().await;
    assert_eq!(data["sources"][0]["freshness"], "unknown");
    assert_eq!(data["sources"][1]["freshness"], "future");
    assert!(data["sources"][0]["age_seconds"].is_null());
    assert!(data["sources"][1]["age_seconds"].is_null());
    assert_eq!(data["sources"][2]["age_seconds"], 90);
    assert_eq!(data["average_price"], 100300.0);
    assert_eq!(data["spread"], 0.0);
    assert_eq!(data["status"], "DEGRADED");
    app.rqlite.mutate_data(|db| {
        for quote in db.source_quotes.values_mut() {
            quote.last_success_at_unix = None;
        }
    });
    app.state.clear_price_cache().await;
    let (status, unknown) = app.refresh_and_price().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(unknown["status"], "STALE");
    assert!(unknown["average_price"].is_null());
    app.rqlite.mutate_data(|db| {
        for quote in db.source_quotes.values_mut() {
            quote.price_usd = 0.0;
        }
    });
    app.state.clear_price_cache().await;
    let (status, invalid) = app.refresh_and_price().await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(invalid["status"], "UNAVAILABLE");
    assert_eq!(invalid["sources"], json!([]));
}

#[tokio::test]
async fn fresh_retained_quote_after_provider_failure_contributes_but_is_degraded() {
    let app = TestApp::new().await;
    app.presence(true).await;
    app.refresh_and_price().await;
    app.clock.advance(Duration::from_secs(10));
    app.upstreams
        .provider(UpstreamSource::CoinGecko)
        .set_response(FixtureResponse::json(json!({})));
    let (_, data) = app.refresh_and_price().await;
    assert_eq!(data["status"], "DEGRADED");
    assert_eq!(data["stale"], true);
    assert_eq!(data["coverage"]["fresh_source_count"], 4);
    assert_eq!(data["average_price"], 100150.0);
    assert_eq!(data["sources"][0]["freshness"], "fresh");
    assert_eq!(data["sources"][0]["last_success_at_unix"], TEST_NOW);
}

#[tokio::test]
async fn all_rate_limited_providers_wait_without_consuming_pending_activation() {
    use axum::http::{HeaderValue, header::RETRY_AFTER};
    use std::time::UNIX_EPOCH;

    // Exercise header parsing through the actual HTTP adapters and coordinator.
    for hint in [
        "60".to_string(),
        httpdate::fmt_http_date(UNIX_EPOCH + Duration::from_secs((TEST_NOW + 60) as u64)),
    ] {
        let app = TestApp::new().await;
        for source in UpstreamSource::ALL {
            let mut response = FixtureResponse::json(json!({}));
            response.status = StatusCode::TOO_MANY_REQUESTS;
            response
                .headers
                .insert(RETRY_AFTER, HeaderValue::from_str(&hint).unwrap());
            app.upstreams.provider(source).set_response(response);
        }
        app.presence(true).await;
        assert_eq!(
            app.refresh_and_price().await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        app.presence(false).await;
        app.presence(true).await;
        for seconds in [10, 10, 10, 10, 10, 9] {
            app.clock.advance(Duration::from_secs(seconds));
            app.presence(true).await;
            for _ in 0..3 {
                let (_, cached) = app.refresh_and_price().await;
                assert!(
                    cached["refresh_skipped_reason"]
                        .as_str()
                        .unwrap()
                        .contains("all providers")
                );
            }
            assert_eq!(app.upstreams.request_counts(), [1; 4]);
        }
        app.clock.advance(Duration::from_secs(1));
        app.upstreams
            .provider(UpstreamSource::CoinGecko)
            .set_response(FixtureResponse::json(json!({"bitcoin": {"usd": 123000}})));
        let (status, recovered) = app.refresh_and_price().await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(recovered["average_price"], 123000.0);
        // A pending activation still attempts every eligible provider at exactly 60s.
        assert_eq!(app.upstreams.request_counts(), [2; 4]);
        app.upstreams
            .provider(UpstreamSource::CoinGecko)
            .set_response(FixtureResponse::json(json!({})));
        app.clock.advance(Duration::from_secs(10));
        app.presence(true).await;
        assert_eq!(app.refresh_and_price().await.1["refresh_succeeded"], false);
        assert_eq!(app.upstreams.request_counts(), [3, 2, 2, 2]);
        app.clock.advance(Duration::from_secs(10));
        app.presence(false).await;
        app.presence(true).await;
        app.refresh_and_price().await;
        // Recovery reset CoinGecko's backoff: its next failure waits 10s, not 20s.
        assert_eq!(
            app.upstreams
                .provider(UpstreamSource::CoinGecko)
                .request_count(),
            4
        );
    }
}

#[tokio::test]
async fn rate_limited_provider_does_not_block_healthy_rotation_or_lose_retry_on_write_failure() {
    use axum::http::{HeaderValue, header::RETRY_AFTER};

    let app = TestApp::new().await;
    app.presence(true).await;
    app.refresh_and_price().await;
    app.rqlite.set_fail_data_writes(Some("test write failure"));
    let mut response = FixtureResponse::json(json!({}));
    response.status = StatusCode::TOO_MANY_REQUESTS;
    response
        .headers
        .insert(RETRY_AFTER, HeaderValue::from_static("120"));
    app.upstreams
        .provider(UpstreamSource::CoinGecko)
        .set_response(response);
    app.clock.advance(Duration::from_secs(10));
    app.presence(false).await;
    app.presence(true).await;
    let (_, failed_write) = app.refresh_and_price().await;
    assert_eq!(failed_write["refresh_succeeded"], false);
    assert!(
        failed_write["warnings"]
            .to_string()
            .contains("Failed to store")
    );
    assert_eq!(app.upstreams.request_counts(), [2; 4]);
    app.rqlite.set_fail_data_writes(None);
    for _ in 0..4 {
        app.clock.advance(Duration::from_secs(10));
        app.presence(true).await;
        assert_eq!(app.refresh_and_price().await.1["refresh_succeeded"], true);
    }
    assert_eq!(app.upstreams.request_counts(), [2, 4, 3, 3]);
}

#[tokio::test]
async fn partial_cold_start_keeps_the_only_successful_provider() {
    let app = TestApp::new().await;
    for source in [
        UpstreamSource::CoinGecko,
        UpstreamSource::Coinbase,
        UpstreamSource::Kraken,
    ] {
        app.upstreams
            .provider(source)
            .set_response(FixtureResponse::json(json!({})));
    }
    let release = app
        .upstreams
        .provider(UpstreamSource::Gemini)
        .hold_responses();
    app.presence(true).await;
    let response = app.refresh_and_price();
    tokio::pin!(response);
    tokio::select! {
        _ = async {
            for source in UpstreamSource::ALL {
                app.upstreams.provider(source).wait_for_request().await;
            }
        } => {}
        _ = &mut response => panic!("a failed provider cancelled the held successful provider"),
    }
    release.add_permits(1);
    let (status, data) = response.await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(data["refresh_succeeded"], true);
    assert_eq!(
        quote_values(&data),
        json!([{"source": "Gemini", "price_usd": 100_300.0}])
    );
    assert_eq!(data["average_price"], 100_300.0);
    assert_eq!(data["spread"], 0.0);
    let refreshed_source = app
        .rqlite
        .snapshot_data()
        .snapshot_meta
        .unwrap()
        .refreshed_source
        .unwrap();
    assert_eq!(refreshed_source, "Gemini");
    assert_eq!(data["warnings"].as_array().unwrap().len(), 3);
    for source in ["CoinGecko", "Coinbase", "Kraken"] {
        assert!(
            data["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|warning| warning.as_str().unwrap().contains(source))
        );
    }
    assert_eq!(app.upstreams.request_counts(), [1; 4]);
    let (_, cached) = app.refresh_and_price().await;
    assert_eq!(cached["warnings"], data["warnings"]);
    assert_eq!(quote_values(&cached), quote_values(&data));
    assert_eq!(cached["refresh_succeeded"], true);
    assert_eq!(app.upstreams.request_counts(), [1; 4]);
}

#[tokio::test]
async fn invalid_provider_data_retains_valid_observations_and_records_failure_health() {
    use crate::models::LastAttempt;

    let app = TestApp::new().await;
    app.presence(true).await;
    app.refresh_and_price().await;
    let before = app.state.rqlite.load_price_state().await.unwrap();
    for (source, body) in [
        (UpstreamSource::CoinGecko, json!({"bitcoin": {"usd": -1}})),
        (
            UpstreamSource::Coinbase,
            json!({"data": {"base": "ETH", "currency": "USD", "amount": "1000"}}),
        ),
        (
            UpstreamSource::Kraken,
            json!({"error": ["EGeneral:bad response"], "result": {"XXBTZUSD": {"c": ["100000"]}}}),
        ),
        (
            UpstreamSource::Gemini,
            json!({"symbol": "ETHUSD", "bid": "1000"}),
        ),
    ] {
        app.upstreams
            .provider(source)
            .set_response(FixtureResponse::json(body));
    }
    app.clock.advance(Duration::from_secs(10));
    app.presence(false).await;
    app.presence(true).await;
    let (_, failed) = app.refresh_and_price().await;
    assert_eq!(failed["refresh_succeeded"], false);
    let stored = app.state.rqlite.load_price_state().await.unwrap();
    assert_eq!(stored.snapshot, before.snapshot);
    assert!(stored.provider_health.iter().all(|health| matches!(health.last_attempt, LastAttempt::Failure { attempted_at_unix, .. } if attempted_at_unix == TEST_NOW + 10)));
    for (source, body) in [
        (
            UpstreamSource::CoinGecko,
            json!({"bitcoin": {"usd": 100000}}),
        ),
        (
            UpstreamSource::Coinbase,
            json!({"data": {"base": "BTC", "currency": "USD", "amount": "100100"}}),
        ),
        (
            UpstreamSource::Kraken,
            json!({"error": [], "result": {"XXBTZUSD": {"c": ["100200"]}}}),
        ),
        (
            UpstreamSource::Gemini,
            json!({"symbol": "BTCUSD", "bid": "100300"}),
        ),
    ] {
        app.upstreams
            .provider(source)
            .set_response(FixtureResponse::json(body));
    }
    app.clock.advance(Duration::from_secs(10));
    app.presence(false).await;
    app.presence(true).await;
    assert_eq!(app.refresh_and_price().await.1["refresh_succeeded"], true);
    let recovered = app.state.rqlite.load_price_state().await.unwrap();
    assert!(recovered.provider_health.iter().all(|health| matches!(health.last_attempt, LastAttempt::Success { attempted_at_unix } if attempted_at_unix == TEST_NOW + 20)));
}

#[tokio::test]
async fn invalid_retained_quote_is_excluded_when_healthy_providers_refresh() {
    let app = TestApp::new().await;
    app.presence(true).await;
    app.refresh_and_price().await;
    app.rqlite.mutate_data(|db| {
        db.source_quotes.get_mut("CoinGecko").unwrap().price_usd = -1.0;
    });
    app.state.clear_price_cache().await;
    app.upstreams
        .provider(UpstreamSource::CoinGecko)
        .set_response(FixtureResponse::json(json!({})));
    app.clock.advance(Duration::from_secs(10));
    app.presence(false).await;
    app.presence(true).await;
    assert_eq!(app.refresh_and_price().await.1["refresh_succeeded"], true);
    let stored = app.state.rqlite.load_price_state().await.unwrap();
    let quotes = stored.snapshot.unwrap().sources;
    assert_eq!(quotes.len(), 3);
    assert!(
        quotes
            .iter()
            .all(|quote| quote.source != "CoinGecko" && quote.price_usd > 0.0)
    );
}

#[tokio::test]
async fn partial_refresh_preserves_failed_quote_observation_and_health_survives_restart() {
    use crate::models::{LastAttempt, QuoteKind};

    let mut app = TestApp::new().await;
    app.presence(true).await;
    app.refresh_and_price().await;
    let original = app.state.rqlite.load_price_state().await.unwrap();
    let old_quotes = &original.snapshot.as_ref().unwrap().sources;
    assert!(
        old_quotes
            .iter()
            .all(|quote| quote.last_success_at_unix == Some(TEST_NOW))
    );
    assert_eq!(
        old_quotes
            .iter()
            .map(|quote| quote.quote_kind)
            .collect::<Vec<_>>(),
        [
            QuoteKind::Aggregate,
            QuoteKind::Spot,
            QuoteKind::LastTrade,
            QuoteKind::Bid
        ]
    );
    app.upstreams
        .provider(UpstreamSource::CoinGecko)
        .set_response(FixtureResponse::json(json!({})));
    for step in 1..=2 {
        app.clock.advance(Duration::from_secs(10));
        app.presence(false).await;
        app.presence(true).await;
        let (_, data) = app.refresh_and_price().await;
        assert_eq!(data["refresh_succeeded"], true);
        let stored = app.state.rqlite.load_price_state().await.unwrap();
        let quotes = &stored.snapshot.as_ref().unwrap().sources;
        assert_eq!(quotes[0], old_quotes[0]);
        assert!(
            quotes[1..]
                .iter()
                .all(|quote| quote.last_success_at_unix == Some(TEST_NOW + step * 10))
        );
        assert!(
            matches!(stored.provider_health[0].last_attempt, LastAttempt::Failure { attempted_at_unix, .. } if attempted_at_unix == TEST_NOW + step * 10)
        );
        assert_eq!(
            serde_json::to_value(&stored.provider_health).unwrap(),
            data["provider_health"]
        );
    }
    let before_restart = app.state.rqlite.load_price_state().await.unwrap();
    app.restart().await;
    assert_eq!(
        app.state.rqlite.load_price_state().await.unwrap(),
        before_restart
    );
    let (_, dormant) = app.refresh_and_price().await;
    assert_eq!(
        dormant["provider_health"],
        serde_json::to_value(&before_restart.provider_health).unwrap()
    );
    // A later successful observation replaces only that provider's quote and clears its error.
    app.clock.advance(Duration::from_secs(10));
    app.presence(true).await;
    app.upstreams
        .provider(UpstreamSource::CoinGecko)
        .set_response(FixtureResponse::json(json!({"bitcoin": {"usd": 123456}})));
    app.refresh_and_price().await;
    let recovered = app.state.rqlite.load_price_state().await.unwrap();
    assert_eq!(
        recovered.snapshot.unwrap().sources[0].last_success_at_unix,
        Some(TEST_NOW + 30)
    );
    assert_eq!(
        recovered.provider_health[0].last_attempt,
        LastAttempt::Success {
            attempted_at_unix: TEST_NOW + 30
        }
    );
}

#[tokio::test]
async fn health_write_failure_rolls_back_quotes_and_all_health_updates() {
    for health_only in [false, true] {
        let app = TestApp::new().await;
        app.presence(true).await;
        app.refresh_and_price().await;
        app.rqlite.set_fail_health_source(Some((
            "Gemini",
            "private health error at /private/prices.db",
        )));
        if health_only {
            for source in UpstreamSource::ALL {
                app.upstreams
                    .provider(source)
                    .set_response(FixtureResponse::json(json!({})));
            }
        }
        let price_tables = |d: crate::test_support::MockRqliteData| {
            (d.snapshot_meta, d.source_quotes, d.provider_health)
        };
        let before = app.state.rqlite.load_price_state().await.unwrap();
        let snapshot_before = price_tables(app.rqlite.snapshot_data());
        app.clock.advance(Duration::from_secs(10));
        app.presence(false).await;
        app.presence(true).await;
        let (_, failed) = app.refresh_and_price().await;
        assert_eq!(failed["refresh_succeeded"], false);
        assert!(
            failed["warnings"]
                .to_string()
                .contains("Failed to store refreshed price data")
        );
        assert!(!failed.to_string().contains("private"));
        assert_eq!(app.state.rqlite.load_price_state().await.unwrap(), before);
        assert_eq!(price_tables(app.rqlite.snapshot_data()), snapshot_before);
        assert_eq!(app.upstreams.request_counts(), [2; 4]);
        app.refresh_and_price().await;
        assert_eq!(app.upstreams.request_counts(), [2; 4]);
        app.rqlite.set_fail_health_source(None);
        app.clock.advance(Duration::from_secs(10));
        app.presence(false).await;
        app.presence(true).await;
        let (_, retried) = app.refresh_and_price().await;
        assert!(!retried["warnings"].to_string().contains("Failed to store"));
        assert_ne!(
            app.state
                .rqlite
                .load_price_state()
                .await
                .unwrap()
                .provider_health,
            before.provider_health
        );
    }
}

#[tokio::test]
async fn total_provider_failure_preserves_quotes_and_persists_every_error() {
    for seeded in [false, true] {
        let mut app = TestApp::new().await;
        app.presence(true).await;
        if seeded {
            // Include a warning in the stored snapshot so preservation covers metadata too.
            app.upstreams
                .provider(UpstreamSource::CoinGecko)
                .set_response(FixtureResponse::json(json!({})));
            assert_eq!(app.refresh_and_price().await.0, StatusCode::OK);
            app.presence(false).await;
            app.clock.advance(Duration::from_secs(10));
            app.presence(true).await;
        }
        for source in UpstreamSource::ALL {
            app.upstreams
                .provider(source)
                .set_response(FixtureResponse::json(json!({})));
        }
        let before = app.state.rqlite.load_price_state().await.unwrap().snapshot;
        let (status, data) = app.refresh_and_price().await;
        assert_eq!(
            status,
            if seeded {
                StatusCode::OK
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            }
        );
        assert_eq!(data["refresh_succeeded"], false);
        assert_eq!(
            app.state.rqlite.load_price_state().await.unwrap().snapshot,
            before
        );
        let persisted = app.state.rqlite.load_price_state().await.unwrap();
        assert_eq!(
            serde_json::to_value(&persisted.provider_health).unwrap(),
            data["provider_health"]
        );
        assert_eq!(persisted.provider_health.len(), 4);
        assert!(persisted.provider_health.iter().all(|health| matches!(
            health.last_attempt,
            crate::models::LastAttempt::Failure { .. }
        )));
        for source in UpstreamSource::ALL {
            assert!(
                data["warnings"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|warning| warning.as_str().unwrap().contains(source.name()))
            );
        }
        assert_eq!(
            app.upstreams.request_counts(),
            [if seeded { 2 } else { 1 }; 4]
        );
        let counts = app.upstreams.request_counts();
        assert_eq!(app.refresh_and_price().await.1["refresh_succeeded"], false);
        assert_eq!(app.upstreams.request_counts(), counts);
        app.restart().await;
        let (_, after_restart) = app.refresh_and_price().await;
        assert_eq!(after_restart["provider_health"], data["provider_health"]);
        assert_eq!(app.upstreams.request_counts(), counts);
    }
}

#[tokio::test]
async fn partial_refresh_write_failure_preserves_quotes_and_both_error_types() {
    let app = TestApp::new().await;
    app.presence(true).await;
    let (_, original) = app.refresh_and_price().await;
    app.rqlite
        .set_fail_data_writes(Some("private error at /private/fixture.db"));
    app.upstreams
        .provider(UpstreamSource::CoinGecko)
        .set_response(FixtureResponse::json(json!({})));
    app.upstreams
        .provider(UpstreamSource::Coinbase)
        .set_response(FixtureResponse::json(
            json!({"data": {"base": "BTC", "currency": "USD", "amount": "120000"}}),
        ));
    app.presence(false).await;
    app.clock.advance(Duration::from_secs(10));
    app.presence(true).await;
    let price_tables = |d: crate::test_support::MockRqliteData| {
        (d.snapshot_meta, d.source_quotes, d.provider_health)
    };
    let before = price_tables(app.rqlite.snapshot_data());
    let (status, data) = app.refresh_and_price().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(data["refresh_succeeded"], false);
    assert_eq!(quote_values(&data), quote_values(&original));
    assert_eq!(data["fetched_at_unix"], TEST_NOW);
    assert_eq!(price_tables(app.rqlite.snapshot_data()), before);
    assert_eq!(data["warnings"].as_array().unwrap().len(), 2);
    assert!(
        data["warnings"]
            .to_string()
            .contains("CoinGecko response invalid")
    );
    assert!(
        data["warnings"]
            .to_string()
            .contains("Failed to store refreshed price data")
    );
    assert!(!data.to_string().contains("private error"));
    assert!(!data.to_string().contains("/private/fixture.db"));
    assert_eq!(app.upstreams.request_counts(), [2; 4]);
    let (_, cached) = app.refresh_and_price().await;
    assert!(
        cached["refresh_skipped_reason"]
            .as_str()
            .unwrap()
            .contains("last attempt")
    );
    assert_eq!(app.upstreams.request_counts(), [2; 4]);

    app.rqlite.set_fail_data_writes(None);
    app.upstreams
        .provider(UpstreamSource::CoinGecko)
        .set_response(FixtureResponse::json(json!({"bitcoin": {"usd": 120000}})));
    app.clock.advance(Duration::from_secs(10));
    let (_, recovered) = app.refresh_and_price().await;
    assert_eq!(recovered["refresh_succeeded"], true);
    assert_eq!(recovered["sources"][0]["price_usd"], 120_000.0);
    assert_eq!(recovered["sources"][1]["price_usd"], 100_100.0);
    assert_eq!(app.upstreams.request_counts(), [3, 2, 2, 2]);
}

#[tokio::test]
async fn full_refresh_timeout_keeps_three_successful_quotes() {
    let app = TestApp::new().await;
    let provider = app.upstreams.provider(UpstreamSource::CoinGecko);
    let release = provider.hold_responses();
    app.presence(true).await;
    // Exercise the real five-second deadline: the other local responses complete
    // while this provider remains held, without advancing their timers prematurely.
    let (status, data) = app.refresh_and_price().await;
    release.add_permits(1);
    assert_eq!(status, StatusCode::OK);
    assert_eq!(data["refresh_succeeded"], true);
    assert_eq!(
        quote_values(&data),
        json!([
            {"source": "Coinbase", "price_usd": 100_100.0},
            {"source": "Kraken", "price_usd": 100_200.0},
            {"source": "Gemini", "price_usd": 100_300.0},
        ])
    );
    assert_eq!(data["average_price"], 100_200.0);
    assert_eq!(data["warnings"], json!(["CoinGecko request timed out"]));
    assert_eq!(app.upstreams.request_counts(), [1; 4]);
}

#[tokio::test]
async fn partial_full_refresh_merges_successes_with_retained_quotes() {
    let app = TestApp::new().await;
    app.presence(true).await;
    assert_eq!(app.refresh_and_price().await.0, StatusCode::OK);
    app.upstreams
        .provider(UpstreamSource::CoinGecko)
        .set_response(FixtureResponse::json(
            json!({"bitcoin": {"usd": 110_000.0}}),
        ));
    app.upstreams
        .provider(UpstreamSource::Kraken)
        .set_response(FixtureResponse::json(
            json!({"error": [], "result": {"XXBTZUSD": {"c": ["110200"]}}}),
        ));
    for source in [UpstreamSource::Coinbase, UpstreamSource::Gemini] {
        app.upstreams
            .provider(source)
            .set_response(FixtureResponse::json(json!({})));
    }
    app.presence(false).await;
    app.clock.advance(Duration::from_secs(10));
    app.presence(true).await;
    let (status, data) = app.refresh_and_price().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(data["refresh_succeeded"], true);
    assert_eq!(
        quote_values(&data),
        json!([
            {"source": "CoinGecko", "price_usd": 110_000.0},
            {"source": "Coinbase", "price_usd": 100_100.0},
            {"source": "Kraken", "price_usd": 110_200.0},
            {"source": "Gemini", "price_usd": 100_300.0},
        ])
    );
    assert_eq!(data["average_price"], 105_150.0);
    assert_eq!(data["spread"], 10_100.0);
    let refreshed_source = app
        .rqlite
        .snapshot_data()
        .snapshot_meta
        .unwrap()
        .refreshed_source
        .unwrap();
    assert_eq!(refreshed_source, "partial");
    assert_eq!(data["fetched_at_unix"], TEST_NOW + 10);
    assert_eq!(data["warnings"].as_array().unwrap().len(), 2);
    assert_eq!(app.upstreams.request_counts(), [2; 4]);
}

#[tokio::test]
async fn first_and_concurrent_cached_callers_finish_while_one_refresh_is_stalled() {
    let app = TestApp::new().await;
    app.presence(true).await;
    assert_eq!(app.refresh_and_price().await.0, StatusCode::OK);
    let provider = app.upstreams.provider(UpstreamSource::CoinGecko);
    provider.wait_for_request().await;
    let release = provider.hold_responses();
    app.clock.advance(Duration::from_secs(10));

    let (status, initial) = tokio::time::timeout(Duration::from_secs(1), app.price())
        .await
        .expect("the first reader must not wait for providers");
    assert_eq!(status, StatusCode::OK);
    assert_eq!(initial["average_price"], 100_150.0);
    assert_eq!(initial["refreshing"], true);
    provider.wait_for_request().await;
    let readers = tokio::time::timeout(Duration::from_secs(1), async {
        tokio::join!(app.price(), app.price(), app.price())
    })
    .await
    .expect("cached readers did not wait for the provider");
    for (status, data) in [readers.0, readers.1, readers.2] {
        assert_eq!(status, StatusCode::OK);
        assert_eq!(data["average_price"], 100_150.0);
        assert_eq!(data["fetched_at_unix"], TEST_NOW);
        assert_eq!(data["sources"][0]["age_seconds"], 10);
        assert_eq!(data["refreshing"], true);
    }
    assert_eq!(app.upstreams.request_counts(), [2, 1, 1, 1]);
    app.presence(false).await;
    release.add_permits(1);
    app.wait_for_refresh().await;
    let (_, completed) = app.price().await;
    assert_eq!(completed["refresh_succeeded"], true);
    assert_eq!(completed["refreshing"], false);
    assert_eq!(completed["active_viewers"], 0);
}

#[tokio::test]
async fn first_and_concurrent_cold_start_returns_unavailable_without_waiting() {
    let app = TestApp::new().await;
    let provider = app.upstreams.provider(UpstreamSource::CoinGecko);
    let release = provider.hold_responses();
    app.presence(true).await;
    let (status, first) = tokio::time::timeout(Duration::from_secs(1), app.price())
        .await
        .expect("the first cold reader does not wait for a provider");
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(first["refreshing"], true);
    provider.wait_for_request().await;
    let (status, data) = tokio::time::timeout(Duration::from_secs(1), app.price())
        .await
        .expect("cold reader completed while refresh remained held");
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(quote_values(&data), json!([]));
    assert_eq!(data["status"], "UNAVAILABLE");
    assert_eq!(data["refreshing"], true);
    release.add_permits(1);
    app.wait_for_refresh().await;
    assert_eq!(app.price().await.0, StatusCode::OK);
    assert_eq!(app.upstreams.request_counts(), [1; 4]);
}

#[tokio::test]
async fn activation_during_batch_survives_completion_and_freshness_gate() {
    let app = TestApp::new().await;
    let provider = app.upstreams.provider(UpstreamSource::CoinGecko);
    let release = provider.hold_responses();
    app.presence(true).await;
    let owner = app.refresh_and_price();
    tokio::pin!(owner);
    tokio::select! {
        _ = provider.wait_for_request() => {}
        _ = &mut owner => panic!("refresh completed before release"),
    }
    app.presence(false).await;
    app.presence(true).await;
    release.add_permits(1);
    assert_eq!(owner.await.0, StatusCode::OK);
    assert_eq!(app.refresh_and_price().await.1["refresh_succeeded"], true);
    assert_eq!(app.upstreams.request_counts(), [1; 4]);
    app.clock.advance(Duration::from_secs(10));
    release.add_permits(1);
    assert_eq!(app.refresh_and_price().await.1["refresh_succeeded"], true);
    assert_eq!(app.upstreams.request_counts(), [2; 4]);
    app.presence(true).await;
    app.clock.advance(Duration::from_secs(10));
    release.add_permits(1);
    assert_eq!(app.refresh_and_price().await.1["refresh_succeeded"], true);
    assert_eq!(app.upstreams.request_counts(), [3, 2, 2, 2]);
}

#[tokio::test]
async fn failed_attempt_observes_cadence_and_advances_rotation() {
    let app = TestApp::new().await;
    app.presence(true).await;
    assert_eq!(app.refresh_and_price().await.0, StatusCode::OK);
    app.upstreams
        .provider(UpstreamSource::CoinGecko)
        .set_response(crate::test_support::FixtureResponse::json(json!({})));
    app.clock.advance(Duration::from_secs(10));
    app.presence(true).await;
    assert_eq!(app.refresh_and_price().await.1["refresh_succeeded"], false);
    assert_eq!(app.upstreams.request_counts(), [2, 1, 1, 1]);
    app.clock.advance(Duration::from_secs(9));
    let (_, cached) = app.refresh_and_price().await;
    assert!(
        cached["refresh_skipped_reason"]
            .as_str()
            .unwrap()
            .contains("last attempt")
    );
    assert_eq!(app.upstreams.request_counts(), [2, 1, 1, 1]);
    app.clock.advance(Duration::from_secs(1));
    assert_eq!(app.refresh_and_price().await.1["refresh_succeeded"], true);
    assert_eq!(app.upstreams.request_counts(), [2, 2, 1, 1]);
}

#[tokio::test]
async fn completed_client_request_does_not_cancel_background_work_or_its_attempt_gate() {
    let app = TestApp::new().await;
    let provider = app.upstreams.provider(UpstreamSource::CoinGecko);
    let release = provider.hold_responses();
    app.presence(true).await;
    let (status, data) = app.price().await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(data["refreshing"], true);
    for source in UpstreamSource::ALL {
        app.upstreams.provider(source).wait_for_request().await;
    }
    assert!(
        app.state
            .drain_until(tokio::time::Instant::now())
            .await
            .is_err()
    );
    let (_, cached) = app.price().await;
    assert_eq!(cached["refreshing"], true);
    assert_eq!(app.upstreams.request_counts(), [1; 4]);
    release.add_permits(1);
    app.wait_for_refresh().await;
    assert_eq!(app.price().await.0, StatusCode::OK);
    assert_eq!(app.upstreams.request_counts(), [1; 4]);
    app.clock.advance(Duration::from_secs(10));
    release.add_permits(1);
    assert_eq!(app.refresh_and_price().await.1["refresh_succeeded"], true);
    assert_eq!(app.upstreams.request_counts(), [2, 1, 1, 1]);
}

#[tokio::test]
async fn timed_out_refresh_serves_the_previous_snapshot_and_releases_the_lock() {
    let app = TestApp::new().await;
    app.presence(true).await;
    assert_eq!(app.refresh_and_price().await.0, StatusCode::OK);
    let provider = app.upstreams.provider(UpstreamSource::CoinGecko);
    provider.wait_for_request().await; // Consume the initial successful refresh's signal.
    let release = provider.hold_responses();
    app.clock.advance(Duration::from_secs(10));

    let response = app.refresh_and_price();
    tokio::pin!(response);
    tokio::select! {
        _ = provider.wait_for_request() => {}
        _ = &mut response => panic!("request finished before the held provider timed out"),
    }
    tokio::time::pause();
    tokio::time::advance(UPSTREAM_REQUEST_TIMEOUT).await;
    // Resume before SQLite's blocking work so automatic time advances cannot race the route deadline.
    tokio::time::resume();
    let (status, data) = response.await;
    release.add_permits(1);
    assert_eq!(status, StatusCode::OK);
    assert_eq!(data["fetched_at_unix"], TEST_NOW);
    assert_eq!(data["average_price"], 100_150.0);
    assert_eq!(data["refresh_succeeded"], false);
    assert!(
        data["warnings"]
            .to_string()
            .contains("CoinGecko request timed out")
    );
    assert!(
        app.state
            .drain_until(tokio::time::Instant::now())
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn storage_failure_warnings_hide_internal_details() {
    let app = TestApp::new().await;
    app.presence(true).await;
    assert_eq!(app.refresh_and_price().await.0, StatusCode::OK);
    app.rqlite
        .set_fail_data_writes(Some("private error at /private/fixture.db"));
    app.clock.advance(Duration::from_secs(10));
    let (status, data) = app.refresh_and_price().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(data["fetched_at_unix"], TEST_NOW);
    assert_eq!(data["average_price"], 100_150.0);
    assert_eq!(data["refresh_succeeded"], false);
    assert!(
        data["warnings"]
            .to_string()
            .contains("Failed to store refreshed price data")
    );
    assert!(!data.to_string().contains("/private/fixture.db"));
    assert!(!data.to_string().contains("private error"));
    let counts = app.upstreams.request_counts();
    let (_, cached) = app.refresh_and_price().await;
    assert!(
        cached["refresh_skipped_reason"]
            .as_str()
            .unwrap()
            .contains("last attempt")
    );
    assert_eq!(app.upstreams.request_counts(), counts);
}

#[tokio::test]
async fn no_viewers_never_request_upstreams() {
    let app = TestApp::new().await;
    let (status, data) = app.refresh_and_price().await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(quote_values(&data), json!([]));
    assert_eq!(data["active_viewers"], 0);
    assert_eq!(app.upstreams.request_counts(), [0; 4]);

    app.presence(true).await;
    assert_eq!(app.refresh_and_price().await.0, StatusCode::OK);
    app.presence(false).await;
    app.clock.advance(Duration::from_secs(60));

    let (status, data) = app.refresh_and_price().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(data["active_viewers"], 0);
    assert_eq!(data["stale"], false);
    assert_eq!(data["status"], "LIVE");
    assert_eq!(data["average_price"], 100_150.0);
    assert_eq!(app.upstreams.request_counts(), [1; 4]);
}

#[tokio::test]
async fn fresh_snapshot_after_restart_defers_pending_full_refresh_until_ten_seconds() {
    let mut app = TestApp::new().await;
    app.presence(true).await;
    let (_, original) = app.refresh_and_price().await;
    app.restart().await;
    let (_, dormant) = app.refresh_and_price().await;
    assert_eq!(dormant["active_viewers"], 0);
    assert_eq!(quote_values(&dormant), quote_values(&original));
    app.presence(true).await;
    for elapsed in [0, 9] {
        app.clock.advance(Duration::from_secs(elapsed));
        let (_, cached) = app.refresh_and_price().await;
        assert_eq!(cached["refresh_succeeded"], false);
        assert_eq!(cached["fetched_at_unix"], TEST_NOW);
        assert_eq!(quote_values(&cached), quote_values(&original));
        assert_eq!(app.upstreams.request_counts(), [1; 4]);
    }
    app.clock.advance(Duration::from_secs(1));
    let (_, refreshed) = app.refresh_and_price().await;
    assert_eq!(refreshed["refresh_succeeded"], true);
    assert_eq!(refreshed["fetched_at_unix"], TEST_NOW + 10);
    assert_eq!(app.upstreams.request_counts(), [2; 4]);
}

#[tokio::test]
async fn restart_resets_retry_state_but_preserves_partial_snapshot_success_gate() {
    use axum::http::{HeaderValue, header::RETRY_AFTER};

    let mut app = TestApp::new().await;
    let mut limited = FixtureResponse::json(json!({}));
    limited.status = StatusCode::TOO_MANY_REQUESTS;
    limited
        .headers
        .insert(RETRY_AFTER, HeaderValue::from_static("300"));
    app.upstreams
        .provider(UpstreamSource::CoinGecko)
        .set_response(limited);
    app.presence(true).await;
    let (_, partial) = app.refresh_and_price().await;
    assert_eq!(partial["sources"].as_array().unwrap().len(), 3);
    app.restart().await;
    app.presence(true).await;
    let (_, cached) = app.refresh_and_price().await;
    assert_eq!(quote_values(&cached), quote_values(&partial));
    assert_eq!(cached["warnings"], partial["warnings"]);
    assert_eq!(cached["refresh_succeeded"], false);
    assert_eq!(app.upstreams.request_counts(), [1; 4]);
    app.upstreams
        .provider(UpstreamSource::CoinGecko)
        .set_response(FixtureResponse::json(json!({"bitcoin": {"usd": 100000}})));
    app.clock.advance(Duration::from_secs(10));
    let (_, recovered) = app.refresh_and_price().await;
    assert_eq!(recovered["refresh_succeeded"], true);
    assert_eq!(recovered["sources"].as_array().unwrap().len(), 4);
    assert_eq!(recovered["warnings"], json!([]));
    assert_eq!(app.upstreams.request_counts(), [2; 4]);
}

#[tokio::test]
async fn failed_attempt_frequency_does_not_increase_with_viewer_count_or_request_bursts() {
    for viewer_count in [1, 16] {
        let app = TestApp::new().await;
        for source in UpstreamSource::ALL {
            app.upstreams
                .provider(source)
                .set_response(FixtureResponse::json(json!({})));
        }
        for tick in 0..=8 {
            if tick > 0 {
                app.clock.advance(Duration::from_secs(5));
            }
            for viewer in 0..viewer_count {
                app.presence_for(&format!("viewer-{viewer}"), true).await;
            }
            let (a, b, c, d) = tokio::join!(
                app.refresh_and_price(),
                app.refresh_and_price(),
                app.refresh_and_price(),
                app.refresh_and_price()
            );
            for (status, data) in [a, b, c, d] {
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
                assert_eq!(data["active_viewers"], viewer_count);
                assert_eq!(data["refresh_succeeded"], false);
            }
            let mut expected = [1; 4];
            // One full batch at t=0, then exactly one provider at t=10/20/30/40.
            for count in expected.iter_mut().take(tick / 2) {
                *count += 1;
            }
            assert_eq!(app.upstreams.request_counts(), expected);
        }
    }
}

#[tokio::test]
async fn local_providers_and_manual_time_drive_refresh_and_cache_age() {
    let app = TestApp::new().await;
    app.presence(true).await;

    let (status, data) = app.refresh_and_price().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(data["refresh_succeeded"], true);
    assert_eq!(data["fetched_at_unix"], TEST_NOW);
    assert_eq!(data["fetched_age_seconds"], 0);
    assert_eq!(data["average_price"], 100_150.0);
    assert_eq!(data["spread"], 300.0);
    assert_eq!(
        quote_values(&data),
        json!([
            {"source": "CoinGecko", "price_usd": 100_000.0},
            {"source": "Coinbase", "price_usd": 100_100.0},
            {"source": "Kraken", "price_usd": 100_200.0},
            {"source": "Gemini", "price_usd": 100_300.0},
        ])
    );
    assert_eq!(app.upstreams.request_counts(), [1; 4]);

    app.clock.advance(Duration::from_secs(9));
    let (status, cached) = app.refresh_and_price().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cached["refresh_succeeded"], true);
    assert_eq!(cached["fetched_at_unix"], TEST_NOW);
    assert_eq!(cached["fetched_age_seconds"], 9);
    assert_eq!(app.upstreams.request_counts(), [1; 4]);

    app.clock.advance(Duration::from_secs(1));
    let (status, refreshed) = app.refresh_and_price().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(refreshed["refresh_succeeded"], true);
    assert_eq!(refreshed["fetched_at_unix"], TEST_NOW + 10);
    assert_eq!(refreshed["fetched_age_seconds"], 0);
    assert_eq!(app.upstreams.request_counts(), [2, 1, 1, 1]);
}

#[tokio::test]
async fn manual_time_expires_presence_without_sleeping() {
    let app = TestApp::new().await;
    app.presence(true).await;
    assert_eq!(app.refresh_and_price().await.0, StatusCode::OK);

    app.clock.advance(Duration::from_secs(15));
    assert_eq!(active_viewer_count(&app.state), 1);
    app.clock.advance(Duration::from_secs(1));
    let (status, data) = app.refresh_and_price().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(data["active_viewers"], 0);
    assert_eq!(data["fetched_age_seconds"], 16);
    assert_eq!(data["refresh_succeeded"], true);
    assert_eq!(app.upstreams.request_counts(), [1; 4]);
}

#[tokio::test]
async fn presence_ignores_wall_clock_jumps_and_expires_just_after_ttl() {
    let app = TestApp::new().await;
    app.presence(true).await;
    app.refresh_and_price().await;
    app.clock.set_unix(TEST_NOW + 86_400);
    assert_eq!(active_viewer_count(&app.state), 1);
    app.clock.set_unix(TEST_NOW - 86_400);
    assert_eq!(active_viewer_count(&app.state), 1);
    app.clock.advance_monotonic(Duration::from_secs(15));
    assert_eq!(active_viewer_count(&app.state), 1);
    app.clock.advance_monotonic(Duration::from_nanos(1));
    let (_, expired) = app.refresh_and_price().await;
    assert_eq!(expired["active_viewers"], 0);
    assert_eq!(expired["refresh_succeeded"], true);
    assert_eq!(app.upstreams.request_counts(), [1; 4]);

    app.presence(true).await;
    assert_eq!(app.state.presence.generation(), 2);
    assert_eq!(app.refresh_and_price().await.1["refresh_succeeded"], true);
    assert_eq!(app.upstreams.request_counts(), [2; 4]);
    app.presence(false).await;
    assert_eq!(active_viewer_count(&app.state), 0);
    app.presence(true).await;
    app.presence(true).await;
    assert_eq!(app.state.presence.generation(), 3);
    // Hide/show requests a batch but still respects both cadence gates.
    assert_eq!(app.refresh_and_price().await.1["refresh_succeeded"], true);
    app.clock.advance(Duration::from_secs(10));
    assert_eq!(app.refresh_and_price().await.1["refresh_succeeded"], true);
    assert_eq!(app.upstreams.request_counts(), [3; 4]);
}

#[tokio::test]
async fn presence_expiring_during_database_inspection_prevents_dispatch() {
    let app = TestApp::new().await;
    app.presence(true).await;
    app.refresh_and_price().await;
    app.clock.advance(Duration::from_secs(10));
    // Block cold snapshot inspection after the initial viewer check, before dispatch.
    app.state.clear_price_cache().await;
    let read_gate = app.rqlite.hold_reads();
    let mut state_rx = app.state.subscribe_state();
    let request = app.refresh_and_price();
    tokio::pin!(request);
    tokio::select! {
        res = state_rx.wait_for(|s| s.price_refreshing) => {
            res.unwrap();
        }
        _ = &mut request => panic!("cold inspection finished while rqlite reads were held"),
    }
    assert!(
        app.state
            .drain_until(tokio::time::Instant::now())
            .await
            .is_err()
    );
    app.clock.advance_monotonic(Duration::from_secs(6));
    app.rqlite.clear_read_hold();
    read_gate.add_permits(2);
    let (_, data) = request.await;
    assert_eq!(data["active_viewers"], 0);
    assert!(
        data["refresh_skipped_reason"]
            .as_str()
            .unwrap()
            .contains("no active viewers")
    );
    assert_eq!(app.upstreams.request_counts(), [1; 4]);
}

#[tokio::test]
async fn dispatched_batch_can_finish_after_viewers_expire() {
    let app = TestApp::new().await;
    let provider = app.upstreams.provider(UpstreamSource::CoinGecko);
    let release = provider.hold_responses();
    app.presence(true).await;
    let request = app.refresh_and_price();
    tokio::pin!(request);
    tokio::select! {
        _ = provider.wait_for_request() => {}
        _ = &mut request => panic!("batch completed before provider release"),
    }
    app.clock.advance_monotonic(Duration::from_secs(16));
    assert_eq!(active_viewer_count(&app.state), 0);
    release.add_permits(1);
    let (_, completed) = request.await;
    assert_eq!(completed["active_viewers"], 0);
    assert_eq!(completed["refresh_succeeded"], true);
    assert_eq!(app.refresh_and_price().await.1["refresh_succeeded"], true);
    assert_eq!(app.upstreams.request_counts(), [1; 4]);
}

#[tokio::test]
async fn future_snapshot_has_unknown_age_and_does_not_bypass_attempt_gate() {
    let app = TestApp::new().await;
    app.presence(true).await;
    app.refresh_and_price().await;
    app.clock.set_unix(TEST_NOW - 3600);
    let (_, cached) = app.refresh_and_price().await;
    assert_eq!(cached["fetched_age_seconds"], serde_json::Value::Null);
    assert_eq!(cached["stale"], true);
    assert_eq!(cached["refresh_succeeded"], true);
    assert!(
        cached["refresh_skipped_reason"]
            .as_str()
            .unwrap()
            .contains("last attempt")
    );
    app.clock.advance_monotonic(Duration::from_secs(10));
    let (_, recovered) = app.refresh_and_price().await;
    assert_eq!(recovered["refresh_succeeded"], true);
    assert_eq!(recovered["fetched_at_unix"], TEST_NOW - 3600);
    assert_eq!(app.upstreams.request_counts(), [2, 1, 1, 1]);
}

#[tokio::test]
async fn held_provider_response_uses_time_at_completion() {
    let app = TestApp::new().await;
    let provider = app.upstreams.provider(UpstreamSource::CoinGecko);
    let release = provider.hold_responses();
    app.presence(true).await;

    let response = app.refresh_and_price();
    tokio::pin!(response);
    tokio::select! {
        _ = provider.wait_for_request() => {}
        _ = &mut response => panic!("price request finished before releasing the provider"),
    }
    assert_eq!(provider.request_count(), 1);
    app.clock.advance(Duration::from_secs(7));
    release.add_permits(1);

    let (status, data) = response.await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(data["fetched_at_unix"], TEST_NOW + 7);
    assert_eq!(data["fetched_age_seconds"], 0);
    assert_eq!(data["refresh_succeeded"], true);
    assert_eq!(app.upstreams.request_counts(), [1; 4]);
    let snapshot = app
        .state
        .rqlite
        .load_price_state()
        .await
        .unwrap()
        .snapshot
        .unwrap();
    assert_eq!(snapshot.fetched_at_unix, TEST_NOW + 7);
}

#[tokio::test]
async fn refresh_merges_the_latest_stored_observations_at_commit_time() {
    let app = TestApp::new().await;
    app.presence(true).await;
    app.refresh_and_price().await;
    let provider = app.upstreams.provider(UpstreamSource::CoinGecko);
    provider.wait_for_request().await;
    let release = provider.hold_responses();
    app.clock.advance(Duration::from_secs(10));
    let (_, cached) = app.price().await;
    assert_eq!(cached["refreshing"], true);
    provider.wait_for_request().await;

    // A snapshot read before provider I/O is no longer the merge input. Simulate
    // a newer retained observation while the dispatched provider is held.
    app.rqlite.mutate_data(|db| {
        let quote = db.source_quotes.get_mut("Coinbase").unwrap();
        quote.price_usd = 150000.0;
        quote.last_success_at_unix = Some(TEST_NOW + 8);
    });
    release.add_permits(1);
    app.wait_for_refresh().await;

    let stored = app
        .state
        .rqlite
        .load_price_state()
        .await
        .unwrap()
        .snapshot
        .unwrap();
    assert_eq!(stored.fetched_at_unix, TEST_NOW + 10);
    let coingecko = &stored.sources[0];
    assert_eq!(coingecko.source, "CoinGecko");
    assert_eq!(coingecko.last_success_at_unix, Some(TEST_NOW + 10));
    let coinbase = &stored.sources[1];
    assert_eq!(coinbase.source, "Coinbase");
    assert_eq!(coinbase.price_usd, 150000.0);
    assert_eq!(coinbase.last_success_at_unix, Some(TEST_NOW + 8));
    assert_eq!(app.upstreams.request_counts(), [2, 1, 1, 1]);
}

#[tokio::test]
async fn cached_price_reads_serve_from_memory_without_touching_sqlite() {
    let app = TestApp::new().await;
    app.presence(true).await;
    let (status, seeded) = app.refresh_and_price().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(seeded["status"], "LIVE");

    let read_gate = app.rqlite.hold_reads();
    let (read_status, cached) = tokio::time::timeout(Duration::from_millis(250), app.price())
        .await
        .expect("cached /api/price read blocked on rqlite");
    assert_eq!(read_status, StatusCode::OK);
    assert_eq!(quote_values(&cached), quote_values(&seeded));
    app.rqlite.clear_read_hold();
    read_gate.add_permits(1);

    // GET /health stays live (200) while GET /ready probes rqlite directly (503).
    app.rqlite.set_available(false);
    let (health_status, _) = app.request(axum::http::Method::GET, "/health", None).await;
    assert_eq!(health_status, StatusCode::OK);
    let (ready_status, _) = app.request(axum::http::Method::GET, "/ready", None).await;
    assert_eq!(ready_status, StatusCode::SERVICE_UNAVAILABLE);
    let (still_cached_status, _) = app.price().await;
    assert_eq!(still_cached_status, StatusCode::OK);
    app.rqlite.set_available(true);
}

#[tokio::test]
async fn cold_start_incremental_commit_publishes_first_quote_while_slow_provider_stalls() {
    let app = TestApp::new().await;
    let slow = app.upstreams.provider(UpstreamSource::CoinGecko);
    let release = slow.hold_responses();
    app.presence(true).await;

    // Trigger cold-start refresh; CoinGecko is held while Coinbase/Kraken/Gemini respond immediately.
    let (initial_status, initial) = app.price().await;
    assert_eq!(initial_status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(initial["refreshing"], true);

    // Wait briefly for the incremental cold-start commit while CoinGecko is still held.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let (status, body) = app.price().await;
        if status == StatusCode::OK {
            assert_eq!(body["refreshing"], true);
            assert!(body["average_price"].is_f64());
            assert!(!body["sources"].as_array().unwrap().is_empty());
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "cold-start incremental commit did not publish first quote while slow provider stalled"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    // Release slow provider and verify all 4 quotes converge cleanly in one single batch.
    release.add_permits(1);
    app.wait_for_refresh().await;
    let (final_status, final_body) = app.price().await;
    assert_eq!(final_status, StatusCode::OK);
    assert_eq!(final_body["status"], "LIVE");
    assert_eq!(final_body["sources"].as_array().unwrap().len(), 4);
    assert_eq!(app.upstreams.request_counts(), [1; 4]);
}

#[tokio::test]
async fn quorum_loss_falls_back_to_stale_local_rqlite_reads_and_blocks_ready() {
    let app = TestApp::new().await;
    app.presence(true).await;
    let (status, seeded) = app.refresh_and_price().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(seeded["status"], "LIVE");

    // Simulate Raft quorum loss: weak reads and writes fail with 503, but level=none local reads succeed.
    app.rqlite.set_quorum_lost(true);
    let (health_status, _) = app.request(axum::http::Method::GET, "/health", None).await;
    assert_eq!(health_status, StatusCode::OK);
    let (ready_status, _) = app.request(axum::http::Method::GET, "/ready", None).await;
    assert_eq!(ready_status, StatusCode::SERVICE_UNAVAILABLE);

    // Clear the local in-memory cache so StateActor must perform a cold read against rqlite.
    app.state.clear_price_cache().await;
    let (fallback_status, fallback_body) = app.price().await;
    assert_eq!(fallback_status, StatusCode::OK);
    assert_eq!(quote_values(&fallback_body), quote_values(&seeded));
    app.rqlite.set_quorum_lost(false);
}

#[tokio::test]
async fn refresh_lease_and_pod_presence_coordinate_across_two_tracker_instances() {
    let app = TestApp::new().await;
    let pod_b_config = crate::config::RuntimeConfig {
        rqlite_url: app.rqlite.url(),
        instance_id: "test-pod-b".to_string(),
        ..Default::default()
    };
    let pod_b = crate::state::AppState::with_dependencies(
        app.state.client.clone(),
        app.state.rqlite.clone(),
        app.upstreams.endpoints(),
        app.clock.clone(),
    )
    .with_config(pod_b_config);

    // Viewer connects to pod-a and seeds initial prices; after cluster sync, pod-b observes 1 cluster viewer and the snapshot.
    app.presence(true).await;
    assert_eq!(app.refresh_and_price().await.0, StatusCode::OK);
    let rx_b = pod_b.subscribe_state();
    app.state.trigger_cluster_sync();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        pod_b.trigger_cluster_sync();
        if active_viewer_count(&pod_b) == 1
            && rx_b
                .borrow()
                .price_state
                .as_ref()
                .is_some_and(|s| s.snapshot.is_some())
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "pod-b did not observe pod-a viewer presence and price snapshot via rqlite"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(active_viewer_count(&pod_b), 1);

    // Advance 10s and acquire the prices lease on pod-b first; pod-a must respect the lease and not double-poll upstreams.
    app.clock.advance(Duration::from_secs(10));
    let acquired = pod_b
        .rqlite
        .try_acquire_lease("prices", "test-pod-b", TEST_NOW + 10, 15)
        .await
        .unwrap();
    assert_eq!(acquired, crate::rqlite::LeaseAttempt::Acquired);
    let counts_before = app.upstreams.request_counts();
    let (status, _) = app.refresh_and_price().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(app.upstreams.request_counts(), counts_before);
}

#[tokio::test]
async fn two_replicas_alternating_refreshes_cover_all_providers_without_duplicates_or_staleness() {
    let app = TestApp::new().await;
    let pod_b = crate::state::AppState::with_dependencies(
        app.state.client.clone(),
        app.state.rqlite.clone(),
        app.upstreams.endpoints(),
        app.clock.clone(),
    )
    .with_config(crate::config::RuntimeConfig {
        rqlite_url: app.rqlite.url(),
        instance_id: "test-pod-b".to_string(),
        ..Default::default()
    });

    // Helper to wait for a pod's state actor to finish any background refresh and sync from rqlite.
    async fn sync_pod(pod: &crate::state::AppState, expected_fetched_at: i64) {
        let rx = pod.subscribe_state();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            pod.trigger_cluster_sync();
            let current = rx.borrow().clone();
            if !current.price_refreshing
                && current
                    .price_state
                    .as_ref()
                    .and_then(|s| s.snapshot.as_ref())
                    .is_some_and(|snap| snap.fetched_at_unix >= expected_fetched_at)
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "pod did not sync snapshot fetched_at_unix >= {expected_fetched_at}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn run_bg_refresh(pod: &crate::state::AppState) {
        crate::refresh::trigger_background_refresh(pod).await;
        pod.drain_until(tokio::time::Instant::now() + Duration::from_secs(2))
            .await
            .unwrap();
    }

    // Initial full warm-up on pod-a, then sync pod-b and finish pod-b's one-time startup generation.
    run_bg_refresh(&app.state).await;
    assert_eq!(app.upstreams.request_counts(), [1; 4]);
    sync_pod(&pod_b, TEST_NOW).await;
    app.clock.advance(Duration::from_secs(10));
    run_bg_refresh(&pod_b).await;
    assert_eq!(app.upstreams.request_counts(), [2; 4]);
    sync_pod(&app.state, TEST_NOW + 10).await;

    // Now alternate 8 single-source background refreshes across pod-a and pod-b every 10s.
    // Every 4 steps must visit each provider exactly once (no duplicate round-robin), keeping
    // status LIVE and max quote age <= 40s throughout.
    let mut elapsed = 10_i64;
    for step in 0..8 {
        elapsed += 10;
        app.clock.advance(Duration::from_secs(10));
        let (active, peer) = if step % 2 == 0 {
            (&app.state, &pod_b)
        } else {
            (&pod_b, &app.state)
        };
        run_bg_refresh(active).await;
        sync_pod(peer, TEST_NOW + elapsed).await;

        let (status, body) = app.price().await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "LIVE", "degraded at step {step}: {body}");
        assert_eq!(body["coverage"]["fresh_source_count"], 4);
        for source in body["sources"].as_array().unwrap() {
            let age = source["age_seconds"].as_i64().unwrap();
            assert!(
                age <= 40,
                "provider {} aged to {age}s at step {step}",
                source["source"]
            );
        }
        if step == 3 {
            assert_eq!(app.upstreams.request_counts(), [3, 3, 3, 3]);
        }
    }
    assert_eq!(app.upstreams.request_counts(), [4, 4, 4, 4]);
}

#[tokio::test]
async fn leased_out_replica_recovers_promptly_at_lease_expiry_without_skipping_source() {
    let app = TestApp::new().await;
    app.presence(true).await;
    assert_eq!(app.refresh_and_price().await.0, StatusCode::OK);
    assert_eq!(app.upstreams.request_counts(), [1; 4]);

    // Peer holds a 3-second lease starting at +10s (expires at +13s).
    app.clock.advance(Duration::from_secs(10));
    let acquired = app
        .state
        .rqlite
        .try_acquire_lease("prices", "peer-pod", TEST_NOW + 10, 3)
        .await
        .unwrap();
    assert_eq!(acquired, crate::rqlite::LeaseAttempt::Acquired);

    // pod-a attempts a refresh at +10s, sees the peer lease, and does not call upstreams.
    let (_, during_lease) = app.refresh_and_price().await;
    assert_eq!(during_lease["status"], "LIVE");
    assert_eq!(app.upstreams.request_counts(), [1; 4]);

    // At +12s (still before lease expiry), pod-a respects remote_lease_until without hammering rqlite.
    app.clock.advance(Duration::from_secs(2));
    let (_, still_leased) = app.refresh_and_price().await;
    assert!(
        still_leased["refresh_skipped_reason"]
            .as_str()
            .unwrap()
            .contains("lease")
    );
    assert_eq!(app.upstreams.request_counts(), [1; 4]);

    // At +13s (lease expired), pod-a immediately refreshes CoinGecko without waiting until +20s.
    app.clock.advance(Duration::from_secs(1));
    let (_, after_lease) = app.refresh_and_price().await;
    assert_eq!(after_lease["refresh_succeeded"], true);
    assert_eq!(app.upstreams.request_counts(), [2, 1, 1, 1]);
}

#[tokio::test]
async fn quorum_loss_skips_upstream_work_and_recovers_once_across_replicas() {
    use crate::refresh::trigger_background_refresh;
    let app = TestApp::new().await;
    let peer = crate::state::AppState::with_dependencies(
        app.state.client.clone(),
        app.state.rqlite.clone(),
        app.upstreams.endpoints(),
        app.clock.clone(),
    )
    .with_config(crate::config::RuntimeConfig {
        instance_id: "test-pod-b".into(),
        ..Default::default()
    });
    trigger_background_refresh(&app.state).await;
    app.wait_for_refresh().await;
    peer.warm_price_cache().await.unwrap();
    let before = app.upstreams.request_counts();
    app.clock.advance(Duration::from_secs(10));
    app.rqlite.set_quorum_lost(true);
    for pod in [&app.state, &peer] {
        trigger_background_refresh(pod).await;
        pod.drain_until(tokio::time::Instant::now() + Duration::from_secs(2))
            .await
            .unwrap();
        let (_, price) = crate::refresh::cached_prices(pod).await;
        assert!(!price.refresh_succeeded);
        assert_eq!(price.average_price, Some(100150.0));
        assert!(
            price
                .warnings
                .iter()
                .any(|s| s.contains("coordination unavailable"))
        );
    }
    assert_eq!(app.upstreams.request_counts(), before);
    app.rqlite.set_quorum_lost(false);
    trigger_background_refresh(&app.state).await;
    app.wait_for_refresh().await;
    assert_eq!(app.upstreams.request_counts(), before);
    app.clock.advance(Duration::from_secs(10));
    for pod in [&app.state, &peer] {
        trigger_background_refresh(pod).await;
        pod.drain_until(tokio::time::Instant::now() + Duration::from_secs(2))
            .await
            .unwrap();
    }
    assert_eq!(app.upstreams.request_counts(), [2, 1, 1, 1]);
}

#[tokio::test]
async fn viewer_churn_is_coalesced_until_the_next_cluster_tick() {
    let app = TestApp::new().await;
    let mut guards = Vec::new();
    for _ in 0..250 {
        guards.push(crate::presence::admit_stream(&app.state).unwrap());
    }
    guards.truncate(125);
    app.presence(true).await;
    assert_eq!(app.rqlite.snapshot_data().presence_upserts, 0);
    for (expected_writes, count) in [(1, 126), (2, 1)] {
        app.clock.advance(Duration::from_secs(2));
        app.state.trigger_cluster_sync();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let stored = app.rqlite.snapshot_data();
                if stored.presence_upserts >= expected_writes {
                    assert_eq!(stored.presence_upserts, expected_writes);
                    assert_eq!(stored.pod_presence["test-pod-a"].0, count);
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        // Let async snapshot reads complete before the next simulated tick.
        tokio::time::timeout(Duration::from_secs(2), async {
            while app.state.published_state().price_state.is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        guards.clear();
    }
}

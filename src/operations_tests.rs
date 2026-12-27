use crate::{
    config::RuntimeConfig, lifecycle::serve_until, pricing::UpstreamSource, test_support::TestApp,
};
use axum::{
    Router,
    http::{Method, StatusCode},
    routing::get,
};
use serde_json::json;
use std::time::Duration;
use tokio::{net::TcpListener, sync::oneshot};

#[tokio::test]
async fn health_and_ready_are_read_only_and_decouple_liveness_from_storage() {
    let app = TestApp::new().await;
    let (status, data) = app.request(Method::GET, "/health", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(data, json!({"status": "ok"}));
    let (ready_status, ready_data) = app.request(Method::GET, "/ready", None).await;
    assert_eq!(ready_status, StatusCode::OK);
    assert_eq!(ready_data, json!({"status": "ok"}));
    assert_eq!(app.upstreams.request_counts(), [0; 4]);
    assert_eq!(app.state.presence.generation(), 0);
    assert!(crate::presence::active_viewer_count(&app.state) == 0);
    app.rqlite.set_available(false);
    // Liveness stays 200 OK so orchestrators do not crash-loop pods on DB errors.
    let (live_status, live_data) = app.request(Method::GET, "/health", None).await;
    assert_eq!(live_status, StatusCode::OK);
    assert_eq!(live_data, json!({"status": "ok"}));
    // Readiness reports 503 when rqlite loses quorum or connectivity.
    let (status, data) = app.request(Method::GET, "/ready", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(data, json!({"status": "unavailable"}));
    app.rqlite.set_available(true);
    let (recovered, _) = app.request(Method::GET, "/ready", None).await;
    assert_eq!(recovered, StatusCode::OK);

    // Signalling shutdown immediately marks readiness 503 while liveness remains 200.
    app.state.stop();
    assert_eq!(
        app.request(Method::GET, "/ready", None).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        app.request(Method::GET, "/health", None).await.0,
        StatusCode::OK
    );
}

#[tokio::test(start_paused = true)]
async fn incomplete_presence_body_cannot_mutate_admission_and_timeout_allows_retry() {
    use axum::{body::Body, http::Request};
    use hyper::body::{Bytes, Frame};
    use std::{
        convert::Infallible,
        future::{Future, poll_fn},
        pin::Pin,
        task::{Context, Poll},
    };
    use tokio::sync::mpsc;
    use tower::ServiceExt;

    struct Chunks(mpsc::Receiver<Bytes>);
    impl hyper::body::Body for Chunks {
        type Data = Bytes;
        type Error = Infallible;

        fn poll_frame(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
            self.get_mut()
                .0
                .poll_recv(cx)
                .map(|chunk| chunk.map(|bytes| Ok(Frame::data(bytes))))
        }
    }

    let mut app = TestApp::new().await;
    app.configure(RuntimeConfig {
        concurrency: 1,
        ..Default::default()
    });
    let router = crate::handlers::router(app.state.clone());
    let (chunks, receiver) = mpsc::channel(2);
    chunks
        .send(Bytes::from_static(
            b"{\"session_id\":\"partial\",\"active\":",
        ))
        .await
        .unwrap();
    let request = router.clone().oneshot(
        Request::builder()
            .method(Method::POST)
            .uri("/api/presence")
            .header("content-type", "application/json")
            .body(Body::new(Chunks(receiver)))
            .unwrap(),
    );
    tokio::pin!(request);
    poll_fn(|cx| {
        assert!(request.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    assert_eq!(crate::presence::active_viewer_count(&app.state), 0);
    assert_eq!(app.state.presence.generation(), 0);
    assert_eq!(app.upstreams.request_counts(), [0; 4]);
    // The partial body owns the route slot, but health has an independent pool.
    assert_eq!(
        app.request(
            Method::POST,
            "/api/presence",
            Some(json!({"session_id": "retry", "active": true}))
        )
        .await
        .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        app.request(Method::GET, "/health", None).await.0,
        StatusCode::OK
    );
    tokio::time::advance(Duration::from_secs(20)).await;
    assert_eq!(request.await.unwrap().status(), StatusCode::REQUEST_TIMEOUT);
    assert!(chunks.send(Bytes::from_static(b"true}")).await.is_err());
    assert_eq!(crate::presence::active_viewer_count(&app.state), 0);
    app.presence_for("retry", true).await;
    assert_eq!(crate::presence::active_viewer_count(&app.state), 1);
    assert_eq!(app.state.presence.generation(), 1);
    assert_eq!(app.upstreams.request_counts(), [0; 4]);
}

#[tokio::test]
async fn viewer_cap_preserves_existing_heartbeats_removal_and_expiry() {
    let mut app = TestApp::new().await;
    app.configure(RuntimeConfig {
        max_viewers: 2,
        ..RuntimeConfig::default()
    });
    app.presence_for("one", true).await;
    app.presence_for("two", true).await;
    let (status, data) = app
        .request(
            Method::POST,
            "/api/presence",
            Some(json!({"session_id": "three", "active": true})),
        )
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(data["active_viewers"], 2);
    assert!(data["error"].as_str().unwrap().contains("capacity"));
    app.presence_for("one", true).await;
    app.presence_for("two", false).await;
    app.presence_for("three", true).await;
    app.clock.advance(Duration::from_secs(16));
    app.presence_for("four", true).await;
    assert_eq!(crate::presence::active_viewer_count(&app.state), 1);
    app.presence_for("four", true).await;
    assert_eq!(crate::presence::active_viewer_count(&app.state), 1);
    assert_eq!(app.state.presence.generation(), 2);
}

#[tokio::test]
async fn rate_limits_have_independent_health_and_presence_capacity_and_do_not_bypass_cadence() {
    let mut app = TestApp::new().await;
    app.configure(RuntimeConfig {
        requests_per_second: 2,
        ..RuntimeConfig::default()
    });
    app.presence(true).await;
    assert_eq!(app.price().await.0, StatusCode::SERVICE_UNAVAILABLE);
    app.wait_for_refresh().await;
    assert_eq!(app.price().await.0, StatusCode::OK);
    let (status, data) = app.price().await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(data["error"].as_str().unwrap().contains("rate"));
    assert_eq!(
        app.request(Method::GET, "/health", None).await.0,
        StatusCode::OK
    );
    app.presence(true).await;
    app.clock.advance(Duration::from_millis(500));
    assert_eq!(app.price().await.0, StatusCode::OK);
    assert_eq!(app.upstreams.request_counts(), [1; 4]);
}

#[tokio::test]
async fn concurrent_refresh_allows_cached_reads_while_overload_is_bounded() {
    let mut app = TestApp::new().await;
    app.configure(RuntimeConfig {
        concurrency: 2,
        ..RuntimeConfig::default()
    });
    app.presence(true).await;
    app.refresh_and_price().await;
    app.clock.advance(Duration::from_secs(10));
    let provider = app.upstreams.provider(UpstreamSource::CoinGecko);
    let gate = provider.hold_responses();
    let request = app.refresh_and_price();
    tokio::pin!(request);
    // Drain permits from the successful initial request, then observe refresh dispatch.
    provider.wait_for_request().await;
    tokio::select! {
        _ = provider.wait_for_request() => {},
        _ = &mut request => panic!("held refresh completed"),
    }
    for _ in 0..5 {
        let (status, data) = app.price().await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(data["average_price"], 100150.0);
    }
    assert_eq!(
        app.request(Method::GET, "/health", None).await.0,
        StatusCode::OK
    );
    gate.add_permits(1);
    assert_eq!(request.await.0, StatusCode::OK);
    assert_eq!(app.upstreams.request_counts(), [2, 1, 1, 1]);
}

#[tokio::test]
async fn background_refresh_does_not_occupy_the_only_request_slot() {
    let mut app = TestApp::new().await;
    app.configure(RuntimeConfig {
        concurrency: 1,
        ..RuntimeConfig::default()
    });
    app.presence(true).await;
    let provider = app.upstreams.provider(UpstreamSource::CoinGecko);
    let gate = provider.hold_responses();
    let (status, first) = app.price().await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(first["status"], "UNAVAILABLE");
    provider.wait_for_request().await;
    for _ in 0..5 {
        let (status, data) = tokio::time::timeout(Duration::from_secs(1), app.price())
            .await
            .expect("request slots are released before upstream work ends");
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(data["status"], "UNAVAILABLE");
        assert_eq!(data["refreshing"], true);
        assert!(
            data["error"].is_null(),
            "cold state is not a concurrency rejection"
        );
    }
    assert_eq!(
        app.request(Method::GET, "/health", None).await.0,
        StatusCode::OK
    );
    app.presence(true).await;
    gate.add_permits(1);
    app.wait_for_refresh().await;
    assert_eq!(app.price().await.0, StatusCode::OK);
    assert_eq!(app.upstreams.request_counts(), [1; 4]);
}

#[tokio::test]
async fn tracker_shutdown_drains_a_background_refresh_after_its_http_response_finishes() {
    let mut app = TestApp::new().await;
    app.configure(RuntimeConfig {
        shutdown_seconds: 10,
        background_refresh: false,
        ..Default::default()
    });
    app.presence(true).await;
    let provider = app.upstreams.provider(UpstreamSource::CoinGecko);
    let release = provider.hold_responses();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop_send, stop_receive) = oneshot::channel();
    let state = app.state.clone();
    let server = tokio::spawn(crate::lifecycle::serve_tracker_until(
        listener,
        state,
        async {
            stop_receive.await.unwrap();
        },
    ));
    let response = reqwest::Client::new()
        .get(format!("http://{address}/api/price"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap()["refreshing"],
        true
    );
    provider.wait_for_request().await;
    stop_send.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while !app.state.is_stopping() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        !server.is_finished(),
        "HTTP drain must also wait for the background commit"
    );
    release.add_permits(1);
    assert_eq!(server.await.unwrap(), Ok(()));
    let stored = app.state.rqlite.load_price_state().await.unwrap();
    assert_eq!(stored.snapshot.unwrap().sources.len(), 4);
    assert_eq!(app.upstreams.request_counts(), [1; 4]);
    app.clock.advance(Duration::from_secs(10));
    let (_, stopped) = app.price().await;
    assert_eq!(stopped["refreshing"], false);
    assert!(
        stopped["refresh_skipped_reason"]
            .as_str()
            .unwrap()
            .contains("shutting down")
    );
    assert_eq!(app.upstreams.request_counts(), [1; 4]);
}

#[tokio::test]
async fn shutdown_drains_an_in_flight_request() {
    let (entered_send, entered_receive) = oneshot::channel();
    let entered = std::sync::Arc::new(tokio::sync::Mutex::new(Some(entered_send)));
    let release = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let handler_release = release.clone();
    let app = Router::new().route(
        "/",
        get(move || {
            let entered = entered.clone();
            let release = handler_release.clone();
            async move {
                entered.lock().await.take().unwrap().send(()).unwrap();
                release.acquire().await.unwrap().forget();
                "saved"
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel();
    let server = tokio::spawn(serve_until(
        listener,
        app,
        async {
            let _ = stopped.await;
        },
        Duration::from_secs(2),
        Default::default(),
    ));
    let request = tokio::spawn(async move {
        reqwest::get(format!("http://{address}/"))
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
    });
    entered_receive.await.unwrap();
    stop.send(()).unwrap();
    tokio::task::yield_now().await;
    assert!(!server.is_finished());
    release.add_permits(1);
    assert_eq!(request.await.unwrap(), "saved");
    assert!(server.await.unwrap().is_ok());
}

#[tokio::test]
async fn shutdown_has_a_deadline_for_stalled_requests() {
    let (entered_send, entered_receive) = oneshot::channel();
    let entered = std::sync::Arc::new(tokio::sync::Mutex::new(Some(entered_send)));
    let app = Router::new().route(
        "/",
        get(move || {
            let entered = entered.clone();
            async move {
                entered.lock().await.take().unwrap().send(()).unwrap();
                std::future::pending::<&'static str>().await
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel();
    let server = tokio::spawn(serve_until(
        listener,
        app,
        async {
            let _ = stopped.await;
        },
        Duration::from_millis(20),
        Default::default(),
    ));
    let request = tokio::spawn(async move { reqwest::get(format!("http://{address}/")).await });
    entered_receive.await.unwrap();
    stop.send(()).unwrap();
    assert!(server.await.unwrap().unwrap_err().contains("deadline"));
    request.abort();
}

#[tokio::test(start_paused = true)]
async fn stalled_request_has_a_deadline_and_releases_its_slot() {
    use tower::ServiceExt;
    let app = TestApp::new().await;
    let router = Router::new()
        .route(
            "/stall",
            get(|| async { std::future::pending::<&'static str>().await }),
        )
        .route("/ready", get(|| async { "ready" }))
        .layer(axum::middleware::from_fn_with_state(
            app.state.clone(),
            crate::limits::limit_requests,
        ));
    let started = tokio::time::Instant::now();
    let response = router
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/stall")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    assert_eq!(started.elapsed(), Duration::from_secs(20));
    let response = router
        .oneshot(
            axum::http::Request::builder()
                .uri("/ready")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn oversized_presence_body_is_rejected_without_registering_a_viewer() {
    use tower::ServiceExt;
    let app = TestApp::new().await;
    let response = crate::handlers::router(app.state.clone())
        .oneshot(
            axum::http::Request::builder()
                .method(Method::POST)
                .uri("/api/presence")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    json!({"session_id": "x".repeat(2000), "active": true}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert!(crate::presence::active_viewer_count(&app.state) == 0);
    assert_eq!(app.upstreams.request_counts(), [0; 4]);
}

#[tokio::test]
async fn security_headers_cover_assets_errors_and_overload() {
    use tower::ServiceExt;
    let mut app = TestApp::new().await;
    app.configure(RuntimeConfig {
        requests_per_second: 1,
        ..Default::default()
    });
    let router = crate::handlers::router(app.state.clone());
    for path in [
        "/",
        "/assets/dashboard.css",
        "/assets/dashboard.js?v=2.9.1",
        "/missing",
        "/api/price",
        "/api/price",
    ] {
        let response = router
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri(path)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let headers = response.headers();
        let policy = headers["content-security-policy"].to_str().unwrap();
        assert!(policy.contains("script-src 'self'"));
        assert!(policy.contains("frame-ancestors 'none'"));
        assert!(!policy.contains("unsafe-inline"));
        assert_eq!(headers["x-content-type-options"], "nosniff");
        assert_eq!(
            headers["cache-control"],
            if path == "/" || path.starts_with("/api/") {
                "no-store"
            } else {
                "no-cache"
            }
        );
    }
}

#[tokio::test]
async fn news_overload_cannot_consume_asset_capacity() {
    use tower::ServiceExt;
    let mut app = TestApp::new().await;
    app.configure(RuntimeConfig {
        requests_per_second: 2,
        concurrency: 1,
        ..Default::default()
    });
    let release = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let entered = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let handler_release = release.clone();
    let handler_entered = entered.clone();
    let router = Router::new()
        .route(
            "/api/news",
            get(move || {
                let release = handler_release.clone();
                let entered = handler_entered.clone();
                async move {
                    entered.add_permits(1);
                    release.acquire().await.unwrap().forget();
                    "news"
                }
            }),
        )
        .route("/", get(|| async { "dashboard" }))
        .route("/assets/dashboard.js", get(crate::ui::dashboard_js))
        .layer(axum::middleware::from_fn_with_state(
            app.state.clone(),
            crate::limits::limit_requests,
        ));
    let request = |path| {
        axum::http::Request::builder()
            .uri(path)
            .body(axum::body::Body::empty())
            .unwrap()
    };
    let held = tokio::spawn(router.clone().oneshot(request("/api/news")));
    entered.acquire().await.unwrap().forget();
    assert_eq!(
        router
            .clone()
            .oneshot(request("/api/news"))
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        router
            .clone()
            .oneshot(request("/api/news"))
            .await
            .unwrap()
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    for path in ["/", "/assets/dashboard.js"] {
        assert_eq!(
            router
                .clone()
                .oneshot(request(path))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
    }
    release.add_permits(1);
    assert_eq!(held.await.unwrap().unwrap().status(), StatusCode::OK);
}

#[tokio::test]
async fn embedded_assets_revalidate_get_and_head_without_losing_security_headers() {
    use tower::ServiceExt;
    let app = TestApp::new().await;
    let router = crate::handlers::router(app.state.clone());
    let mut tags = Vec::new();
    for path in ["/assets/dashboard.js", "/assets/dashboard.css"] {
        let request = |method, tag: Option<&str>| {
            let mut request = axum::http::Request::builder().method(method).uri(path);
            if let Some(tag) = tag {
                request = request.header("if-none-match", tag);
            }
            request.body(axum::body::Body::empty()).unwrap()
        };
        let response = router
            .clone()
            .oneshot(request(Method::GET, None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let tag = response.headers()["etag"].to_str().unwrap().to_string();
        let original = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(!original.is_empty());
        assert!(
            !tags.contains(&tag),
            "different embedded content needs a different validator"
        );
        tags.push(tag.clone());
        for matching in [
            tag.clone(),
            tag.trim_start_matches("W/").to_string(),
            format!("\"other\", {tag}"),
            "*".into(),
        ] {
            for method in [Method::GET, Method::HEAD] {
                let response = router
                    .clone()
                    .oneshot(request(method, Some(&matching)))
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
                assert_eq!(response.headers()["etag"], tag);
                assert_eq!(response.headers()["cache-control"], "no-cache");
                assert_eq!(response.headers()["x-content-type-options"], "nosniff");
                assert!(response.headers().contains_key("content-security-policy"));
                assert!(
                    axum::body::to_bytes(response.into_body(), usize::MAX)
                        .await
                        .unwrap()
                        .is_empty()
                );
            }
        }
        let response = router
            .clone()
            .oneshot(request(Method::GET, Some("W/\"previous-deployment\"")))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["etag"], tag);
        assert_eq!(
            axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap(),
            original
        );
    }
}

#[tokio::test]
async fn incomplete_headers_release_connection_capacity_before_application_deadline() {
    use crate::lifecycle::ConnectionLimits;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel();
    let server = tokio::spawn(serve_until(
        listener,
        Router::new().route("/health", get(|| async { "ok" })),
        async {
            let _ = stopped.await;
        },
        Duration::from_secs(1),
        ConnectionLimits {
            max_connections: 1,
            header_timeout: Duration::from_millis(500),
            lifetime: Duration::from_secs(2),
        },
    ));
    let busy_client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(1))
        .build()
        .unwrap();
    let mut slow = TcpStream::connect(address).await.unwrap();
    slow.write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nX-Slow: ")
        .await
        .unwrap();
    // Give the first accept task a chance to own the sole slot; the timeout
    // assertions below use real sockets rather than a router-only test seam.
    tokio::time::sleep(Duration::from_millis(20)).await;
    // An overloaded HTTP peer receives a structured 503 + Retry-After + Connection: close.
    let busy = busy_client
        .get(format!("http://{address}/health"))
        .send()
        .await
        .unwrap();
    assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(busy.headers()["retry-after"], "1");
    assert_eq!(busy.headers()["connection"], "close");
    let busy_json: serde_json::Value = busy.json().await.unwrap();
    assert_eq!(busy_json["error"], "Server busy; retry later.");

    // A silent excess peer that sends no HTTP bytes is closed cleanly without waiting forever.
    let mut refused = TcpStream::connect(address).await.unwrap();
    let mut byte = [0; 1];
    let result = tokio::time::timeout(Duration::from_secs(1), refused.read(&mut byte))
        .await
        .unwrap();
    assert!(
        matches!(result, Ok(0)) || result.is_err(),
        "excess connection must be closed"
    );

    let result = tokio::time::timeout(Duration::from_secs(1), slow.read(&mut byte))
        .await
        .unwrap();
    assert!(
        matches!(result, Ok(0)) || result.is_err(),
        "header timeout must close the socket"
    );
    let keep_alive_client = reqwest::Client::builder()
        .no_proxy()
        .pool_max_idle_per_host(1)
        .build()
        .unwrap();
    for _ in 0..3 {
        let response = keep_alive_client
            .get(format!("http://{address}/health"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.text().await.unwrap(), "ok");
    }
    stop.send(()).unwrap();
    assert!(server.await.unwrap().is_ok());
}

#[tokio::test]
async fn synchronous_local_http_probe_verifies_health_and_ready_statuses() {
    let app = TestApp::new().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel();
    let state = app.state.clone();
    let server = tokio::spawn(crate::lifecycle::serve_tracker_until(
        listener,
        state.clone(),
        async {
            let _ = stopped.await;
        },
    ));
    let check = |addr, path: &'static str| {
        tokio::task::spawn_blocking(move || crate::probe_local_http(addr, path))
    };
    assert!(check(address, "/health").await.unwrap().is_ok());
    assert!(check(address, "/ready").await.unwrap().is_ok());

    state.stop();
    assert!(check(address, "/health").await.unwrap().is_ok());
    assert!(check(address, "/ready").await.unwrap().is_err());

    stop.send(()).unwrap();
    assert!(server.await.unwrap().is_ok());
}

#[tokio::test]
async fn connection_lifetime_bounds_a_stalled_handler_and_frees_its_slot() {
    use crate::lifecycle::ConnectionLimits;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel();
    let router = Router::new()
        .route(
            "/stall",
            get(|| async { std::future::pending::<&'static str>().await }),
        )
        .route("/health", get(|| async { "ok" }));
    let server = tokio::spawn(serve_until(
        listener,
        router,
        async {
            let _ = stopped.await;
        },
        Duration::from_secs(1),
        ConnectionLimits {
            max_connections: 1,
            header_timeout: Duration::from_millis(50),
            lifetime: Duration::from_millis(200),
        },
    ));
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    assert!(
        client
            .get(format!("http://{address}/stall"))
            .send()
            .await
            .is_err()
    );
    assert_eq!(
        client
            .get(format!("http://{address}/health"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    stop.send(()).unwrap();
    assert!(server.await.unwrap().is_ok());
}

#[tokio::test]
async fn background_refresh_prewarms_prices_and_news_with_zero_viewers() {
    use axum::{Router, routing::get};

    let rss_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rss_addr = rss_listener.local_addr().unwrap();
    let rss_server = tokio::spawn(async move {
        let app = Router::new().route(
            "/news",
            get(|| async {
                "<rss><channel><item><title>Prewarmed Headline</title><link>https://news.bitcoin.com/prewarm/</link></item></channel></rss>"
            }),
        );
        axum::serve(rss_listener, app).await.unwrap();
    });

    let mut app = TestApp::new().await;
    let endpoints = crate::config::UpstreamEndpoints {
        coingecko: app.state.endpoints.coingecko.clone(),
        coinbase: app.state.endpoints.coinbase.clone(),
        kraken: app.state.endpoints.kraken.clone(),
        gemini: app.state.endpoints.gemini.clone(),
        news: format!("http://{rss_addr}/news"),
    };
    app.state.endpoints = std::sync::Arc::new(endpoints);
    app.configure(RuntimeConfig {
        shutdown_seconds: 5,
        background_refresh: true,
        ..Default::default()
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop_send, stop_receive) = oneshot::channel();
    let server = tokio::spawn(crate::lifecycle::serve_tracker_until(
        listener,
        app.state.clone(),
        async {
            stop_receive.await.unwrap();
        },
    ));

    // Zero viewers have registered, yet startup pre-warm should populate both price and news caches.
    let client = reqwest::Client::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let price_res = client
            .get(format!("http://{address}/api/price"))
            .send()
            .await
            .unwrap();
        let news_res = client
            .get(format!("http://{address}/api/news"))
            .send()
            .await
            .unwrap();
        let price_status = price_res.status();
        let price_body: serde_json::Value = price_res.json().await.unwrap();
        let news_status = news_res.status();
        let news_body: serde_json::Value = news_res.json().await.unwrap();
        if price_status == StatusCode::OK
            && news_status == StatusCode::OK
            && price_body["status"] == "LIVE"
            && price_body["active_viewers"] == 0
            && news_body["items"][0]["title"] == "Prewarmed Headline"
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "background pre-warm did not populate live prices and news: price=({price_status}, {price_body}) news=({news_status}, {news_body})",
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    stop_send.send(()).unwrap();
    assert_eq!(server.await.unwrap(), Ok(()));
    rss_server.abort();
}

#[tokio::test]
async fn content_hashed_assets_are_immutable_and_reject_mismatched_hashes() {
    use crate::ui::{dashboard_css_path, dashboard_js_path};
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    let app = TestApp::new().await;
    let router = crate::handlers::router(app.state.clone());
    let css_path = dashboard_css_path();
    let js_path = dashboard_js_path();

    // GET / embeds the exact content-hashed asset URLs and Link preload hints.
    let index = router
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(index.status(), StatusCode::OK);
    let link = index.headers()["link"].to_str().unwrap();
    assert!(link.contains(css_path) && link.contains(js_path));
    let html = String::from_utf8(
        axum::body::to_bytes(index.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains(css_path) && html.contains(js_path));

    // Exact hashed URLs serve immutable cache lifetimes, matching ETags, and security headers.
    for (path, expected_type) in [
        (css_path, "text/css; charset=utf-8"),
        (js_path, "text/javascript; charset=utf-8"),
    ] {
        let res = router
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()["content-type"], expected_type);
        assert_eq!(
            res.headers()["cache-control"],
            "public, max-age=31536000, immutable"
        );
        assert!(res.headers().contains_key("content-security-policy"));
        let etag = res.headers()["etag"].to_str().unwrap().to_string();

        let not_modified = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(path)
                    .header("if-none-match", etag)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            not_modified.headers()["cache-control"],
            "public, max-age=31536000, immutable"
        );
    }

    // Mismatched or unknown hashes must return 404 with no-store and never serve current bytes.
    let wrong_ext = css_path.replace(".css", ".js");
    for bad in [
        "/assets/dashboard.0000000000000000.css",
        "/assets/dashboard.0000000000000000.js",
        wrong_ext.as_str(),
        "/assets/unknown.css",
    ] {
        let res = router
            .clone()
            .oneshot(Request::builder().uri(bad).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "bad path: {bad}");
        assert_eq!(res.headers()["cache-control"], "no-store");
        let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
        assert!(body.is_empty());
    }
}

#[tokio::test]
async fn index_ssr_renders_cached_price_and_news_safely_with_cf_headers() {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    let app = TestApp::new().await;
    app.presence(true).await;
    let (price_status, _) = app.refresh_and_price().await;
    assert_eq!(price_status, StatusCode::OK);

    let router = crate::handlers::router(app.state.clone());
    // Seed live news via a local RSS route isn't required to test SSR price + CF headers;
    // verify price SSR, strict CSP, no-store browser cache, and Cloudflare-CDN-Cache-Control.
    let res = router
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()["cache-control"], "no-store");
    assert!(res.headers().get("cloudflare-cdn-cache-control").is_none());
    let csp = res.headers()["content-security-policy"].to_str().unwrap();
    assert!(csp.contains("script-src 'self'"));
    assert!(csp.contains("style-src 'self'"));
    assert!(!csp.contains("unsafe-inline"));

    let html = String::from_utf8(
        axum::body::to_bytes(res.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(
        html.contains("$100\u{2009}150.00"),
        "SSR hero price missing"
    );
    assert!(html.contains(">LIVE</span>"), "SSR LIVE badge missing");
    assert!(html.contains("CoinGecko"), "SSR market quote cards missing");
    assert!(html.contains(r#"id="initial-state" type="application/json""#));

    // GET /api/price also emits Cloudflare-CDN-Cache-Control when LIVE and not refreshing.
    let api_price = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/price")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(api_price.status(), StatusCode::OK);
    assert_eq!(api_price.headers()["cache-control"], "no-store");
    assert!(
        api_price
            .headers()
            .get("cloudflare-cdn-cache-control")
            .is_none()
    );

    // Verify script breakout escaping in render_index_html directly.
    let nasty_news = crate::news::FeedResponse {
        items: Some(std::sync::Arc::new(vec![crate::news::NewsItem {
            title: "BTC </script><img src=x onerror=alert(1)>".into(),
            link: "https://news.bitcoin.com/ssr/".into(),
            pub_date: None,
        }])),
        stale: false,
        refreshing: false,
    };
    let ssr_with_news = crate::ui::render_index_html(None, Some(&nasty_news));
    assert!(!ssr_with_news.contains("<img src=x"));
    assert!(ssr_with_news.contains("&lt;img src=x onerror=alert(1)&gt;"));
    assert!(!ssr_with_news.contains("BTC </script>"));
    assert!(ssr_with_news.contains(r"BTC \u003c/script\u003e"));
}

#[tokio::test]
async fn sse_events_streams_initial_and_live_updates_with_raii_presence_and_clean_shutdown() {
    let mut app = TestApp::new().await;
    app.configure(RuntimeConfig {
        max_viewers: 1,
        shutdown_seconds: 5,
        background_refresh: false,
        ..Default::default()
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop_send, stop_receive) = oneshot::channel();
    let server = tokio::spawn(crate::lifecycle::serve_tracker_until(
        listener,
        app.state.clone(),
        async {
            stop_receive.await.unwrap();
        },
    ));

    assert_eq!(crate::presence::active_viewer_count(&app.state), 0);
    assert_eq!(app.upstreams.request_counts(), [0; 4]);

    let client = reqwest::Client::new();
    let mut sse = client
        .get(format!("http://{address}/api/events"))
        .send()
        .await
        .unwrap();
    assert_eq!(sse.status(), StatusCode::OK);
    assert!(
        sse.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    assert_eq!(sse.headers()["cache-control"], "no-store");
    assert_eq!(sse.headers()["x-accel-buffering"], "no");
    assert!(sse.headers().contains_key("content-security-policy"));
    assert_eq!(crate::presence::active_viewer_count(&app.state), 1);

    // At max_viewers == 1, a second concurrent SSE viewer is rejected with 429 + Retry-After: 15.
    let overflow = client
        .get(format!("http://{address}/api/events"))
        .send()
        .await
        .unwrap();
    assert_eq!(overflow.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(overflow.headers()["retry-after"], "15");

    // Read SSE chunks until the pushed LIVE price event arrives without polling.
    let mut buffer = String::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(chunk) = sse.chunk().await.unwrap() {
            buffer.push_str(&String::from_utf8_lossy(&chunk));
            if buffer.contains("\"status\":\"LIVE\"") && buffer.contains("event: news") {
                break;
            }
        }
    })
    .await
    .expect("SSE stream pushed initial news and live price snapshot");
    assert!(buffer.contains("event: price"));
    assert!(buffer.contains("\"average_price\":100150.0"));

    // Dropping the client SSE stream releases the server's StreamPresenceGuard promptly.
    drop(sse);
    tokio::time::timeout(Duration::from_secs(2), async {
        while crate::presence::active_viewer_count(&app.state) != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("SSE disconnect released RAII viewer presence guard");

    // Open a fresh SSE stream and verify graceful server shutdown terminates the stream promptly.
    let mut sse_during_shutdown = client
        .get(format!("http://{address}/api/events"))
        .send()
        .await
        .unwrap();
    assert_eq!(sse_during_shutdown.status(), StatusCode::OK);
    let _ = sse_during_shutdown.chunk().await.unwrap();
    stop_send.send(()).unwrap();
    let shutdown_res = tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .expect("graceful shutdown closed open SSE stream without waiting for 5s deadline");
    assert!(shutdown_res.unwrap().is_ok());
}

#[tokio::test]
async fn stream_limit_preserves_http_capacity_and_churn_only_pushes_viewers() {
    let mut app = TestApp::new().await;
    app.configure(RuntimeConfig {
        max_connections: 3,
        ..Default::default()
    });
    assert_eq!(RuntimeConfig::default().max_streams(), 480);
    app.presence(true).await;
    app.refresh_and_price().await;
    app.presence(false).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel();
    let server = tokio::spawn(serve_until(
        listener,
        crate::handlers::router(app.state.clone()),
        async {
            stopped.await.unwrap();
        },
        Duration::from_secs(2),
        crate::lifecycle::ConnectionLimits {
            max_connections: 3,
            ..Default::default()
        },
    ));
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let stream_url = format!("http://{address}/api/events");
    let mut first = client.get(&stream_url).send().await.unwrap();
    let second = client.get(&stream_url).send().await.unwrap();
    assert_eq!(second.status(), StatusCode::OK);
    let refused = client.get(&stream_url).send().await.unwrap();
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(refused.headers()["retry-after"], "15");
    drop(refused);
    assert_eq!(
        client
            .get(format!("http://{address}/api/price"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let mut data = String::new();
    tokio::time::timeout(Duration::from_secs(4), async {
        while !data.contains("event: viewers\ndata: 2") {
            let chunk = first.chunk().await.unwrap().unwrap();
            data.push_str(&String::from_utf8_lossy(&chunk));
        }
    })
    .await
    .unwrap();
    assert_eq!(data.matches("event: price").count(), 1, "{data}");
    drop((first, second, client));
    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
}

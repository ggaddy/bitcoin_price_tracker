use std::{
    convert::Infallible,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{
        Html, IntoResponse, Response,
        sse::{Event, Sse},
    },
    routing::{get, post},
};
use tokio_stream::wrappers::ReceiverStream;
use tracing::warn;

use crate::{
    config::REFRESH_INTERVAL_SECONDS,
    news::{
        NEWS_REFRESH_INTERVAL, cached_news_snapshot, project_published_news, trigger_news_refresh,
        trigger_or_read_news,
    },
    presence::{
        PresenceError, PresencePayload, PresenceResponse, StreamPresenceGuard, active_viewer_count,
        admit_stream,
    },
    refresh::{cached_prices, project_published_price, read_cached_price_snapshot},
    state::{AppState, PublishedState},
    ui::{preload_link_header, render_index_html},
};

struct GuardedSseStream {
    inner: ReceiverStream<Result<Event, Infallible>>,
    _guard: StreamPresenceGuard,
}

impl tokio_stream::Stream for GuardedSseStream {
    type Item = Result<Event, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.inner).poll_next(cx)
    }
}

pub(crate) fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/health", get(health))
        .route("/ready", get(ready))
        .route("/assets/dashboard.js", get(crate::ui::dashboard_js))
        .route("/assets/dashboard.css", get(crate::ui::dashboard_css))
        .route("/assets/{file}", get(crate::ui::hashed_asset))
        .route("/api/events", get(sse_events))
        .route("/api/price", get(btc_prices))
        .route("/api/news", get(crate::news::bitcoin_news))
        .route("/api/presence", post(update_presence))
        .layer(axum::extract::DefaultBodyLimit::max(1024))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::limits::limit_requests,
        ))
        .layer(axum::middleware::from_fn(crate::ui::security_headers))
        .with_state(state)
}

async fn index(State(state): State<AppState>) -> impl IntoResponse {
    let price = read_cached_price_snapshot(&state);
    let news = cached_news_snapshot(&state);
    let html = render_index_html(price.as_ref(), news.as_ref());
    let mut headers = HeaderMap::new();
    headers.insert(header::LINK, preload_link_header());
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    (headers, Html(html))
}

async fn update_presence(
    State(state): State<AppState>,
    Json(payload): Json<PresencePayload>,
) -> impl IntoResponse {
    match crate::presence::update_presence(&state, payload).await {
        Ok(response) => (StatusCode::OK, Json(response)).into_response(),
        Err(PresenceError::InvalidSession) => (
            StatusCode::BAD_REQUEST,
            Json(PresenceResponse {
                active_viewers: 0,
                price: None,
            }),
        )
            .into_response(),
        Err(PresenceError::CapacityReached { active_viewers }) => {
            tracing::debug!(active_viewers, "viewer capacity reached");
            (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "15")], Json(serde_json::json!({
                "active_viewers": active_viewers, "error": "Viewer capacity reached; retry later."
            }))).into_response()
        }
    }
}

async fn btc_prices(State(state): State<AppState>) -> impl IntoResponse {
    let (status, price) = cached_prices(&state).await;
    (status, Json(price))
}

#[derive(Clone, PartialEq)]
struct PricePushState {
    price_state: Option<std::sync::Arc<crate::rqlite::StoredPriceState>>,
    price_refreshing: bool,
    last_refresh_succeeded: bool,
    last_refresh_errors: Vec<String>,
    active_viewers: usize,
}

impl PricePushState {
    fn capture(published: &PublishedState, active_viewers: usize) -> Self {
        Self {
            price_state: published.price_state.clone(),
            price_refreshing: published.price_refreshing,
            last_refresh_succeeded: published.last_refresh_succeeded,
            last_refresh_errors: published.last_refresh_errors.clone(),
            active_viewers,
        }
    }
}

async fn sse_events(State(state): State<AppState>) -> Response {
    if state.is_stopping() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [("retry-after", "1")],
            Json(serde_json::json!({"error": "Server is shutting down."})),
        )
            .into_response();
    }
    let guard = match admit_stream(&state) {
        Ok(guard) => guard,
        Err(PresenceError::CapacityReached { active_viewers }) => {
            tracing::debug!(active_viewers, "SSE viewer capacity reached");
            return (
                StatusCode::TOO_MANY_REQUESTS,
                [("retry-after", "15")],
                Json(serde_json::json!({
                    "active_viewers": active_viewers,
                    "error": "Viewer capacity reached; retry later."
                })),
            )
                .into_response();
        }
        Err(PresenceError::InvalidSession) => {
            return StatusCode::BAD_REQUEST.into_response();
        }
    };

    let mut state_rx = state.subscribe_state();
    let mut presence_rx = state.presence.subscribe();
    let mut shutdown_rx = state.subscribe_shutdown();

    let (_, initial_price) = cached_prices(&state).await;
    let initial_news = trigger_or_read_news(&state).await;
    let initial_published = state_rx.borrow_and_update().clone();
    let _ = *presence_rx.borrow_and_update();

    let mut last_price_state =
        PricePushState::capture(&initial_published, initial_price.active_viewers);
    let initial_price_json =
        serde_json::to_string(&initial_price).unwrap_or_else(|_| "{}".to_string());
    let mut last_news_json =
        serde_json::to_string(&initial_news).unwrap_or_else(|_| "{}".to_string());

    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(16);
    let _ = tx.try_send(Ok(Event::default().event("price").data(initial_price_json)));
    let _ = tx.try_send(Ok(Event::default()
        .event("news")
        .data(last_news_json.clone())));

    let task_state = state.clone();
    tokio::spawn(async move {
        let cadence_period = Duration::from_secs(REFRESH_INTERVAL_SECONDS as u64);
        let mut cadence_tick =
            tokio::time::interval_at(tokio::time::Instant::now() + cadence_period, cadence_period);
        cadence_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let ping_period = Duration::from_secs(15);
        let mut ping_tick =
            tokio::time::interval_at(tokio::time::Instant::now() + ping_period, ping_period);
        ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            let mut should_check_state = false;
            tokio::select! {
                biased;
                () = tx.closed() => break,
                _ = shutdown_rx.changed() => break,
                res = state_rx.changed() => {
                    if res.is_err() {
                        break;
                    }
                    should_check_state = true;
                }
                res = presence_rx.changed() => {
                    if res.is_err() {
                        break;
                    }
                    should_check_state = true;
                }
                _ = cadence_tick.tick(), if !task_state.config.background_refresh => {
                    if task_state.is_stopping() {
                        break;
                    }
                    let _ = task_state.inspect_price(false).await;
                    let published = task_state.published_state();
                    let news_expired = published.news.checked_at.is_none_or(|at| {
                        task_state.clock.now_monotonic().saturating_duration_since(at)
                            >= NEWS_REFRESH_INTERVAL
                    });
                    if news_expired && !published.news.refreshing {
                        trigger_news_refresh(&task_state).await;
                    }
                }
                _ = ping_tick.tick() => {
                    if tx.send(Ok(Event::default().event("ping").data("1"))).await.is_err() {
                        break;
                    }
                }
            }

            if should_check_state {
                let published = state_rx.borrow().clone();
                let viewers = active_viewer_count(&task_state);
                let next_price_state = PricePushState::capture(&published, viewers);
                if next_price_state != last_price_state {
                    let price = project_published_price(&task_state, &published, viewers);
                    if let Ok(json) = serde_json::to_string(&price) {
                        last_price_state = next_price_state;
                        if tx
                            .send(Ok(Event::default().event("price").data(json)))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
                let news = project_published_news(&task_state, &published);
                if let Ok(news_json) = serde_json::to_string(&news)
                    && news_json != last_news_json
                {
                    last_news_json = news_json.clone();
                    if tx
                        .send(Ok(Event::default().event("news").data(news_json)))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    });

    let stream = GuardedSseStream {
        inner: ReceiverStream::new(rx),
        _guard: guard,
    };
    let mut response = Sse::new(stream).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
}

async fn health() -> impl IntoResponse {
    // Pure process & HTTP accept-loop liveness: never couple container restart
    // probes to storage availability or transient database elections.
    (StatusCode::OK, Json(serde_json::json!({"status": "ok"})))
}

async fn ready(State(state): State<AppState>) -> impl IntoResponse {
    if state.is_stopping() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"status": "unavailable"})),
        );
    }
    match state.rqlite.check_ready().await {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({"status": "ok"}))),
        Err(error) => {
            warn!(error = %error, "readiness rqlite probe failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"status": "unavailable"})),
            )
        }
    }
}

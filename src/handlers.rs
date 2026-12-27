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
    news::{
        FeedResponse, NEWS_REFRESH_INTERVAL, cached_news_snapshot, project_published_news,
        trigger_news_refresh,
    },
    presence::{
        PresenceError, PresencePayload, PresenceResponse, StreamPresenceGuard, active_viewer_count,
        admit_stream,
    },
    refresh::{
        cached_prices, project_published_price, read_cached_price_snapshot, trigger_viewer_refresh,
    },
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

fn price_changed(previous: &PublishedState, next: &PublishedState) -> bool {
    previous.price_state != next.price_state
        || previous.price_refreshing != next.price_refreshing
        || previous.last_refresh_succeeded != next.last_refresh_succeeded
        || previous.last_refresh_errors != next.last_refresh_errors
}

fn news_event(published: &PublishedState, news: &FeedResponse) -> Event {
    // A feed may expire between two subscriptions to an unchanged snapshot.
    let json = published.news_json[usize::from(news.stale)]
        .get_or_init(|| serde_json::to_string(news).expect("serializable feed"));
    Event::default().event("news").data(json)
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
                [("retry-after", "15"), ("connection", "close")],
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
    let mut shutdown_rx = state.subscribe_shutdown();

    trigger_viewer_refresh(&state).await;
    trigger_news_refresh(&state).await;
    // Capture after both triggers so a concurrent publication cannot be missed.
    let mut previous = state_rx.borrow_and_update().clone();
    let mut last_viewers = active_viewer_count(&state);
    let price = project_published_price(&state, &previous, last_viewers);
    let mut last_news = project_published_news(&state, &previous);
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(16);
    let _ = tx.try_send(Ok(Event::default()
        .event("price")
        .json_data(price)
        .expect("serializable price")));
    let _ = tx.try_send(Ok(news_event(&previous, &last_news)));

    let task_state = state.clone();
    tokio::spawn(async move {
        let cadence_period = Duration::from_secs(2);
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
                _ = cadence_tick.tick() => {
                    if task_state.is_stopping() {
                        break;
                    }
                    let count = active_viewer_count(&task_state);
                    if count != last_viewers {
                        last_viewers = count;
                        if tx.send(Ok(Event::default().event("viewers").data(count.to_string()))).await.is_err() {
                            break;
                        }
                    }
                    if task_state.config.background_refresh {
                        continue;
                    }
                    trigger_viewer_refresh(&task_state).await;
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
                let published = state_rx.borrow_and_update().clone();
                if price_changed(&previous, &published) {
                    let (viewers, json) = published.price_json.get_or_init(|| {
                        let price = project_published_price(
                            &task_state,
                            &published,
                            active_viewer_count(&task_state),
                        );
                        (
                            price.active_viewers,
                            serde_json::to_string(&price).expect("serializable price"),
                        )
                    });
                    last_viewers = *viewers;
                    if tx
                        .send(Ok(Event::default().event("price").data(json)))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                let news = project_published_news(&task_state, &published);
                if news != last_news {
                    if tx.send(Ok(news_event(&published, &news))).await.is_err() {
                        break;
                    }
                    last_news = news;
                }
                previous = published;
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

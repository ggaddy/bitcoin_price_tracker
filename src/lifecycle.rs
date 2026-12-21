use axum::Router;
use hyper::server::conn::http1;
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    service::TowerToHyperService,
};
use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Notify, Semaphore, watch},
    task::JoinSet,
};

const OVERLOAD_503_BODY: &str = "{\"error\":\"Server busy; retry later.\"}";
const OVERLOAD_503_RESPONSE: &[u8] = concat!(
    "HTTP/1.1 503 Service Unavailable\r\n",
    "content-type: application/json\r\n",
    "cache-control: no-store\r\n",
    "x-content-type-options: nosniff\r\n",
    "x-frame-options: DENY\r\n",
    "referrer-policy: no-referrer\r\n",
    "retry-after: 1\r\n",
    "connection: close\r\n",
    "content-length: 37\r\n\r\n",
    "{\"error\":\"Server busy; retry later.\"}"
)
.as_bytes();

#[derive(Clone, Copy)]
pub(crate) struct ConnectionLimits {
    pub(crate) max_connections: usize,
    pub(crate) header_timeout: Duration,
    pub(crate) lifetime: Duration,
}

impl Default for ConnectionLimits {
    fn default() -> Self {
        Self {
            max_connections: 512,
            header_timeout: Duration::from_secs(15),
            lifetime: Duration::from_secs(25),
        }
    }
}

struct RequestDeadlineGuard {
    active_deadline: Arc<Mutex<Option<tokio::time::Instant>>>,
    notify: Arc<Notify>,
}

impl Drop for RequestDeadlineGuard {
    fn drop(&mut self) {
        *self
            .active_deadline
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        self.notify.notify_one();
    }
}

#[derive(Clone)]
struct TrackedService<S> {
    inner: S,
    request_lifetime: Duration,
    active_deadline: Arc<Mutex<Option<tokio::time::Instant>>>,
    notify: Arc<Notify>,
}

impl<S, Req> hyper::service::Service<Req> for TrackedService<S>
where
    S: hyper::service::Service<Req>,
    S::Future: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn call(&self, req: Req) -> Self::Future {
        *self
            .active_deadline
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some(tokio::time::Instant::now() + self.request_lifetime);
        self.notify.notify_one();
        let guard = RequestDeadlineGuard {
            active_deadline: self.active_deadline.clone(),
            notify: self.notify.clone(),
        };
        let fut = self.inner.call(req);
        Box::pin(async move {
            let _guard = guard;
            fut.await
        })
    }
}

async fn shed_overloaded_connection(mut stream: TcpStream, peek_timeout: Duration) {
    debug_assert_eq!(OVERLOAD_503_BODY.len(), 37);
    let mut buffer = [0u8; 2048];
    let mut filled = 0;
    let _ = tokio::time::timeout(peek_timeout, async {
        while filled < buffer.len() {
            match stream.read(&mut buffer[filled..]).await {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    filled += read;
                    if buffer[..filled]
                        .windows(4)
                        .any(|window| window == b"\r\n\r\n")
                    {
                        break;
                    }
                }
            }
        }
    })
    .await;
    // Silent sockets (such as raw TCP probes or idle overflow connects) close
    // cleanly without bytes; HTTP callers receive a structured 503 + Retry-After
    // instead of an abrupt 0-byte EOF / TCP reset.
    if filled == 0 {
        return;
    }
    let _ = tokio::time::timeout(Duration::from_millis(250), async {
        stream.write_all(OVERLOAD_503_RESPONSE).await?;
        stream.shutdown().await
    })
    .await;
}

pub(crate) async fn serve_tracker_until(
    listener: TcpListener,
    state: crate::state::AppState,
    shutdown: impl Future<Output = ()>,
) -> Result<(), String> {
    let grace = Duration::from_secs(state.config.shutdown_seconds);
    let limits = ConnectionLimits {
        max_connections: state.config.max_connections,
        ..Default::default()
    };
    let (bg_stop_tx, mut bg_stop_rx) = watch::channel(false);
    let bg_task = state.config.background_refresh.then(|| {
        let state = state.clone();
        tokio::spawn(async move {
            // Check refresh eligibility every second instead of matching the 10-second
            // refresh gate exactly; trigger_background_refresh fast-paths on the watch
            // snapshot while the 10s snapshot/coordinator/lease gates enforce cadence,
            // avoiding microsecond or integer-second boundary skips across replicas.
            let mut refresh_ticker = tokio::time::interval(Duration::from_secs(1));
            refresh_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut sync_ticker = tokio::time::interval(Duration::from_secs(2));
            sync_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    biased;
                    _ = bg_stop_rx.changed() => break,
                    _ = sync_ticker.tick() => {
                        if state.is_stopping() {
                            break;
                        }
                        state.trigger_cluster_sync();
                    }
                    _ = refresh_ticker.tick() => {
                        if state.is_stopping() {
                            break;
                        }
                        tokio::select! {
                            biased;
                            _ = bg_stop_rx.changed() => break,
                            () = async {
                                crate::refresh::trigger_background_refresh(&state).await;
                                crate::news::trigger_news_refresh(&state).await;
                            } => {}
                        }
                    }
                }
            }
        })
    });
    let deadline = OnceLock::new();
    let stop = async {
        shutdown.await;
        state.stop();
        let _ = bg_stop_tx.send(true);
        let _ = deadline.set(tokio::time::Instant::now() + grace);
    };
    serve_until(
        listener,
        crate::handlers::router(state.clone()),
        stop,
        grace,
        limits,
    )
    .await?;
    if let Some(task) = bg_task {
        let _ = task.await;
    }
    // Background price work owns the refresh reservation through its rqlite commit.
    // Drain it within the same shutdown budget, not an additional grace period.
    if let Some(deadline) = deadline.get() {
        state.drain_until(*deadline).await?;
    }
    Ok(())
}

pub(crate) async fn serve_until(
    listener: TcpListener,
    app: Router,
    shutdown: impl Future<Output = ()>,
    grace: Duration,
    limits: ConnectionLimits,
) -> Result<(), String> {
    let slots = Arc::new(Semaphore::new(limits.max_connections));
    // Exec health probes connect over loopback. Remote clients cannot consume
    // these slots by supplying a forwarding header or saturating the origin.
    let local_slots = Arc::new(Semaphore::new(limits.max_connections.min(4)));
    let shed_slots = Arc::new(Semaphore::new(limits.max_connections.clamp(4, 128)));
    let (stop, _) = watch::channel(false);
    let mut connections = JoinSet::new();
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            biased;
            () = &mut shutdown => break,
            Some(result) = connections.join_next(), if !connections.is_empty() => {
                if let Err(error) = result {
                    tracing::warn!(%error, "connection task failed");
                }
            }
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        tracing::warn!(%error, "failed to accept connection");
                        tokio::select! {
                            () = &mut shutdown => break,
                            () = tokio::time::sleep(Duration::from_secs(1)) => continue,
                        }
                    }
                };
                // Admission applies before headers are parsed. Never queue a
                // semaphore waiter for an overloaded connection; shed excess
                // HTTP callers with a bounded 503 + Retry-After response.
                let pool = if peer.ip().is_loopback() { &local_slots } else { &slots };
                let Ok(permit) = pool.clone().try_acquire_owned() else {
                    if let Ok(shed_permit) = shed_slots.clone().try_acquire_owned() {
                        let peek_timeout = limits.header_timeout.min(Duration::from_millis(100));
                        connections.spawn(async move {
                            let _shed_permit = shed_permit;
                            shed_overloaded_connection(stream, peek_timeout).await;
                        });
                    } else {
                        drop(stream);
                    }
                    continue;
                };
                let active_deadline = Arc::new(Mutex::new(None));
                let notify = Arc::new(Notify::new());
                let service = TrackedService {
                    inner: TowerToHyperService::new(app.clone()),
                    request_lifetime: limits.lifetime,
                    active_deadline: active_deadline.clone(),
                    notify: notify.clone(),
                };
                let mut stopping = stop.subscribe();
                connections.spawn(async move {
                    let _permit = permit;
                    let mut builder = http1::Builder::new();
                    builder.timer(TokioTimer::new())
                        // Bounds both initial Slowloris headers and idle time
                        // between HTTP/1.1 keep-alive requests on reused sockets.
                        .header_read_timeout(limits.header_timeout)
                        .max_headers(64)
                        .max_buf_size(16 * 1024)
                        .keep_alive(true);
                    let connection = builder.serve_connection(TokioIo::new(stream), service);
                    tokio::pin!(connection);
                    let outcome = loop {
                        let current_deadline = *active_deadline
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        tokio::select! {
                            biased;
                            result = &mut connection => break Ok(result),
                            _ = stopping.changed() => {
                                connection.as_mut().graceful_shutdown();
                                break tokio::time::timeout(limits.lifetime, &mut connection)
                                    .await
                                    .map_err(|_| ());
                            }
                            () = async {
                                match current_deadline {
                                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                                    None => std::future::pending().await,
                                }
                            } => {
                                let expired = active_deadline
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                                    .is_some_and(|deadline| tokio::time::Instant::now() >= deadline);
                                if expired {
                                    break Err(());
                                }
                            }
                            () = notify.notified() => {}
                        }
                    };
                    if !matches!(outcome, Ok(Ok(()))) {
                        tracing::debug!("connection ended before completing its response");
                    }
                });
            }
        }
    }
    drop(listener);
    tracing::info!(
        grace_seconds = grace.as_secs(),
        "shutdown requested; draining requests"
    );
    let _ = stop.send(true);
    if tokio::time::timeout(grace, async {
        while connections.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        connections.abort_all();
        while connections.join_next().await.is_some() {}
        return Err("graceful shutdown deadline exceeded".to_string());
    }
    tracing::info!("HTTP shutdown completed");
    Ok(())
}

pub(crate) async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("install SIGTERM handler");
        tokio::select! {
            result = tokio::signal::ctrl_c() => { result.expect("install SIGINT handler"); },
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c()
        .await
        .expect("install interrupt handler");
}

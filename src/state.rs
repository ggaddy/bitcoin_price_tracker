use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use reqwest::Client;
use tokio::sync::{mpsc, oneshot, watch};
use tracing::warn;

use crate::{
    config::{REFRESH_INTERVAL_SECONDS, RuntimeConfig, UpstreamEndpoints},
    limits::RequestLimits,
    news::{NEWS_REFRESH_INTERVAL, NEWS_REFRESH_TIMEOUT, NewsItem},
    presence::{Presence, active_viewer_count},
    pricing::refresh_snapshot,
    refresh::{
        PriceInspectOutcome, RefreshCoordinator, RefreshPlan, provider_refresh_timestamps,
        refresh_skip_reason, snapshot_age_seconds,
    },
    rqlite::{LeaseAttempt, RqliteStore, StoredPriceState},
    util::{Clock, SystemClock},
};

pub(crate) type BoxNewsFuture =
    Pin<Box<dyn Future<Output = Result<Vec<NewsItem>, String>> + Send + 'static>>;

#[derive(Clone, Default)]
pub(crate) struct PublishedNews {
    pub(crate) checked_at: Option<Instant>,
    pub(crate) items: Option<Arc<Vec<NewsItem>>>,
    pub(crate) stale: bool,
    pub(crate) refreshing: bool,
}

#[derive(Clone, Default)]
pub(crate) struct PublishedState {
    pub(crate) price_state: Option<Arc<StoredPriceState>>,
    pub(crate) price_refreshing: bool,
    pub(crate) last_refresh_succeeded: bool,
    pub(crate) last_refresh_errors: Vec<String>,
    pub(crate) news: PublishedNews,
    pub(crate) other_pods_viewers: usize,
    // Lazily share serialized SSE data between subscribers to this publication.
    pub(crate) price_json: OnceLock<(usize, String)>,
    pub(crate) news_json: [OnceLock<String>; 2],
}

pub(crate) enum PriceRefreshResult {
    LeaseFailed,
    LeasedOut {
        lease_until_unix: i64,
        remote_state: Result<StoredPriceState, String>,
    },
    Completed {
        outcome: crate::pricing::RefreshOutcome,
        committed: Option<StoredPriceState>,
    },
}

pub(crate) enum ActorCommand {
    WarmStartup {
        reply: oneshot::Sender<Result<(), String>>,
    },
    InspectPrice {
        background: bool,
        reply: oneshot::Sender<PriceInspectOutcome>,
    },
    FinishColdLoad {
        loaded: Result<StoredPriceState, String>,
        background: bool,
        reply: oneshot::Sender<PriceInspectOutcome>,
    },
    EarlyPriceCommit(StoredPriceState),
    FinishPriceRefresh {
        plan: Box<RefreshPlan>,
        result: Box<PriceRefreshResult>,
    },
    AbortPriceRefresh,
    InspectNews {
        fetch: BoxNewsFuture,
        reply: oneshot::Sender<Arc<PublishedState>>,
    },
    FinishNewsRefresh {
        leased_out: Option<Option<crate::rqlite::StoredNewsRecord>>,
        result: Option<Result<Vec<NewsItem>, String>>,
        checked_at: Instant,
        checked_at_unix: i64,
    },
    TriggerClusterSync,
    FinishClusterSync {
        other_pods_viewers: Option<usize>,
        price_state: Option<StoredPriceState>,
        news_record: Option<crate::rqlite::StoredNewsRecord>,
    },
    Drain {
        reply: oneshot::Sender<()>,
    },
    #[cfg(test)]
    ClearPriceCache {
        reply: oneshot::Sender<()>,
    },
    #[cfg(test)]
    SetNewsCache {
        news: PublishedNews,
        reply: oneshot::Sender<()>,
    },
}

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) config: RuntimeConfig,
    pub(crate) limits: Arc<RequestLimits>,
    pub(crate) client: Client,
    pub(crate) rqlite: RqliteStore,
    pub(crate) endpoints: Arc<UpstreamEndpoints>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) presence: Arc<Presence>,
    published_rx: watch::Receiver<Arc<PublishedState>>,
    actor_tx: mpsc::Sender<ActorCommand>,
    stopping: Arc<AtomicBool>,
    shutdown_tx: Arc<watch::Sender<bool>>,
}

impl AppState {
    pub(crate) fn new(client: Client, rqlite: RqliteStore) -> Self {
        Self::with_dependencies(
            client,
            rqlite,
            UpstreamEndpoints::default(),
            Arc::new(SystemClock),
        )
    }

    pub(crate) fn with_config(mut self, config: RuntimeConfig) -> Self {
        self.limits = Arc::new(RequestLimits::new(&config, self.clock.now_monotonic()));
        self.config = config;
        let initial = Arc::new(PublishedState::default());
        let (published_tx, published_rx) = watch::channel(initial);
        let (actor_tx, actor_rx) = mpsc::channel(128);
        self.published_rx = published_rx;
        self.actor_tx = actor_tx;
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let actor_state = self.clone();
            handle.spawn(run_state_actor(actor_state, published_tx, actor_rx));
        }
        self
    }

    pub(crate) fn with_dependencies(
        client: Client,
        rqlite: RqliteStore,
        endpoints: UpstreamEndpoints,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let config = RuntimeConfig::default();
        let initial = Arc::new(PublishedState::default());
        let (published_tx, published_rx) = watch::channel(initial);
        let (actor_tx, actor_rx) = mpsc::channel(128);
        let (shutdown_tx, _) = watch::channel(false);
        let stopping = Arc::new(AtomicBool::new(false));
        let state = Self {
            limits: Arc::new(RequestLimits::new(&config, clock.now_monotonic())),
            config,
            client,
            rqlite,
            endpoints: Arc::new(endpoints),
            clock,
            presence: Arc::new(Presence::default()),
            published_rx,
            actor_tx,
            stopping,
            shutdown_tx: Arc::new(shutdown_tx),
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let actor_state = state.clone();
            handle.spawn(run_state_actor(actor_state, published_tx, actor_rx));
        }
        state
    }

    pub(crate) fn published_state(&self) -> Arc<PublishedState> {
        self.published_rx.borrow().clone()
    }

    pub(crate) fn subscribe_state(&self) -> watch::Receiver<Arc<PublishedState>> {
        self.published_rx.clone()
    }

    pub(crate) fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    pub(crate) fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        let _ = self.shutdown_tx.send(true);
    }

    pub(crate) fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    pub(crate) async fn drain_until(&self, deadline: tokio::time::Instant) -> Result<(), String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .actor_tx
            .send(ActorCommand::Drain { reply: reply_tx })
            .await
            .is_err()
        {
            return Ok(());
        }
        tokio::time::timeout_at(deadline, reply_rx)
            .await
            .map_err(|_| "background price refresh shutdown deadline exceeded".to_string())?
            .map_err(|_| "state actor stopped during shutdown drain".to_string())
    }

    pub(crate) async fn warm_price_cache(&self) -> Result<(), String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.actor_tx
            .send(ActorCommand::WarmStartup { reply: reply_tx })
            .await
            .map_err(|_| "state actor unavailable during startup warm-up".to_string())?;
        reply_rx
            .await
            .map_err(|_| "state actor dropped startup warm-up reply".to_string())?
    }

    pub(crate) async fn inspect_price(&self, background: bool) -> PriceInspectOutcome {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .actor_tx
            .send(ActorCommand::InspectPrice {
                background,
                reply: reply_tx,
            })
            .await
            .is_err()
        {
            return PriceInspectOutcome {
                published: self.published_state(),
                read_failed: false,
                refreshing: false,
                skip_reason: Some("Refresh skipped: server is shutting down.".into()),
            };
        }
        reply_rx.await.unwrap_or_else(|_| PriceInspectOutcome {
            published: self.published_state(),
            read_failed: false,
            refreshing: false,
            skip_reason: Some("Refresh skipped: server is shutting down.".into()),
        })
    }

    pub(crate) fn publish_early_price_commit(&self, committed: StoredPriceState) {
        let _ = self
            .actor_tx
            .try_send(ActorCommand::EarlyPriceCommit(committed));
    }

    pub(crate) async fn inspect_news(&self, fetch: BoxNewsFuture) -> Arc<PublishedState> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .actor_tx
            .send(ActorCommand::InspectNews {
                fetch,
                reply: reply_tx,
            })
            .await
            .is_err()
        {
            return self.published_state();
        }
        reply_rx.await.unwrap_or_else(|_| self.published_state())
    }

    pub(crate) fn trigger_cluster_sync(&self) {
        let _ = self.actor_tx.try_send(ActorCommand::TriggerClusterSync);
    }

    #[cfg(test)]
    pub(crate) async fn clear_price_cache(&self) {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .actor_tx
            .send(ActorCommand::ClearPriceCache { reply: reply_tx })
            .await
            .is_ok()
        {
            let _ = reply_rx.await;
        }
    }

    #[cfg(test)]
    pub(crate) async fn set_news_cache(&self, news: PublishedNews) {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .actor_tx
            .send(ActorCommand::SetNewsCache {
                news,
                reply: reply_tx,
            })
            .await
            .is_ok()
        {
            let _ = reply_rx.await;
        }
    }
}

struct ActorModel {
    price_state: Option<Arc<StoredPriceState>>,
    price_busy: bool,
    pending_background_prewarm: bool,
    sync_in_flight: bool,
    last_refresh_succeeded: bool,
    last_refresh_errors: Vec<String>,
    coordinator: RefreshCoordinator,
    news: PublishedNews,
    news_version: Option<i64>,
    other_pods_viewers: usize,
    drain_waiters: Vec<oneshot::Sender<()>>,
}

impl ActorModel {
    fn restore_news(&mut self, record: crate::rqlite::StoredNewsRecord, clock: &dyn Clock) -> bool {
        let now = clock.now_unix();
        let checked = record.checked_at_unix;
        // A repeated sync must neither extend freshness nor undo a local failure backoff.
        if self
            .news_version
            .is_some_and(|last| last >= checked && last <= now)
        {
            return false;
        }
        let valid_time = checked > 0 && checked <= now;
        if !valid_time && self.news.items.is_some() {
            return false;
        }
        let age = now.saturating_sub(checked);
        let checked_at = if valid_time && age < NEWS_REFRESH_INTERVAL.as_secs() as i64 {
            clock
                .now_monotonic()
                .checked_sub(Duration::from_secs(age as u64))
        } else {
            None
        };
        self.news_version = valid_time.then_some(checked);
        self.news = PublishedNews {
            checked_at,
            items: Some(Arc::new(record.items)),
            stale: record.stale || checked_at.is_none(),
            refreshing: false,
        };
        true
    }

    fn publish(&self, tx: &watch::Sender<Arc<PublishedState>>) -> Arc<PublishedState> {
        let next = Arc::new(PublishedState {
            price_state: self.price_state.clone(),
            price_refreshing: self.price_busy,
            last_refresh_succeeded: self.last_refresh_succeeded,
            last_refresh_errors: self.last_refresh_errors.clone(),
            news: self.news.clone(),
            other_pods_viewers: self.other_pods_viewers,
            price_json: OnceLock::new(),
            news_json: Default::default(),
        });
        let _ = tx.send(next.clone());
        next
    }

    fn finish_busy(&mut self, tx: &watch::Sender<Arc<PublishedState>>) -> Arc<PublishedState> {
        self.price_busy = false;
        let published = self.publish(tx);
        for waiter in self.drain_waiters.drain(..) {
            let _ = waiter.send(());
        }
        published
    }
}

async fn run_state_actor(
    state: AppState,
    watch_tx: watch::Sender<Arc<PublishedState>>,
    mut rx: mpsc::Receiver<ActorCommand>,
) {
    let mut model = ActorModel {
        price_state: None,
        price_busy: false,
        pending_background_prewarm: false,
        sync_in_flight: false,
        last_refresh_succeeded: false,
        last_refresh_errors: Vec::new(),
        coordinator: RefreshCoordinator::default(),
        news: PublishedNews::default(),
        news_version: None,
        other_pods_viewers: 0,
        drain_waiters: Vec::new(),
    };

    while let Some(cmd) = rx.recv().await {
        match cmd {
            ActorCommand::WarmStartup { reply } => {
                let result = match state.rqlite.load_price_state().await {
                    Ok(loaded) => {
                        model.price_state = Some(Arc::new(loaded));
                        if let Ok(Some(news_record)) = state.rqlite.load_news().await {
                            model.restore_news(news_record, state.clock.as_ref());
                        }
                        model.publish(&watch_tx);
                        Ok(())
                    }
                    Err(error) => Err(error),
                };
                let _ = reply.send(result);
            }
            ActorCommand::InspectPrice { background, reply } => {
                if model.price_state.is_none() {
                    if model.price_busy {
                        if background {
                            model.pending_background_prewarm = true;
                        }
                        let _ = reply.send(PriceInspectOutcome {
                            published: model.publish(&watch_tx),
                            read_failed: false,
                            refreshing: true,
                            skip_reason: Some(
                                "Refresh skipped: another refresh is in progress.".into(),
                            ),
                        });
                    } else {
                        model.price_busy = true;
                        model.publish(&watch_tx);
                        let rqlite = state.rqlite.clone();
                        let tx = state.actor_tx.clone();
                        tokio::spawn(async move {
                            let loaded =
                                rqlite.load_price_state_best_effort().await.map(|(s, _)| s);
                            let _ = tx
                                .send(ActorCommand::FinishColdLoad {
                                    loaded,
                                    background,
                                    reply,
                                })
                                .await;
                        });
                    }
                } else {
                    let outcome = admit_price_refresh(&state, &mut model, &watch_tx, background);
                    let _ = reply.send(outcome);
                }
            }
            ActorCommand::FinishColdLoad {
                loaded,
                background,
                reply,
            } => {
                let effective_background =
                    background || std::mem::take(&mut model.pending_background_prewarm);
                match loaded {
                    Ok(stored) => {
                        model.price_state = Some(Arc::new(stored));
                        model.price_busy = false;
                        let outcome = admit_price_refresh(
                            &state,
                            &mut model,
                            &watch_tx,
                            effective_background,
                        );
                        if !model.price_busy {
                            for waiter in model.drain_waiters.drain(..) {
                                let _ = waiter.send(());
                            }
                        }
                        let _ = reply.send(outcome);
                    }
                    Err(error) => {
                        warn!(error = %error, "failed to load rqlite price state");
                        let published = model.finish_busy(&watch_tx);
                        let _ = reply.send(PriceInspectOutcome {
                            published,
                            read_failed: true,
                            refreshing: false,
                            skip_reason: Some(
                                "Refresh skipped: stored price data could not be read.".into(),
                            ),
                        });
                    }
                }
            }
            ActorCommand::EarlyPriceCommit(committed) => {
                model.price_state = Some(Arc::new(committed));
                model.publish(&watch_tx);
            }
            ActorCommand::FinishPriceRefresh { plan, result } => match *result {
                PriceRefreshResult::LeaseFailed => {
                    model.coordinator.lease_failed(&plan);
                    model.last_refresh_succeeded = false;
                    model.last_refresh_errors = vec!["Refresh coordination unavailable.".into()];
                    model.finish_busy(&watch_tx);
                }
                PriceRefreshResult::LeasedOut {
                    lease_until_unix,
                    remote_state,
                } => {
                    model.coordinator.release_leased_out(
                        &plan,
                        state.clock.now_monotonic(),
                        state.clock.now_unix(),
                        lease_until_unix,
                    );
                    if let Ok(remote_state) = remote_state {
                        let newer_or_initial = match (&model.price_state, &remote_state.snapshot) {
                            (None, _) => true,
                            (Some(current), Some(remote_snap)) => {
                                current.snapshot.as_ref().is_none_or(|cur| {
                                    remote_snap.fetched_at_unix >= cur.fetched_at_unix
                                })
                            }
                            _ => false,
                        };
                        if newer_or_initial {
                            model.price_state = Some(Arc::new(remote_state));
                        }
                    }
                    model.finish_busy(&watch_tx);
                }
                PriceRefreshResult::Completed { outcome, committed } => {
                    model.coordinator.complete(
                        &plan,
                        &outcome.failures,
                        state.clock.now_monotonic(),
                        state.clock.now_unix(),
                    );
                    for error in &outcome.failures {
                        warn!(error = ?error, "provider refresh failed");
                    }
                    if let Some(committed_state) = committed {
                        model.price_state = Some(Arc::new(committed_state));
                    }
                    let mut succeeded = false;
                    let mut errors = Vec::new();
                    match outcome.stored {
                        Ok(saved) => succeeded = saved,
                        Err(error) => {
                            warn!(error = ?error, "price refresh failed");
                            errors.push(error.to_string());
                        }
                    }
                    if !succeeded {
                        errors.extend(outcome.failures.iter().map(ToString::to_string));
                    }
                    model.last_refresh_succeeded = succeeded;
                    model.last_refresh_errors = errors;
                    model.finish_busy(&watch_tx);
                }
            },
            ActorCommand::AbortPriceRefresh => {
                model.finish_busy(&watch_tx);
            }
            ActorCommand::InspectNews { fetch, reply } => {
                let now = state.clock.now_monotonic();
                let expired = model
                    .news
                    .checked_at
                    .is_none_or(|at| now.saturating_duration_since(at) >= NEWS_REFRESH_INTERVAL);
                if expired && !model.news.refreshing && !state.is_stopping() {
                    model.news.refreshing = true;
                    let published = model.publish(&watch_tx);
                    let _ = reply.send(published);
                    let deadline = tokio::time::Instant::now() + NEWS_REFRESH_TIMEOUT;
                    let actor_tx = state.actor_tx.clone();
                    let rqlite = state.rqlite.clone();
                    let clock = state.clock.clone();
                    let instance_id = state.config.instance_id.clone();
                    tokio::spawn(async move {
                        let timed = tokio::time::timeout_at(deadline, async {
                            let now_unix = clock.now_unix();
                            match rqlite
                                .try_acquire_lease("news", &instance_id, now_unix, 30)
                                .await
                            {
                                Ok(LeaseAttempt::Acquired) => (None, Some(fetch.await)),
                                Ok(LeaseAttempt::HeldByOther { .. }) => {
                                    (Some(rqlite.load_news().await.ok().flatten()), None)
                                }
                                Err(error) => (
                                    None,
                                    Some(Err(format!("news refresh lease unavailable: {error}"))),
                                ),
                            }
                        })
                        .await;
                        match timed {
                            Ok((Some(remote), _)) => {
                                let _ = actor_tx
                                    .send(ActorCommand::FinishNewsRefresh {
                                        leased_out: Some(remote),
                                        result: None,
                                        checked_at: clock.now_monotonic(),
                                        checked_at_unix: clock.now_unix(),
                                    })
                                    .await;
                            }
                            Ok((None, Some(result))) => {
                                let done_unix = clock.now_unix();
                                let done_mono = clock.now_monotonic();
                                if let Ok(ref items) = result {
                                    let _ = rqlite.store_news(items, done_unix, false).await;
                                }
                                let _ = actor_tx
                                    .send(ActorCommand::FinishNewsRefresh {
                                        leased_out: None,
                                        result: Some(result),
                                        checked_at: done_mono,
                                        checked_at_unix: done_unix,
                                    })
                                    .await;
                            }
                            Ok((None, None)) | Err(_) => {
                                let _ = actor_tx
                                    .send(ActorCommand::FinishNewsRefresh {
                                        leased_out: None,
                                        result: Some(Err("RSS refresh deadline exceeded".into())),
                                        checked_at: clock.now_monotonic(),
                                        checked_at_unix: clock.now_unix(),
                                    })
                                    .await;
                            }
                        }
                    });
                } else {
                    let _ = reply.send(model.publish(&watch_tx));
                }
            }
            ActorCommand::FinishNewsRefresh {
                leased_out,
                result,
                checked_at,
                checked_at_unix,
            } => {
                if let Some(remote) = leased_out {
                    if let Some(record) = remote {
                        model.restore_news(record, state.clock.as_ref());
                    }
                } else if let Some(outcome) = result {
                    match outcome {
                        Ok(items) => {
                            model.news_version = Some(checked_at_unix);
                            model.news.items = Some(Arc::new(items));
                            model.news.stale = false;
                        }
                        Err(error) => {
                            warn!("Bitcoin RSS refresh failed: {error}");
                            model.news.stale = true;
                        }
                    }
                    model.news.checked_at = Some(checked_at);
                }
                model.news.refreshing = false;
                model.publish(&watch_tx);
            }
            ActorCommand::TriggerClusterSync => {
                if !model.sync_in_flight && !state.is_stopping() {
                    model.sync_in_flight = true;
                    let rqlite = state.rqlite.clone();
                    let pod_id = state.config.instance_id.clone();
                    let local_viewers = state.presence.local_count(state.clock.now_monotonic());
                    let now_unix = state.clock.now_unix();
                    let sync_prices = !model.price_busy;
                    let sync_news = !model.news.refreshing;
                    let actor_tx = state.actor_tx.clone();
                    tokio::spawn(async move {
                        let other_pods_viewers = rqlite
                            .sync_pod_presence(&pod_id, local_viewers, now_unix, 10)
                            .await
                            .ok();
                        let price_state = if sync_prices {
                            rqlite
                                .load_price_state_best_effort()
                                .await
                                .ok()
                                .map(|(s, _)| s)
                        } else {
                            None
                        };
                        let news_record = if sync_news {
                            rqlite.load_news().await.ok().flatten()
                        } else {
                            None
                        };
                        let _ = actor_tx
                            .send(ActorCommand::FinishClusterSync {
                                other_pods_viewers,
                                price_state,
                                news_record,
                            })
                            .await;
                    });
                }
            }
            ActorCommand::FinishClusterSync {
                other_pods_viewers,
                price_state,
                news_record,
            } => {
                model.sync_in_flight = false;
                let mut changed = false;
                if let Some(other) = other_pods_viewers
                    && model.other_pods_viewers != other
                {
                    model.other_pods_viewers = other;
                    changed = true;
                }
                if !model.price_busy
                    && let Some(remote_prices) = price_state
                {
                    let newer_or_initial = match (&model.price_state, &remote_prices.snapshot) {
                        (None, _) => true,
                        (Some(current), Some(remote_snap)) => current
                            .snapshot
                            .as_ref()
                            .is_none_or(|cur| remote_snap.fetched_at_unix >= cur.fetched_at_unix),
                        _ => false,
                    };
                    if newer_or_initial && model.price_state.as_deref() != Some(&remote_prices) {
                        model.price_state = Some(Arc::new(remote_prices));
                        changed = true;
                    }
                }
                if !model.news.refreshing
                    && let Some(record) = news_record
                    && model.restore_news(record, state.clock.as_ref())
                {
                    changed = true;
                }
                if changed {
                    model.publish(&watch_tx);
                }
            }
            ActorCommand::Drain { reply } => {
                if !model.price_busy {
                    let _ = reply.send(());
                } else {
                    model.drain_waiters.push(reply);
                }
            }
            #[cfg(test)]
            ActorCommand::ClearPriceCache { reply } => {
                model.price_state = None;
                model.publish(&watch_tx);
                let _ = reply.send(());
            }
            #[cfg(test)]
            ActorCommand::SetNewsCache { news, reply } => {
                model.news = news;
                model.publish(&watch_tx);
                let _ = reply.send(());
            }
        }
    }
}

fn admit_price_refresh(
    state: &AppState,
    model: &mut ActorModel,
    watch_tx: &watch::Sender<Arc<PublishedState>>,
    background: bool,
) -> PriceInspectOutcome {
    let now_unix = state.clock.now_unix();
    let local_viewers = state.presence.local_count(state.clock.now_monotonic());
    let active_viewers = local_viewers.saturating_add(model.other_pods_viewers);
    let stored = model.price_state.as_ref();
    let fetched_age = stored
        .and_then(|s| s.snapshot.as_ref())
        .and_then(|snap| snapshot_age_seconds(snap, now_unix));

    if state.is_stopping() {
        return PriceInspectOutcome {
            published: model.publish(watch_tx),
            read_failed: false,
            refreshing: model.price_busy,
            skip_reason: Some("Refresh skipped: server is shutting down.".into()),
        };
    }
    if model.price_busy {
        return PriceInspectOutcome {
            published: model.publish(watch_tx),
            read_failed: false,
            refreshing: true,
            skip_reason: Some("Refresh skipped: another refresh is in progress.".into()),
        };
    }
    if !background {
        if let Some(reason) = refresh_skip_reason(active_viewers, fetched_age) {
            return PriceInspectOutcome {
                published: model.publish(watch_tx),
                read_failed: false,
                refreshing: false,
                skip_reason: Some(reason),
            };
        }
    } else if let Some(age) = fetched_age
        && age < REFRESH_INTERVAL_SECONDS
    {
        return PriceInspectOutcome {
            published: model.publish(watch_tx),
            read_failed: false,
            refreshing: false,
            skip_reason: None,
        };
    }

    let generation = if background {
        state.presence.generation().max(1)
    } else {
        state.presence.generation()
    };
    let stored_attempts = provider_refresh_timestamps(model.price_state.as_deref(), now_unix);
    match model.coordinator.begin(
        state.clock.now_monotonic(),
        now_unix,
        generation,
        stored_attempts,
    ) {
        Ok(plan) => {
            model.price_busy = true;
            let cold_start = plan.sources.len() > 1
                && model
                    .price_state
                    .as_ref()
                    .is_none_or(|s| s.snapshot.is_none());
            let published = model.publish(watch_tx);
            let task_state = state.clone();
            let actor_tx = state.actor_tx.clone();
            tokio::spawn(async move {
                if task_state.is_stopping()
                    || (!background && active_viewer_count(&task_state) == 0)
                {
                    let _ = actor_tx.send(ActorCommand::AbortPriceRefresh).await;
                    return;
                }
                let lease = task_state
                    .rqlite
                    .try_acquire_lease(
                        "prices",
                        &task_state.config.instance_id,
                        task_state.clock.now_unix(),
                        REFRESH_INTERVAL_SECONDS,
                    )
                    .await;
                let result = match lease {
                    Ok(LeaseAttempt::Acquired) => {
                        let (outcome, committed) =
                            refresh_snapshot(&task_state, &plan.sources, cold_start).await;
                        PriceRefreshResult::Completed { outcome, committed }
                    }
                    Ok(LeaseAttempt::HeldByOther { lease_until_unix }) => {
                        let remote_state = task_state
                            .rqlite
                            .load_price_state_best_effort()
                            .await
                            .map(|(s, _)| s);
                        PriceRefreshResult::LeasedOut {
                            lease_until_unix,
                            remote_state,
                        }
                    }
                    Err(error) => {
                        warn!(%error, "price refresh lease unavailable");
                        PriceRefreshResult::LeaseFailed
                    }
                };
                let _ = actor_tx
                    .send(ActorCommand::FinishPriceRefresh {
                        plan: Box::new(plan),
                        result: Box::new(result),
                    })
                    .await;
            });
            PriceInspectOutcome {
                published,
                read_failed: false,
                refreshing: true,
                skip_reason: Some("Refresh scheduled in the background.".into()),
            }
        }
        Err(reason) => PriceInspectOutcome {
            published: model.publish(watch_tx),
            read_failed: false,
            refreshing: false,
            skip_reason: Some(reason.into()),
        },
    }
}

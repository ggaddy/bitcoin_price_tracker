use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::watch;

use crate::{config::VIEWER_TTL_SECONDS, models::PriceResponse, state::AppState};

#[derive(Default)]
struct PresenceInner {
    viewers: HashMap<String, Instant>,
    stream_viewers: usize,
}

pub(crate) struct Presence {
    inner: Mutex<PresenceInner>,
    generation: AtomicU64,
    change_tx: watch::Sender<u64>,
    change_seq: AtomicU64,
}

impl Default for Presence {
    fn default() -> Self {
        let (change_tx, _) = watch::channel(0);
        Self {
            inner: Mutex::new(PresenceInner::default()),
            generation: AtomicU64::new(0),
            change_tx,
            change_seq: AtomicU64::new(0),
        }
    }
}

impl Presence {
    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    pub(crate) fn local_count(&self, now: Instant) -> usize {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        prune_inactive_viewers(&mut inner.viewers, now);
        inner.stream_viewers.saturating_add(inner.viewers.len())
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<u64> {
        self.change_tx.subscribe()
    }

    fn notify_local_change(&self) {
        let next = self.change_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.change_tx.send(next);
    }
}

pub(crate) struct StreamPresenceGuard {
    state: AppState,
}

impl Drop for StreamPresenceGuard {
    fn drop(&mut self) {
        {
            let mut inner = self
                .state
                .presence
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.stream_viewers = inner.stream_viewers.saturating_sub(1);
        }
        self.state.presence.notify_local_change();
        self.state.notify_presence_changed();
    }
}

pub(crate) fn admit_stream(state: &AppState) -> Result<StreamPresenceGuard, PresenceError> {
    let other_pods = state.published_state().other_pods_viewers;
    {
        let mut inner = state
            .presence
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = state.clock.now_monotonic();
        prune_inactive_viewers(&mut inner.viewers, now);
        let prev_local = inner.stream_viewers.saturating_add(inner.viewers.len());
        let cluster_total = prev_local.saturating_add(other_pods);
        if cluster_total >= state.config.max_viewers {
            return Err(PresenceError::CapacityReached {
                active_viewers: cluster_total,
            });
        }
        inner.stream_viewers = inner.stream_viewers.saturating_add(1);
        if prev_local == 0 {
            state.presence.generation.fetch_add(1, Ordering::SeqCst);
        }
    }
    state.presence.notify_local_change();
    state.notify_presence_changed();
    Ok(StreamPresenceGuard {
        state: state.clone(),
    })
}

#[derive(Debug)]
pub(crate) enum PresenceError {
    InvalidSession,
    CapacityReached { active_viewers: usize },
}

#[derive(Deserialize)]
pub(crate) struct PresencePayload {
    pub(crate) session_id: String,
    pub(crate) active: bool,
    #[serde(default)]
    pub(crate) include_price: bool,
}

#[derive(Serialize)]
pub(crate) struct PresenceResponse {
    pub(crate) active_viewers: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) price: Option<PriceResponse>,
}

pub(crate) async fn update_presence(
    state: &AppState,
    payload: PresencePayload,
) -> Result<PresenceResponse, PresenceError> {
    if !is_valid_session_id(&payload.session_id) {
        return Err(PresenceError::InvalidSession);
    }
    let include_price = payload.active && payload.include_price;
    let other_pods = state.published_state().other_pods_viewers;
    let (active_viewers, count_changed) = {
        let mut inner = state
            .presence
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Sample time after admission to the critical section.
        let now = state.clock.now_monotonic();
        prune_inactive_viewers(&mut inner.viewers, now);
        let prev_local = inner.stream_viewers.saturating_add(inner.viewers.len());
        let cluster_total = prev_local.saturating_add(other_pods);
        if payload.active
            && !inner.viewers.contains_key(&payload.session_id)
            && cluster_total >= state.config.max_viewers
        {
            return Err(PresenceError::CapacityReached {
                active_viewers: cluster_total,
            });
        }
        if payload.active {
            inner.viewers.insert(payload.session_id, now);
        } else {
            inner.viewers.remove(&payload.session_id);
        }
        let next_local = inner.stream_viewers.saturating_add(inner.viewers.len());
        if payload.active && prev_local == 0 && next_local > 0 {
            state.presence.generation.fetch_add(1, Ordering::SeqCst);
        }
        (
            next_local.saturating_add(other_pods),
            prev_local != next_local,
        )
    };
    if count_changed {
        state.presence.notify_local_change();
        state.notify_presence_changed();
    }
    // Only admitted active viewers may request a startup price. Release the
    // viewer lock before contacting the state actor or performing network I/O.
    let price = if include_price {
        Some(crate::refresh::cached_prices(state).await.1)
    } else {
        None
    };
    Ok(PresenceResponse {
        active_viewers,
        price,
    })
}

pub(crate) fn active_viewer_count(state: &AppState) -> usize {
    let local = state.presence.local_count(state.clock.now_monotonic());
    local.saturating_add(state.published_state().other_pods_viewers)
}

fn prune_inactive_viewers(viewers: &mut HashMap<String, Instant>, now: Instant) {
    let ttl = Duration::from_secs(VIEWER_TTL_SECONDS as u64);
    viewers.retain(|_, last_seen| now.saturating_duration_since(*last_seen) <= ttl);
}

fn is_valid_session_id(session_id: &str) -> bool {
    !session_id.is_empty()
        && session_id.len() <= 128
        && session_id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
}

#[cfg(test)]
mod tests {
    use super::{
        PresenceError, PresencePayload, active_viewer_count, is_valid_session_id,
        prune_inactive_viewers, update_presence,
    };
    use crate::config::VIEWER_TTL_SECONDS;
    use std::{
        collections::HashMap,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::{Duration, Instant},
    };

    #[test]
    fn session_ids_must_be_ascii_and_reasonable_length() {
        assert!(is_valid_session_id("viewer_123-abc"));
        assert!(!is_valid_session_id(""));
        assert!(!is_valid_session_id("contains space"));
        assert!(!is_valid_session_id(&"x".repeat(129)));
    }

    #[tokio::test]
    async fn invalid_presence_cannot_mutate_admission_or_request_a_startup_price() {
        let app = crate::test_support::TestApp::new().await;
        for session_id in [
            "".to_string(),
            "contains space".to_string(),
            "x".repeat(129),
        ] {
            for active in [true, false] {
                let result = update_presence(
                    &app.state,
                    PresencePayload {
                        session_id: session_id.clone(),
                        active,
                        include_price: true,
                    },
                )
                .await;
                assert!(matches!(result, Err(PresenceError::InvalidSession)));
                assert_eq!(active_viewer_count(&app.state), 0);
                assert_eq!(app.state.presence.generation(), 0);
                assert_eq!(app.upstreams.request_counts(), [0; 4]);
            }
        }
    }

    #[test]
    fn viewer_pruning_keeps_exact_ttl_boundary_and_removes_older_entries() {
        let start = Instant::now();
        let mut viewers = HashMap::from([
            ("at-ttl".to_string(), start),
            ("expired".to_string(), start),
        ]);
        let boundary = start + Duration::from_secs(VIEWER_TTL_SECONDS as u64);
        prune_inactive_viewers(&mut viewers, boundary);
        assert_eq!(viewers.len(), 2);

        viewers.insert("fresh".to_string(), boundary);
        prune_inactive_viewers(&mut viewers, boundary + Duration::from_nanos(1));
        assert_eq!(viewers.len(), 1);
        assert!(viewers.contains_key("fresh"));
    }

    #[tokio::test]
    async fn first_active_viewer_marks_full_refresh_pending() {
        let app = crate::test_support::TestApp::new().await;
        assert_eq!(app.state.presence.generation(), 0);
        app.presence_for("a", true).await;
        assert_eq!(app.state.presence.generation(), 1);
        app.presence_for("b", true).await;
        assert_eq!(app.state.presence.generation(), 1);
        app.presence_for("a", false).await;
        app.presence_for("b", false).await;
        assert_eq!(app.state.presence.generation(), 1);
        app.presence_for("c", true).await;
        assert_eq!(app.state.presence.generation(), 2);
    }

    #[tokio::test]
    async fn presence_samples_time_after_acquiring_the_viewer_lock() {
        struct SteppingClock {
            base: Instant,
            calls: AtomicUsize,
            steps_secs: Vec<u64>,
        }
        impl crate::util::Clock for SteppingClock {
            fn now_monotonic(&self) -> Instant {
                let idx = self.calls.fetch_add(1, Ordering::SeqCst);
                let secs = self
                    .steps_secs
                    .get(idx)
                    .copied()
                    .unwrap_or_else(|| *self.steps_secs.last().unwrap_or(&0));
                self.base + Duration::from_secs(secs)
            }
            fn now_unix(&self) -> i64 {
                1_700_000_000
            }
        }

        let clock = Arc::new(SteppingClock {
            base: Instant::now(),
            calls: AtomicUsize::new(0),
            steps_secs: vec![0, 0, 20, 10],
        });
        let rqlite = crate::rqlite::RqliteStore::new(reqwest::Client::new(), "http://127.0.0.1:9");
        let state = crate::state::AppState::with_dependencies(
            reqwest::Client::new(),
            rqlite,
            crate::config::UpstreamEndpoints::default(),
            clock,
        );
        // Calls 0 (RequestLimits::new) & 1 (first update_presence -> t=0).
        update_presence(
            &state,
            PresencePayload {
                session_id: "viewer-a".into(),
                active: true,
                include_price: false,
            },
        )
        .await
        .unwrap();
        // Hold the internal viewer mutex directly while verifying time isn't sampled before lock.
        let held = state.presence.inner.lock().unwrap();
        let seen = Arc::new(Mutex::new(None));
        let seen_clone = seen.clone();
        let state_clone = state.clone();
        let handle = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let res = rt
                .block_on(update_presence(
                    &state_clone,
                    PresencePayload {
                        session_id: "viewer-b".into(),
                        active: true,
                        include_price: false,
                    },
                ))
                .unwrap();
            *seen_clone.lock().unwrap() = Some(res.active_viewers);
        });
        std::thread::sleep(Duration::from_millis(15));
        drop(held);
        handle.join().unwrap();
        // Call 2 inside update_presence sampled t=20s after acquiring the lock, pruning viewer-a.
        assert_eq!(*seen.lock().unwrap(), Some(1));
    }

    #[tokio::test]
    async fn stream_presence_guard_enforces_capacity_and_releases_on_drop() {
        let mut app = crate::test_support::TestApp::new().await;
        app.configure(crate::config::RuntimeConfig {
            max_viewers: 2,
            ..Default::default()
        });
        assert_eq!(active_viewer_count(&app.state), 0);
        assert_eq!(app.state.presence.generation(), 0);

        let guard1 = super::admit_stream(&app.state).unwrap();
        assert_eq!(active_viewer_count(&app.state), 1);
        assert_eq!(app.state.presence.generation(), 1);

        let guard2 = super::admit_stream(&app.state).unwrap();
        assert_eq!(active_viewer_count(&app.state), 2);
        assert_eq!(app.state.presence.generation(), 1);

        assert!(matches!(
            super::admit_stream(&app.state),
            Err(PresenceError::CapacityReached { active_viewers: 2 })
        ));

        drop(guard1);
        assert_eq!(active_viewer_count(&app.state), 1);
        drop(guard2);
        assert_eq!(active_viewer_count(&app.state), 0);

        let _guard3 = super::admit_stream(&app.state).unwrap();
        assert_eq!(active_viewer_count(&app.state), 1);
        assert_eq!(app.state.presence.generation(), 2);
    }
}

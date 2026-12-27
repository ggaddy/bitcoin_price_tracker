use axum::http::StatusCode;
use std::{
    sync::Arc,
    time::{Duration, Instant, UNIX_EPOCH},
};

use crate::{
    config::{REFRESH_INTERVAL_SECONDS, SOURCE_MAX_AGE_SECONDS},
    errors::{ProviderError, ProviderErrorKind, RetryAfter},
    freshness::evaluate_quotes,
    models::{LastAttempt, PriceResponse, PriceStatus, is_valid_price},
    presence::active_viewer_count,
    pricing::UpstreamSource,
    rqlite::{SnapshotRecord, StoredPriceState},
    state::{AppState, PublishedState},
};

pub(crate) struct PriceInspectOutcome {
    pub(crate) published: Arc<PublishedState>,
    pub(crate) read_failed: bool,
    pub(crate) refreshing: bool,
    pub(crate) skip_reason: Option<String>,
}

pub(crate) async fn cached_prices(state: &AppState) -> (StatusCode, PriceResponse) {
    // Fast lock-free read path over the StateActor's tokio::sync::watch channel.
    // Readers only contact StateActor when uncached or when an active viewer sees
    // quotes eligible for a new 10-second refresh attempt.
    let fast = state.published_state();
    let active_viewers = active_viewer_count(state);
    let now_unix = state.clock.now_unix();
    let fast_age = fast
        .price_state
        .as_ref()
        .and_then(|s| s.snapshot.as_ref())
        .and_then(|snap| snapshot_age_seconds(snap, now_unix));

    let (published, read_failed, refreshing, refresh_skipped_reason) = if fast.price_state.is_some()
        && (state.is_stopping()
            || fast.price_refreshing
            || refresh_skip_reason(active_viewers, fast_age).is_some())
    {
        let reason = if state.is_stopping() {
            Some("Refresh skipped: server is shutting down.".to_string())
        } else if fast.price_refreshing {
            Some("Refresh skipped: another refresh is in progress.".to_string())
        } else {
            refresh_skip_reason(active_viewers, fast_age)
        };
        (fast.clone(), false, fast.price_refreshing, reason)
    } else {
        let inspected = state.inspect_price(false).await;
        (
            inspected.published,
            inspected.read_failed,
            inspected.refreshing,
            inspected.skip_reason,
        )
    };

    let response_now = state.clock.now_unix();
    let active_viewers = active_viewer_count(state);
    let stored = if read_failed {
        Arc::new(StoredPriceState {
            snapshot: None,
            provider_health: Vec::new(),
        })
    } else {
        published
            .price_state
            .clone()
            .unwrap_or_else(|| Arc::new(StoredPriceState::default()))
    };

    let fetched_at_unix = stored
        .snapshot
        .as_ref()
        .map_or(0, |snapshot| snapshot.fetched_at_unix);
    let fetched_age_seconds = stored
        .snapshot
        .as_ref()
        .and_then(|snapshot| snapshot_age_seconds(snapshot, response_now));

    let had_snapshot = stored.snapshot.is_some();
    let (quotes, mut warnings) = stored.snapshot.as_ref().map_or_else(
        || {
            (
                Vec::new(),
                vec!["No stored BTC price snapshot is available yet.".to_string()],
            )
        },
        |snapshot| (snapshot.sources.clone(), snapshot.warnings.clone()),
    );
    let mut evaluated = evaluate_quotes(quotes, &stored.provider_health, response_now);
    if !published.last_refresh_errors.is_empty() && evaluated.status == PriceStatus::Live {
        evaluated.status = PriceStatus::Degraded;
    }
    warnings.splice(
        0..0,
        published.last_refresh_errors.iter().map(|error| {
            if had_snapshot {
                format!("Refresh failed; serving latest stored snapshot: {error}")
            } else {
                error.clone()
            }
        }),
    );
    let status = if read_failed {
        warnings = vec!["Failed to load stored price data.".to_string()];
        StatusCode::INTERNAL_SERVER_ERROR
    } else if evaluated.sources.is_empty() {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    };
    tracing::debug!(
        http_status = status.as_u16(),
        refreshing,
        skip_reason = ?refresh_skipped_reason,
        price_status = ?evaluated.status,
        fresh_sources = evaluated.coverage.fresh_source_count,
        active_viewers,
        "price response"
    );
    (
        status,
        PriceResponse {
            symbol: "BTC",
            currency: "USD",
            sources: evaluated.sources,
            provider_health: stored.provider_health.clone(),
            average_price: evaluated.average_price,
            spread: evaluated.spread,
            status: evaluated.status,
            coverage: evaluated.coverage,
            source_max_age_seconds: SOURCE_MAX_AGE_SECONDS,
            evaluated_at_unix: response_now,
            fetched_at_unix,
            fetched_age_seconds,
            warnings,
            refresh_succeeded: published.last_refresh_succeeded && !read_failed,
            refreshing,
            stale: evaluated.status != PriceStatus::Live,
            active_viewers,
            refresh_skipped_reason,
        },
    )
}

pub(crate) fn read_cached_price_snapshot(state: &AppState) -> Option<PriceResponse> {
    let published = state.published_state();
    let stored = published.price_state.as_ref()?;
    let snapshot = stored.snapshot.as_ref()?;
    let response_now = state.clock.now_unix();
    let active_viewers = active_viewer_count(state);
    let fetched_at_unix = snapshot.fetched_at_unix;
    let fetched_age_seconds = snapshot_age_seconds(snapshot, response_now);
    let mut evaluated = evaluate_quotes(
        snapshot.sources.clone(),
        &stored.provider_health,
        response_now,
    );
    if !published.last_refresh_errors.is_empty() && evaluated.status == PriceStatus::Live {
        evaluated.status = PriceStatus::Degraded;
    }
    let mut warnings = snapshot.warnings.clone();
    warnings.splice(
        0..0,
        published
            .last_refresh_errors
            .iter()
            .map(|error| format!("Refresh failed; serving latest stored snapshot: {error}")),
    );
    Some(PriceResponse {
        symbol: "BTC",
        currency: "USD",
        sources: evaluated.sources,
        provider_health: stored.provider_health.clone(),
        average_price: evaluated.average_price,
        spread: evaluated.spread,
        status: evaluated.status,
        coverage: evaluated.coverage,
        source_max_age_seconds: SOURCE_MAX_AGE_SECONDS,
        evaluated_at_unix: response_now,
        fetched_at_unix,
        fetched_age_seconds,
        warnings,
        refresh_succeeded: published.last_refresh_succeeded,
        refreshing: published.price_refreshing,
        stale: evaluated.status != PriceStatus::Live,
        active_viewers,
        refresh_skipped_reason: None,
    })
}

pub(crate) fn project_published_price(
    state: &AppState,
    published: &PublishedState,
    active_viewers: usize,
) -> PriceResponse {
    let response_now = state.clock.now_unix();
    let stored = published
        .price_state
        .clone()
        .unwrap_or_else(|| Arc::new(StoredPriceState::default()));
    let fetched_at_unix = stored
        .snapshot
        .as_ref()
        .map_or(0, |snapshot| snapshot.fetched_at_unix);
    let fetched_age_seconds = stored
        .snapshot
        .as_ref()
        .and_then(|snapshot| snapshot_age_seconds(snapshot, response_now));
    let had_snapshot = stored.snapshot.is_some();
    let (quotes, mut warnings) = stored.snapshot.as_ref().map_or_else(
        || {
            (
                Vec::new(),
                vec!["No stored BTC price snapshot is available yet.".to_string()],
            )
        },
        |snapshot| (snapshot.sources.clone(), snapshot.warnings.clone()),
    );
    let mut evaluated = evaluate_quotes(quotes, &stored.provider_health, response_now);
    if !published.last_refresh_errors.is_empty() && evaluated.status == PriceStatus::Live {
        evaluated.status = PriceStatus::Degraded;
    }
    warnings.splice(
        0..0,
        published.last_refresh_errors.iter().map(|error| {
            if had_snapshot {
                format!("Refresh failed; serving latest stored snapshot: {error}")
            } else {
                error.clone()
            }
        }),
    );
    PriceResponse {
        symbol: "BTC",
        currency: "USD",
        sources: evaluated.sources,
        provider_health: stored.provider_health.clone(),
        average_price: evaluated.average_price,
        spread: evaluated.spread,
        status: evaluated.status,
        coverage: evaluated.coverage,
        source_max_age_seconds: SOURCE_MAX_AGE_SECONDS,
        evaluated_at_unix: response_now,
        fetched_at_unix,
        fetched_age_seconds,
        warnings,
        refresh_succeeded: published.last_refresh_succeeded,
        refreshing: published.price_refreshing,
        stale: evaluated.status != PriceStatus::Live,
        active_viewers,
        refresh_skipped_reason: None,
    }
}

pub(crate) async fn trigger_background_refresh(state: &AppState) {
    if state.is_stopping() {
        return;
    }
    let fast = state.published_state();
    if let Some(price_state) = fast.price_state.as_ref() {
        if fast.price_refreshing {
            return;
        }
        if let Some(snapshot) = price_state.snapshot.as_ref()
            && snapshot_age_seconds(snapshot, state.clock.now_unix())
                .is_some_and(|age| age < REFRESH_INTERVAL_SECONDS)
        {
            return;
        }
    }
    let _ = state.inspect_price(true).await;
}

pub(crate) async fn trigger_viewer_refresh(state: &AppState) {
    if state.is_stopping() {
        return;
    }
    let fast = state.published_state();
    let active_viewers = active_viewer_count(state);
    if fast.price_state.is_some()
        && (fast.price_refreshing
            || refresh_skip_reason(
                active_viewers,
                fast.price_state
                    .as_ref()
                    .and_then(|s| s.snapshot.as_ref())
                    .and_then(|snap| snapshot_age_seconds(snap, state.clock.now_unix())),
            )
            .is_some())
    {
        return;
    }
    let _ = state.inspect_price(false).await;
}

pub(crate) fn provider_refresh_timestamps(
    stored: Option<&StoredPriceState>,
    now_unix: i64,
) -> [Option<i64>; 4] {
    let Some(stored) = stored else {
        return [None; 4];
    };
    std::array::from_fn(|index| {
        let source = UpstreamSource::ALL[index];
        let health = stored
            .provider_health
            .iter()
            .find(|record| record.source == source.name())
            .map(|record| &record.last_attempt);
        match health {
            Some(LastAttempt::Success { .. }) => stored
                .snapshot
                .as_ref()
                .and_then(|snapshot| {
                    snapshot
                        .sources
                        .iter()
                        .filter(|quote| {
                            quote.source == source.name() && is_valid_price(quote.price_usd)
                        })
                        .filter_map(|quote| quote.last_success_at_unix)
                        .max()
                })
                .filter(|&obs| obs <= now_unix),
            Some(LastAttempt::Failure {
                attempted_at_unix, ..
            }) => Some(*attempted_at_unix).filter(|&ts| ts <= now_unix),
            Some(LastAttempt::Unknown) | None => None,
        }
    })
}

fn effective_attempt_unix(stored: Option<i64>, local: Option<i64>, now_unix: i64) -> Option<i64> {
    let stored = stored.filter(|&ts| ts <= now_unix);
    let local = local.filter(|&ts| ts <= now_unix);
    match (stored, local) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

pub(crate) fn snapshot_age_seconds(snapshot: &SnapshotRecord, now: i64) -> Option<i64> {
    // Future timestamps have unknown age; they must not suppress refresh forever
    // after the system clock moves backward or a database is copied from elsewhere.
    now.checked_sub(snapshot.fetched_at_unix)
        .filter(|age| *age >= 0)
}

pub(crate) fn refresh_skip_reason(
    active_viewers: usize,
    snapshot_age: Option<i64>,
) -> Option<String> {
    if active_viewers == 0 {
        return Some(
            "Refresh skipped: no active viewers are currently tracked. Open the dashboard tab to resume updates."
                .to_string(),
        );
    }

    if let Some(age) = snapshot_age
        && age < REFRESH_INTERVAL_SECONDS
    {
        return Some(format!(
            "Refresh skipped: latest snapshot is {age}s old; minimum refresh interval is {REFRESH_INTERVAL_SECONDS}s."
        ));
    }

    None
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct RefreshRollback {
    next_source: usize,
    last_attempt: Option<Instant>,
    next_eligible: [Option<Instant>; 4],
}

#[derive(Default)]
pub(crate) struct RefreshCoordinator {
    next_source: usize,
    last_attempt: Option<Instant>,
    remote_lease_until: Option<Instant>,
    next_eligible: [Option<Instant>; 4],
    local_last_attempt_unix: [Option<i64>; 4],
    consecutive_failures: [u32; 4],
    completed_generation: u64,
}

#[derive(Debug)]
pub(crate) struct RefreshPlan {
    pub(crate) sources: Vec<UpstreamSource>,
    pub(crate) generation: Option<u64>,
    pub(crate) rollback: RefreshRollback,
}

impl RefreshCoordinator {
    // Called only after inspecting stored data and rechecking presence. Record
    // attempts before I/O so cancellation and storage failures retain the gate.
    pub(crate) fn begin(
        &mut self,
        now: Instant,
        now_unix: i64,
        requested_generation: u64,
        stored_attempts: [Option<i64>; 4],
    ) -> Result<RefreshPlan, &'static str> {
        if self.remote_lease_until.is_some_and(|until| now < until) {
            return Err("Refresh skipped: another replica holds the active refresh lease.");
        }

        let interval = Duration::from_secs(REFRESH_INTERVAL_SECONDS as u64);
        if self
            .last_attempt
            .is_some_and(|last| now.saturating_duration_since(last) < interval)
        {
            return Err(
                "Refresh skipped: minimum interval since the last attempt has not elapsed.",
            );
        }

        let full_refresh = requested_generation != self.completed_generation;
        let sources = if full_refresh {
            UpstreamSource::ALL
                .into_iter()
                .filter(|source| {
                    self.next_eligible[source.index()].is_none_or(|eligible| now >= eligible)
                })
                .collect()
        } else {
            // Across stateless replicas sharing rqlite, choose the least-recently-refreshed
            // eligible provider so pods do not duplicate each other's local round-robin cursor;
            // fall back to local rotation order on ties.
            (0..UpstreamSource::ALL.len())
                .map(|offset| (self.next_source + offset) % UpstreamSource::ALL.len())
                .filter(|&index| self.next_eligible[index].is_none_or(|eligible| now >= eligible))
                .min_by_key(|&index| {
                    effective_attempt_unix(
                        stored_attempts[index],
                        self.local_last_attempt_unix[index],
                        now_unix,
                    )
                })
                .map(|index| vec![UpstreamSource::ALL[index]])
                .unwrap_or_default()
        };
        if sources.is_empty() {
            return Err("Refresh skipped: all providers are waiting before another attempt.");
        }

        let rollback = RefreshRollback {
            next_source: self.next_source,
            last_attempt: self.last_attempt,
            next_eligible: self.next_eligible,
        };
        self.remote_lease_until = None;
        self.last_attempt = Some(now);
        for source in &sources {
            let index = source.index();
            self.next_eligible[index] = Some(now + interval);
            self.next_source = (index + 1) % UpstreamSource::ALL.len();
        }
        Ok(RefreshPlan {
            sources,
            generation: full_refresh.then_some(requested_generation),
            rollback,
        })
    }

    pub(crate) fn lease_failed(&mut self, plan: &RefreshPlan) {
        // Keep the ten-second attempt gate, but no provider was actually called.
        self.next_source = plan.rollback.next_source;
        self.next_eligible = plan.rollback.next_eligible;
    }

    pub(crate) fn release_leased_out(
        &mut self,
        plan: &RefreshPlan,
        now: Instant,
        now_unix: i64,
        lease_until_unix: i64,
    ) {
        self.next_source = plan.rollback.next_source;
        self.last_attempt = plan.rollback.last_attempt;
        self.next_eligible = plan.rollback.next_eligible;
        let remaining_secs = lease_until_unix
            .saturating_sub(now_unix)
            .clamp(1, REFRESH_INTERVAL_SECONDS) as u64;
        self.remote_lease_until = Some(now + Duration::from_secs(remaining_secs));
    }

    pub(crate) fn complete(
        &mut self,
        plan: &RefreshPlan,
        failures: &[ProviderError],
        now: Instant,
        now_unix: i64,
    ) {
        for source in &plan.sources {
            let index = source.index();
            self.local_last_attempt_unix[index] = Some(now_unix);
            if let Some(error) = failures.iter().find(|error| error.provider == *source) {
                let count = self.consecutive_failures[index].saturating_add(1).min(6);
                self.consecutive_failures[index] = count;
                let backoff = Duration::from_secs((10_u64 << (count - 1)).min(300));
                let retry_delay = match &error.kind {
                    ProviderErrorKind::Http {
                        retry_after: Some(RetryAfter::Delay(delay)),
                        ..
                    } => Some(*delay),
                    ProviderErrorKind::Http {
                        retry_after: Some(RetryAfter::At(time)),
                        ..
                    } => time.duration_since(UNIX_EPOCH).ok().and_then(|time| {
                        let seconds = (i128::from(time.as_secs()) - i128::from(now_unix)).max(0);
                        u64::try_from(seconds).ok().map(Duration::from_secs)
                    }),
                    _ => None,
                };
                self.next_eligible[index] = Some(
                    retry_delay
                        .and_then(|delay| now.checked_add(delay.max(backoff)))
                        .unwrap_or(now + backoff),
                );
            } else {
                self.consecutive_failures[index] = 0;
            }
        }
        if let Some(generation) = plan.generation {
            self.completed_generation = generation;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http_failure(retry_after: Option<RetryAfter>) -> ProviderError {
        ProviderError {
            provider: UpstreamSource::CoinGecko,
            kind: ProviderErrorKind::Http {
                status: reqwest::StatusCode::TOO_MANY_REQUESTS,
                retry_after,
            },
        }
    }

    #[test]
    fn repeated_failures_back_off_to_cap_and_recovery_resets_delay() {
        let mut coordinator = RefreshCoordinator::default();
        let mut now = Instant::now();
        for (attempt, seconds) in [10, 20, 40, 80, 160, 300, 300].into_iter().enumerate() {
            let generation = attempt as u64 + 1;
            let plan = coordinator.begin(now, 0, generation, [None; 4]).unwrap();
            assert!(plan.sources.contains(&UpstreamSource::CoinGecko));
            coordinator.complete(&plan, &[http_failure(None)], now, 0);
            assert_eq!(
                coordinator.next_eligible[0],
                Some(now + Duration::from_secs(seconds))
            );
            now += Duration::from_secs(seconds);
        }
        let plan = coordinator.begin(now, 0, 8, [None; 4]).unwrap();
        coordinator.complete(&plan, &[], now, 0);
        now += Duration::from_secs(10);
        let plan = coordinator.begin(now, 0, 9, [None; 4]).unwrap();
        coordinator.complete(&plan, &[http_failure(None)], now, 0);
        assert_eq!(
            coordinator.next_eligible[0],
            Some(now + Duration::from_secs(10))
        );
    }

    #[test]
    fn retry_hints_extend_backoff_and_ignore_unrepresentable_deadlines() {
        for (hint, seconds) in [
            (None, 10),
            (Some(RetryAfter::Delay(Duration::ZERO)), 10),
            (Some(RetryAfter::Delay(Duration::from_secs(600))), 600),
            (
                Some(RetryAfter::At(UNIX_EPOCH + Duration::from_secs(1600))),
                600,
            ),
            (
                Some(RetryAfter::At(UNIX_EPOCH + Duration::from_secs(500))),
                10,
            ),
            (Some(RetryAfter::Delay(Duration::MAX)), 10),
        ] {
            let mut coordinator = RefreshCoordinator::default();
            let now = Instant::now();
            let plan = coordinator.begin(now, 1000, 1, [None; 4]).unwrap();
            coordinator.complete(&plan, &[http_failure(hint)], now, 1000);
            assert_eq!(
                coordinator.next_eligible[0],
                Some(now + Duration::from_secs(seconds))
            );
        }
    }

    #[test]
    fn cooling_provider_is_skipped_until_exact_deadline() {
        let mut coordinator = RefreshCoordinator::default();
        let start = Instant::now();
        let plan = coordinator.begin(start, 0, 1, [None; 4]).unwrap();
        coordinator.complete(
            &plan,
            &[http_failure(Some(RetryAfter::Delay(Duration::from_secs(
                25,
            ))))],
            start,
            0,
        );
        let second = coordinator
            .begin(start + Duration::from_secs(10), 0, 1, [None; 4])
            .unwrap();
        assert_eq!(second.sources, vec![UpstreamSource::Coinbase]);
        coordinator.complete(&second, &[], start + Duration::from_secs(10), 0);

        let third = coordinator
            .begin(start + Duration::from_secs(24), 0, 2, [None; 4])
            .unwrap();
        assert_eq!(
            third.sources,
            vec![
                UpstreamSource::Coinbase,
                UpstreamSource::Kraken,
                UpstreamSource::Gemini
            ]
        );
        coordinator.complete(&third, &[], start + Duration::from_secs(24), 0);

        let fourth = coordinator
            .begin(start + Duration::from_secs(34), 0, 3, [None; 4])
            .unwrap();
        assert_eq!(fourth.sources, UpstreamSource::ALL);
    }

    #[test]
    fn attempts_rotate_without_requiring_a_successful_snapshot() {
        let mut coordinator = RefreshCoordinator::default();
        let mut now = Instant::now();
        let initial = coordinator.begin(now, 0, 1, [None; 4]).unwrap();
        assert_eq!(initial.sources, UpstreamSource::ALL);
        coordinator.complete(&initial, &[], now, 0);

        for expected in UpstreamSource::ALL {
            now += Duration::from_secs(10);
            let plan = coordinator.begin(now, 0, 1, [None; 4]).unwrap();
            assert_eq!(plan.sources, vec![expected]);
            coordinator.complete(
                &plan,
                &[ProviderError {
                    provider: expected,
                    kind: ProviderErrorKind::InvalidPayload {
                        reason: "test failure",
                        cause: None,
                    },
                }],
                now,
                0,
            );
        }
    }

    #[test]
    fn no_eligible_provider_does_not_consume_an_attempt_or_activation() {
        let mut coordinator = RefreshCoordinator::default();
        let start = Instant::now();
        let plan = coordinator.begin(start, 0, 1, [None; 4]).unwrap();
        let failures: Vec<_> = UpstreamSource::ALL
            .into_iter()
            .map(|provider| ProviderError {
                provider,
                kind: ProviderErrorKind::Http {
                    status: reqwest::StatusCode::TOO_MANY_REQUESTS,
                    retry_after: Some(RetryAfter::Delay(Duration::from_secs(30))),
                },
            })
            .collect();
        coordinator.complete(&plan, &failures, start, 0);

        assert!(
            coordinator
                .begin(start + Duration::from_secs(10), 0, 2, [None; 4])
                .unwrap_err()
                .contains("waiting")
        );
        let recovered = coordinator
            .begin(start + Duration::from_secs(30), 0, 2, [None; 4])
            .unwrap();
        assert_eq!(recovered.sources, UpstreamSource::ALL);
    }

    #[test]
    fn stalest_provider_is_selected_from_shared_timestamps_and_respects_failed_attempts() {
        use crate::models::{ErrorCategory, ProviderHealth, QuoteKind, SourceError, StoredQuote};

        let stored = StoredPriceState {
            snapshot: Some(SnapshotRecord {
                fetched_at_unix: 1030,
                sources: vec![
                    StoredQuote {
                        source: "CoinGecko".into(),
                        price_usd: 50_000.0,
                        last_success_at_unix: Some(1000),
                        quote_kind: QuoteKind::Aggregate,
                    },
                    StoredQuote {
                        source: "Coinbase".into(),
                        price_usd: 50_000.0,
                        last_success_at_unix: Some(1010),
                        quote_kind: QuoteKind::Spot,
                    },
                    StoredQuote {
                        source: "Kraken".into(),
                        price_usd: 50_000.0,
                        last_success_at_unix: Some(1030),
                        quote_kind: QuoteKind::LastTrade,
                    },
                    StoredQuote {
                        source: "Gemini".into(),
                        price_usd: 50_000.0,
                        last_success_at_unix: Some(1020),
                        quote_kind: QuoteKind::Bid,
                    },
                ],
                warnings: Vec::new(),
                refreshed_source: Some("Kraken".into()),
            }),
            provider_health: vec![
                // CoinGecko failed recently (at 1035), so its old retained quote (1000)
                // must not starve healthy Coinbase (1010).
                ProviderHealth {
                    source: "CoinGecko".into(),
                    last_attempt: LastAttempt::Failure {
                        attempted_at_unix: 1035,
                        error: SourceError {
                            category: ErrorCategory::Timeout,
                            message: "timeout".into(),
                            http_status: None,
                        },
                    },
                },
                ProviderHealth {
                    source: "Coinbase".into(),
                    last_attempt: LastAttempt::Success {
                        attempted_at_unix: 1010,
                    },
                },
                ProviderHealth {
                    source: "Kraken".into(),
                    last_attempt: LastAttempt::Success {
                        attempted_at_unix: 1030,
                    },
                },
                ProviderHealth {
                    source: "Gemini".into(),
                    last_attempt: LastAttempt::Success {
                        attempted_at_unix: 1020,
                    },
                },
            ],
        };
        let attempts = provider_refresh_timestamps(Some(&stored), 1040);
        assert_eq!(attempts, [Some(1035), Some(1010), Some(1030), Some(1020)]);

        let mut coordinator = RefreshCoordinator::default();
        let start = Instant::now();
        let initial = coordinator.begin(start, 1000, 1, [Some(1000); 4]).unwrap();
        coordinator.complete(&initial, &[], start, 1000);

        // Even though local next_source points at CoinGecko (0), Coinbase (1010) is oldest.
        let plan = coordinator
            .begin(start + Duration::from_secs(10), 1040, 1, attempts)
            .unwrap();
        assert_eq!(plan.sources, vec![UpstreamSource::Coinbase]);

        // Future or unknown timestamps are treated as needing refresh immediately.
        let with_future = [Some(1050), Some(1010), Some(1030), Some(1020)];
        let plan_future = coordinator
            .begin(start + Duration::from_secs(20), 1040, 1, with_future)
            .unwrap();
        assert_eq!(plan_future.sources, vec![UpstreamSource::CoinGecko]);
    }

    #[test]
    fn leased_out_refresh_restores_coordinator_state_and_tracks_remote_lease() {
        let mut coordinator = RefreshCoordinator::default();
        let start = Instant::now();
        let initial = coordinator.begin(start, 1000, 1, [None; 4]).unwrap();
        coordinator.complete(&initial, &[], start, 1000);

        // Attempt at +10s loses the Raft lease, which expires in 3 seconds (at unix 1013).
        let t10 = start + Duration::from_secs(10);
        let lost = coordinator.begin(t10, 1010, 1, [Some(1000); 4]).unwrap();
        assert_eq!(lost.sources, vec![UpstreamSource::CoinGecko]);
        coordinator.release_leased_out(&lost, t10, 1010, 1013);

        // Blocked while the peer holds the lease, without hammering rqlite.
        assert!(
            coordinator
                .begin(start + Duration::from_secs(12), 1012, 1, [Some(1000); 4])
                .unwrap_err()
                .contains("lease")
        );

        // Immediately eligible at +13s (when the peer lease expires) without skipping CoinGecko
        // or waiting a full 10s local attempt interval from +10s.
        let recovered = coordinator
            .begin(start + Duration::from_secs(13), 1013, 1, [Some(1000); 4])
            .unwrap();
        assert_eq!(recovered.sources, vec![UpstreamSource::CoinGecko]);
    }

    #[test]
    fn refresh_is_skipped_when_snapshot_is_too_recent() {
        assert!(refresh_skip_reason(1, Some(0)).unwrap().contains("0s old"));
        assert!(refresh_skip_reason(1, Some(9)).unwrap().contains("9s old"));
        assert!(refresh_skip_reason(1, Some(10)).is_none());
        assert!(refresh_skip_reason(1, None).is_none());
        assert!(
            refresh_skip_reason(0, Some(100))
                .unwrap()
                .contains("no active viewers")
        );
    }

    #[tokio::test]
    async fn tracker_background_drain_uses_the_existing_shutdown_deadline() {
        let mut app = crate::test_support::TestApp::new().await;
        app.configure(crate::config::RuntimeConfig {
            shutdown_seconds: 1,
            background_refresh: false,
            ..Default::default()
        });
        let _hold = app
            .upstreams
            .provider(UpstreamSource::CoinGecko)
            .hold_responses();
        app.presence(true).await;
        let _ = app.price().await;
        app.upstreams
            .provider(UpstreamSource::CoinGecko)
            .wait_for_request()
            .await;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(crate::lifecycle::serve_tracker_until(
            listener,
            app.state.clone(),
            async {
                let _ = stop_rx.await;
            },
        ));
        let started = tokio::time::Instant::now();
        stop_tx.send(()).unwrap();
        let err = server.await.unwrap().unwrap_err();
        assert!(err.contains("deadline"));
        assert!(started.elapsed() < Duration::from_millis(1800));
    }
}

use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::Query,
    http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header},
    response::IntoResponse,
    routing::{get, post},
};
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::Semaphore, task::JoinHandle, time::timeout};
use tower::ServiceExt;

use crate::{
    config::{UpstreamEndpoints, rqlite_client_builder, upstream_client_builder},
    handlers::router,
    pricing::UpstreamSource,
    rqlite::{
        RqliteStore, SQL_CREATE_NEWS_CACHE, SQL_CREATE_POD_PRESENCE, SQL_CREATE_PROVIDER_HEALTH,
        SQL_CREATE_REFRESH_LEASES, SQL_CREATE_SCHEMA_META, SQL_CREATE_SNAPSHOT_META,
        SQL_CREATE_SOURCE_QUOTES, SQL_PRUNE_POD_PRESENCE, SQL_PURGE_INVALID_QUOTES,
        SQL_SEED_PROVIDER_HEALTH, SQL_SELECT_LEASE, SQL_SELECT_NEWS_CACHE,
        SQL_SELECT_PROVIDER_HEALTH, SQL_SELECT_SCHEMA_VERSION, SQL_SELECT_SNAPSHOT_META,
        SQL_SELECT_SOURCE_QUOTES, SQL_SUM_OTHER_POD_PRESENCE, SQL_UPSERT_LEASE,
        SQL_UPSERT_NEWS_CACHE, SQL_UPSERT_POD_PRESENCE, SQL_UPSERT_PROVIDER_HEALTH,
        SQL_UPSERT_SCHEMA_VERSION, SQL_UPSERT_SNAPSHOT_META, SQL_UPSERT_SOURCE_QUOTE,
    },
    state::AppState,
    util::Clock,
};

pub(crate) const TEST_NOW: i64 = 1_700_000_000;

pub(crate) struct ManualClock {
    unix: AtomicI64,
    monotonic: Mutex<Instant>,
}

impl ManualClock {
    pub(crate) fn advance(&self, duration: Duration) {
        self.unix.fetch_add(
            i64::try_from(duration.as_secs()).expect("test clock advance fits in i64"),
            Ordering::SeqCst,
        );
        self.advance_monotonic(duration);
    }

    pub(crate) fn advance_monotonic(&self, duration: Duration) {
        *self.monotonic.lock().unwrap() += duration;
    }

    pub(crate) fn set_unix(&self, now: i64) {
        self.unix.store(now, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_monotonic(&self) -> Instant {
        *self.monotonic.lock().unwrap()
    }

    fn now_unix(&self) -> i64 {
        self.unix.load(Ordering::SeqCst)
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct MockSnapshotMeta {
    pub(crate) fetched_at_unix: i64,
    pub(crate) warnings_json: String,
    pub(crate) refreshed_source: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct MockQuoteRow {
    pub(crate) price_usd: f64,
    pub(crate) last_success_at_unix: Option<i64>,
    pub(crate) quote_kind: String,
}

#[derive(Clone, Debug)]
pub(crate) struct MockHealthRow {
    pub(crate) attempt_outcome: String,
    pub(crate) attempted_at_unix: Option<i64>,
    pub(crate) error_category: Option<String>,
    pub(crate) error_message: Option<String>,
    pub(crate) http_status: Option<u16>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct MockRqliteData {
    pub(crate) schema_version: Option<i64>,
    pub(crate) snapshot_meta: Option<MockSnapshotMeta>,
    pub(crate) source_quotes: BTreeMap<String, MockQuoteRow>,
    pub(crate) provider_health: BTreeMap<String, MockHealthRow>,
    pub(crate) news_cache: Option<(String, i64, i64)>,
    pub(crate) refresh_leases: BTreeMap<String, (String, i64, i64)>,
    pub(crate) presence_upserts: usize,
    pub(crate) pod_presence: BTreeMap<String, (i64, i64)>,
}

impl PartialEq for MockQuoteRow {
    fn eq(&self, other: &Self) -> bool {
        self.price_usd.to_bits() == other.price_usd.to_bits()
            && self.last_success_at_unix == other.last_success_at_unix
            && self.quote_kind == other.quote_kind
    }
}

impl PartialEq for MockHealthRow {
    fn eq(&self, other: &Self) -> bool {
        self.attempt_outcome == other.attempt_outcome
            && self.attempted_at_unix == other.attempted_at_unix
            && self.error_category == other.error_category
            && self.error_message == other.error_message
            && self.http_status == other.http_status
    }
}

impl PartialEq for MockSnapshotMeta {
    fn eq(&self, other: &Self) -> bool {
        self.fetched_at_unix == other.fetched_at_unix
            && self.warnings_json == other.warnings_json
            && self.refreshed_source == other.refreshed_source
    }
}

struct MockFaults {
    available: AtomicBool,
    quorum_lost: AtomicBool,
    fail_data_writes: Mutex<Option<String>>,
    fail_health_source: Mutex<Option<(String, String)>>,
    read_gate: Mutex<Option<Arc<Semaphore>>>,
}

impl Default for MockFaults {
    fn default() -> Self {
        Self {
            available: AtomicBool::new(true),
            quorum_lost: AtomicBool::new(false),
            fail_data_writes: Mutex::new(None),
            fail_health_source: Mutex::new(None),
            read_gate: Mutex::new(None),
        }
    }
}

pub(crate) struct MockRqlite {
    data: Arc<Mutex<MockRqliteData>>,
    faults: Arc<MockFaults>,
    base_url: String,
    server: JoinHandle<()>,
}

impl MockRqlite {
    pub(crate) async fn start() -> Self {
        let data = Arc::new(Mutex::new(MockRqliteData::default()));
        let faults = Arc::new(MockFaults::default());
        let handler_data = data.clone();
        let handler_faults = faults.clone();
        let app = Router::new().route(
            "/db/request",
            post(
                move |Query(params): Query<HashMap<String, String>>,
                      Json(statements): Json<Vec<Vec<Value>>>| {
                    let data = handler_data.clone();
                    let faults = handler_faults.clone();
                    async move { handle_mock_rqlite(data, faults, params, statements).await }
                },
            ),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            data,
            faults,
            base_url,
            server,
        }
    }

    pub(crate) fn url(&self) -> String {
        self.base_url.clone()
    }

    pub(crate) fn set_available(&self, available: bool) {
        self.faults.available.store(available, Ordering::SeqCst);
    }

    pub(crate) fn set_quorum_lost(&self, lost: bool) {
        self.faults.quorum_lost.store(lost, Ordering::SeqCst);
    }

    pub(crate) fn set_fail_data_writes(&self, error: Option<&str>) {
        *self.faults.fail_data_writes.lock().unwrap() = error.map(ToString::to_string);
    }

    pub(crate) fn set_fail_health_source(&self, fault: Option<(&str, &str)>) {
        *self.faults.fail_health_source.lock().unwrap() =
            fault.map(|(src, msg)| (src.to_string(), msg.to_string()));
    }

    pub(crate) fn hold_reads(&self) -> Arc<Semaphore> {
        let gate = Arc::new(Semaphore::new(0));
        *self.faults.read_gate.lock().unwrap() = Some(gate.clone());
        gate
    }

    pub(crate) fn clear_read_hold(&self) {
        *self.faults.read_gate.lock().unwrap() = None;
    }

    pub(crate) fn mutate_data(&self, f: impl FnOnce(&mut MockRqliteData)) {
        let mut guard = self.data.lock().unwrap();
        f(&mut guard);
    }

    pub(crate) fn snapshot_data(&self) -> MockRqliteData {
        self.data.lock().unwrap().clone()
    }
}

impl Drop for MockRqlite {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn handle_mock_rqlite(
    data: Arc<Mutex<MockRqliteData>>,
    faults: Arc<MockFaults>,
    params: HashMap<String, String>,
    statements: Vec<Vec<Value>>,
) -> impl IntoResponse {
    if !faults.available.load(Ordering::SeqCst) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "rqlite node unavailable"})),
        );
    }
    let is_tx = params.contains_key("transaction");
    let level = params.get("level").map(String::as_str).unwrap_or("weak");
    if faults.quorum_lost.load(Ordering::SeqCst) && (is_tx || level != "none") {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "leader not found"})),
        );
    }
    if !is_tx {
        let gate = faults.read_gate.lock().unwrap().clone();
        if let Some(gate) = gate {
            let _ = gate.acquire().await.unwrap();
        }
    }

    let fail_data_writes = faults.fail_data_writes.lock().unwrap().clone();
    let fail_health_source = faults.fail_health_source.lock().unwrap().clone();

    let mut guard = data.lock().unwrap();
    let mut working = guard.clone();
    let mut results = Vec::with_capacity(statements.len());
    let mut aborted = false;

    for stmt in &statements {
        let Some(sql) = stmt.first().and_then(Value::as_str) else {
            results.push(json!({"error": "missing SQL string"}));
            aborted = true;
            break;
        };
        let args = &stmt[1..];
        match execute_mock_sql(
            &mut working,
            sql,
            args,
            fail_data_writes.as_deref(),
            fail_health_source.as_ref(),
        ) {
            Ok(rows) => results.push(json!({"rows": rows})),
            Err(err) => {
                results.push(json!({"error": err}));
                if is_tx {
                    aborted = true;
                    break;
                }
            }
        }
    }

    if !aborted {
        *guard = working;
    }
    (StatusCode::OK, Json(json!({"results": results})))
}

fn validate_health_constraints(row: &MockHealthRow) -> Result<(), String> {
    if !row.price_ok_dummy() {
        return Err("invalid health constraint".into());
    }
    match row.attempt_outcome.as_str() {
        "unknown" => {
            if row.attempted_at_unix.is_none()
                && row.error_category.is_none()
                && row.error_message.is_none()
                && row.http_status.is_none()
            {
                Ok(())
            } else {
                Err("CHECK constraint failed: unknown provider_health fields".into())
            }
        }
        "success" => {
            if row.attempted_at_unix.is_some()
                && row.error_category.is_none()
                && row.error_message.is_none()
                && row.http_status.is_none()
            {
                Ok(())
            } else {
                Err("CHECK constraint failed: success provider_health fields".into())
            }
        }
        "failure" => {
            let valid_cat = matches!(
                row.error_category.as_deref(),
                Some("timeout" | "transport" | "http" | "invalid_payload" | "invalid_price")
            );
            let valid_status = match (row.error_category.as_deref(), row.http_status) {
                (Some("http"), Some(code)) => (100..=599).contains(&code),
                (Some(cat), None) if cat != "http" => true,
                _ => false,
            };
            if row.attempted_at_unix.is_some()
                && row.error_message.is_some()
                && valid_cat
                && valid_status
            {
                Ok(())
            } else {
                Err("CHECK constraint failed: failure provider_health fields".into())
            }
        }
        _ => Err("CHECK constraint failed: attempt_outcome".into()),
    }
}

impl MockHealthRow {
    fn price_ok_dummy(&self) -> bool {
        true
    }
}

fn execute_mock_sql(
    db: &mut MockRqliteData,
    sql: &str,
    args: &[Value],
    fail_data_writes: Option<&str>,
    fail_health_source: Option<&(String, String)>,
) -> Result<Option<Vec<Value>>, String> {
    if sql == SQL_CREATE_SCHEMA_META
        || sql == SQL_CREATE_SNAPSHOT_META
        || sql == SQL_CREATE_SOURCE_QUOTES
        || sql == SQL_CREATE_PROVIDER_HEALTH
        || sql == SQL_CREATE_NEWS_CACHE
        || sql == SQL_CREATE_REFRESH_LEASES
        || sql == SQL_CREATE_POD_PRESENCE
    {
        return Ok(None);
    }
    if sql == SQL_SELECT_SCHEMA_VERSION {
        let rows = db
            .schema_version
            .into_iter()
            .map(|v| json!({"int_value": v}))
            .collect();
        return Ok(Some(rows));
    }
    if sql == SQL_UPSERT_SCHEMA_VERSION {
        if let Some(err) = fail_data_writes {
            return Err(err.to_string());
        }
        db.schema_version = Some(args[0].as_i64().ok_or("bad schema_version")?);
        return Ok(None);
    }
    if sql == SQL_SEED_PROVIDER_HEALTH {
        if let Some(err) = fail_data_writes {
            return Err(err.to_string());
        }
        let source = args[0].as_str().ok_or("bad source")?.to_string();
        db.provider_health.entry(source).or_insert(MockHealthRow {
            attempt_outcome: "unknown".into(),
            attempted_at_unix: None,
            error_category: None,
            error_message: None,
            http_status: None,
        });
        return Ok(None);
    }
    if sql == SQL_PURGE_INVALID_QUOTES {
        if let Some(err) = fail_data_writes {
            return Err(err.to_string());
        }
        db.source_quotes
            .retain(|_, q| q.price_usd.is_finite() && q.price_usd > 0.0);
        return Ok(None);
    }
    if sql == SQL_UPSERT_SOURCE_QUOTE {
        if let Some(err) = fail_data_writes {
            return Err(err.to_string());
        }
        let source = args[0].as_str().ok_or("bad source")?.to_string();
        let price_usd = args[1]
            .as_f64()
            .filter(|v| v.is_finite() && *v > 0.0)
            .ok_or("CHECK constraint failed: price_usd > 0.0")?;
        let last_success_at_unix = args[2].as_i64();
        let quote_kind = args[3].as_str().ok_or("bad quote_kind")?.to_string();
        if !matches!(
            quote_kind.as_str(),
            "aggregate" | "spot" | "last_trade" | "bid" | "unknown"
        ) {
            return Err("CHECK constraint failed: quote_kind".into());
        }
        let allow_overwrite = match db.source_quotes.get(&source) {
            None => true,
            Some(existing) => {
                existing.last_success_at_unix.is_none()
                    || matches!(
                        (last_success_at_unix, existing.last_success_at_unix),
                        (Some(new_ts), Some(old_ts)) if new_ts >= old_ts
                    )
            }
        };
        if allow_overwrite {
            db.source_quotes.insert(
                source,
                MockQuoteRow {
                    price_usd,
                    last_success_at_unix,
                    quote_kind,
                },
            );
        }
        return Ok(None);
    }
    if sql == SQL_UPSERT_PROVIDER_HEALTH {
        let source = args[0].as_str().ok_or("bad source")?.to_string();
        if let Some((target_src, err_msg)) = fail_health_source
            && &source == target_src
        {
            return Err(err_msg.clone());
        }
        if let Some(err) = fail_data_writes {
            return Err(err.to_string());
        }
        let row = MockHealthRow {
            attempt_outcome: args[1].as_str().ok_or("bad outcome")?.to_string(),
            attempted_at_unix: args[2].as_i64(),
            error_category: args[3].as_str().map(ToString::to_string),
            error_message: args[4].as_str().map(ToString::to_string),
            http_status: args[5]
                .as_u64()
                .map(|code| u16::try_from(code).unwrap_or(u16::MAX)),
        };
        validate_health_constraints(&row)?;
        db.provider_health.insert(source, row);
        return Ok(None);
    }
    if sql == SQL_UPSERT_SNAPSHOT_META {
        if let Some(err) = fail_data_writes {
            return Err(err.to_string());
        }
        db.snapshot_meta = Some(MockSnapshotMeta {
            fetched_at_unix: args[0].as_i64().ok_or("bad fetched_at_unix")?,
            warnings_json: args[1].as_str().ok_or("bad warnings_json")?.to_string(),
            refreshed_source: args[2].as_str().map(ToString::to_string),
        });
        return Ok(None);
    }
    if sql == SQL_SELECT_SNAPSHOT_META {
        let rows = db
            .snapshot_meta
            .iter()
            .map(|m| {
                json!({
                    "fetched_at_unix": m.fetched_at_unix,
                    "warnings_json": m.warnings_json,
                    "refreshed_source": m.refreshed_source,
                })
            })
            .collect();
        return Ok(Some(rows));
    }
    if sql == SQL_SELECT_SOURCE_QUOTES {
        let rows = db
            .source_quotes
            .iter()
            .map(|(source, q)| {
                json!({
                    "source": source,
                    "price_usd": q.price_usd,
                    "last_success_at_unix": q.last_success_at_unix,
                    "quote_kind": q.quote_kind,
                })
            })
            .collect();
        return Ok(Some(rows));
    }
    if sql == SQL_SELECT_PROVIDER_HEALTH {
        let rows = db
            .provider_health
            .iter()
            .map(|(source, h)| {
                json!({
                    "source": source,
                    "attempt_outcome": h.attempt_outcome,
                    "attempted_at_unix": h.attempted_at_unix,
                    "error_category": h.error_category,
                    "error_message": h.error_message,
                    "http_status": h.http_status,
                })
            })
            .collect();
        return Ok(Some(rows));
    }
    if sql == SQL_UPSERT_NEWS_CACHE {
        if let Some(err) = fail_data_writes {
            return Err(err.to_string());
        }
        let items_json = args[0].as_str().ok_or("bad items_json")?.to_string();
        let checked_at = args[1].as_i64().ok_or("bad checked_at")?;
        let stale = args[2].as_i64().ok_or("bad stale")?;
        db.news_cache = Some((items_json, checked_at, stale));
        return Ok(None);
    }
    if sql == SQL_SELECT_NEWS_CACHE {
        let rows = db
            .news_cache
            .iter()
            .map(|(items_json, checked_at_unix, stale)| {
                json!({
                    "items_json": items_json,
                    "checked_at_unix": checked_at_unix,
                    "stale": stale,
                })
            })
            .collect();
        return Ok(Some(rows));
    }
    if sql == SQL_UPSERT_LEASE {
        // Isolate post-acquisition storage faults. Quorum loss still fails the entire transaction.
        let resource = args[0].as_str().ok_or("bad resource")?.to_string();
        let holder = args[1].as_str().ok_or("bad holder")?.to_string();
        let lease_until = args[2].as_i64().ok_or("bad lease_until")?;
        let now_unix = args[3].as_i64().ok_or("bad now_unix")?;
        match db.refresh_leases.get(&resource).cloned() {
            None => {
                db.refresh_leases.insert(resource, (holder, lease_until, 1));
            }
            Some((cur_holder, cur_until, token)) => {
                if cur_until <= now_unix || cur_holder == holder {
                    db.refresh_leases
                        .insert(resource, (holder, lease_until, token + 1));
                }
            }
        }
        return Ok(None);
    }
    if sql == SQL_SELECT_LEASE {
        let resource = args[0].as_str().ok_or("bad resource")?;
        let rows = db
            .refresh_leases
            .get(resource)
            .into_iter()
            .map(|(holder_id, lease_until_unix, fencing_token)| {
                json!({
                    "holder_id": holder_id,
                    "lease_until_unix": lease_until_unix,
                    "fencing_token": fencing_token
                })
            })
            .collect();
        return Ok(Some(rows));
    }
    if sql == SQL_PRUNE_POD_PRESENCE {
        if let Some(err) = fail_data_writes {
            return Err(err.to_string());
        }
        let now_unix = args[0].as_i64().ok_or("bad now_unix")?;
        db.pod_presence.retain(|_, (_, until)| *until > now_unix);
        return Ok(None);
    }
    if sql == SQL_UPSERT_POD_PRESENCE {
        if let Some(err) = fail_data_writes {
            return Err(err.to_string());
        }
        let pod_id = args[0].as_str().ok_or("bad pod_id")?.to_string();
        let count = args[1].as_i64().ok_or("bad active_viewers")?;
        let until = args[2].as_i64().ok_or("bad lease_until")?;
        db.presence_upserts += 1;
        if std::env::var_os("BTC_LOAD_DIRECTORY").is_some() {
            eprintln!("presence-upsert");
        }
        db.pod_presence.insert(pod_id, (count, until));
        return Ok(None);
    }
    if sql == SQL_SUM_OTHER_POD_PRESENCE {
        let pod_id = args[0].as_str().ok_or("bad pod_id")?;
        let now_unix = args[1].as_i64().ok_or("bad now_unix")?;
        let sum: i64 = db
            .pod_presence
            .iter()
            .filter(|(id, (_, until))| id.as_str() != pod_id && *until > now_unix)
            .map(|(_, (count, _))| *count)
            .sum();
        return Ok(Some(vec![json!({"total_viewers": sum})]));
    }
    Err(format!("unsupported mock rqlite SQL: {sql}"))
}

#[derive(Clone)]
pub(crate) struct FixtureResponse {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) body: String,
    gate: Option<Arc<Semaphore>>,
}

impl FixtureResponse {
    pub(crate) fn json(body: Value) -> Self {
        Self {
            status: StatusCode::OK,
            headers: HeaderMap::from_iter([(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            )]),
            body: body.to_string(),
            gate: None,
        }
    }
}

#[derive(Clone)]
pub(crate) struct MockProvider {
    response: Arc<Mutex<FixtureResponse>>,
    requests: Arc<AtomicUsize>,
    started: Arc<Semaphore>,
}

impl MockProvider {
    fn new(body: Value) -> Self {
        Self {
            response: Arc::new(Mutex::new(FixtureResponse::json(body))),
            requests: Arc::new(AtomicUsize::new(0)),
            started: Arc::new(Semaphore::new(0)),
        }
    }

    pub(crate) fn set_response(&self, response: FixtureResponse) {
        *self.response.lock().unwrap() = response;
    }

    pub(crate) fn request_count(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    pub(crate) fn hold_responses(&self) -> Arc<Semaphore> {
        let gate = Arc::new(Semaphore::new(0));
        self.response.lock().unwrap().gate = Some(gate.clone());
        gate
    }

    pub(crate) async fn wait_for_request(&self) {
        timeout(Duration::from_secs(5), self.started.acquire())
            .await
            .expect("mock provider received a request")
            .unwrap()
            .forget();
    }

    async fn respond(&self) -> impl IntoResponse {
        let response = self.response.lock().unwrap().clone();
        self.requests.fetch_add(1, Ordering::SeqCst);
        self.started.add_permits(1);
        if let Some(gate) = response.gate {
            gate.acquire().await.unwrap().forget();
        }
        (response.status, response.headers, response.body)
    }
}

pub(crate) struct MockUpstreams {
    providers: [MockProvider; 4],
    base_url: String,
    server: JoinHandle<()>,
}

impl MockUpstreams {
    async fn start() -> Self {
        let providers = [
            MockProvider::new(json!({"bitcoin": {"usd": 100_000.0}})),
            MockProvider::new(json!({"data": {
                "base": "BTC", "currency": "USD", "amount": "100100.00"
            }})),
            MockProvider::new(json!({"error": [], "result": {
                "XXBTZUSD": {"c": ["100200.00", "1"]}
            }})),
            MockProvider::new(json!({"symbol": "BTCUSD", "bid": "100300.00"})),
        ];
        let mut app = Router::new();
        for (path, provider) in ["/coingecko", "/coinbase", "/kraken", "/gemini"]
            .into_iter()
            .zip(providers.iter().cloned())
        {
            app = app.route(
                path,
                get(move || {
                    let provider = provider.clone();
                    async move { provider.respond().await.into_response() }
                }),
            );
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            providers,
            base_url,
            server,
        }
    }

    pub(crate) fn provider(&self, source: UpstreamSource) -> &MockProvider {
        let index = match source {
            UpstreamSource::CoinGecko => 0,
            UpstreamSource::Coinbase => 1,
            UpstreamSource::Kraken => 2,
            UpstreamSource::Gemini => 3,
        };
        &self.providers[index]
    }

    pub(crate) fn request_counts(&self) -> [usize; 4] {
        std::array::from_fn(|index| self.providers[index].request_count())
    }

    pub(crate) fn endpoints(&self) -> UpstreamEndpoints {
        UpstreamEndpoints {
            coingecko: format!("{}/coingecko", self.base_url),
            coinbase: format!("{}/coinbase", self.base_url),
            kraken: format!("{}/kraken", self.base_url),
            gemini: format!("{}/gemini", self.base_url),
            news: format!("{}/news", self.base_url),
        }
    }
}

impl Drop for MockUpstreams {
    fn drop(&mut self) {
        self.server.abort();
    }
}

pub(crate) struct TestApp {
    pub(crate) state: AppState,
    pub(crate) clock: Arc<ManualClock>,
    pub(crate) upstreams: MockUpstreams,
    pub(crate) rqlite: MockRqlite,
    router: Router,
}

impl TestApp {
    pub(crate) async fn new() -> Self {
        Self::with_rqlite_seed(|_| {}).await
    }

    pub(crate) async fn with_rqlite_seed(seed: impl FnOnce(&mut MockRqliteData)) -> Self {
        let rqlite_mock = MockRqlite::start().await;
        let rqlite_client = rqlite_client_builder().build().unwrap();
        let store = RqliteStore::new(rqlite_client, rqlite_mock.url());
        store.init_schema().await.unwrap();
        rqlite_mock.mutate_data(seed);
        let upstreams = MockUpstreams::start().await;
        let clock = Arc::new(ManualClock {
            unix: AtomicI64::new(TEST_NOW),
            monotonic: Mutex::new(Instant::now()),
        });
        let client = upstream_client_builder()
            .https_only(false)
            .no_proxy()
            .build()
            .unwrap();
        let config = crate::config::RuntimeConfig {
            rqlite_url: rqlite_mock.url(),
            instance_id: "test-pod-a".to_string(),
            ..Default::default()
        };
        let state =
            AppState::with_dependencies(client, store, upstreams.endpoints(), clock.clone())
                .with_config(config);
        Self {
            router: router(state.clone()),
            state,
            clock,
            upstreams,
            rqlite: rqlite_mock,
        }
    }

    pub(crate) fn configure(&mut self, mut config: crate::config::RuntimeConfig) {
        if config.instance_id == "local" {
            config.instance_id = self.state.config.instance_id.clone();
        }
        config.rqlite_url = self.rqlite.url();
        self.state = self.state.clone().with_config(config);
        self.router = router(self.state.clone());
    }

    pub(crate) async fn presence(&self, active: bool) {
        self.presence_for("test-viewer", active).await;
    }

    pub(crate) async fn presence_for(&self, session_id: &str, active: bool) {
        let (status, _) = self
            .request(
                Method::POST,
                "/api/presence",
                Some(json!({"session_id": session_id, "active": active})),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
    }

    // Rebuild process-local state around the same rqlite cluster and fixture endpoints.
    pub(crate) async fn restart(&mut self) {
        self.state.rqlite.init_schema().await.unwrap();
        let config = self.state.config.clone();
        self.state = AppState::with_dependencies(
            self.state.client.clone(),
            self.state.rqlite.clone(),
            self.upstreams.endpoints(),
            self.clock.clone(),
        )
        .with_config(config);
        self.state.warm_price_cache().await.unwrap();
        self.router = router(self.state.clone());
    }

    pub(crate) async fn price(&self) -> (StatusCode, Value) {
        self.request(Method::GET, "/api/price", None).await
    }

    pub(crate) async fn wait_for_refresh(&self) {
        self.state
            .drain_until(tokio::time::Instant::now() + Duration::from_secs(10))
            .await
            .expect("background refresh completed");
    }

    pub(crate) async fn refresh_and_price(&self) -> (StatusCode, Value) {
        let response = self.price().await;
        if response.1["refreshing"] == true {
            self.wait_for_refresh().await;
            self.price().await
        } else {
            response
        }
    }

    pub(crate) async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                body.map_or_else(String::new, |body| body.to_string()),
            ))
            .unwrap();
        let response = timeout(
            Duration::from_secs(10),
            self.router.clone().oneshot(request),
        )
        .await
        .expect("test route completed")
        .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }
}

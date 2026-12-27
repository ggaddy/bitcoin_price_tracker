use std::sync::Arc;

use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    models::{
        ErrorCategory, LastAttempt, ProviderHealth, QuoteKind, SourceError, StoredQuote,
        is_valid_price,
    },
    news::{MAX_HEADLINES, NewsItem},
    pricing::UpstreamSource,
};

pub(crate) const SCHEMA_VERSION: i64 = 1;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SnapshotRecord {
    pub(crate) fetched_at_unix: i64,
    pub(crate) sources: Vec<StoredQuote>,
    pub(crate) warnings: Vec<String>,
    pub(crate) refreshed_source: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StoredPriceState {
    pub(crate) snapshot: Option<SnapshotRecord>,
    pub(crate) provider_health: Vec<ProviderHealth>,
}

impl Default for StoredPriceState {
    fn default() -> Self {
        Self {
            snapshot: None,
            provider_health: UpstreamSource::ALL
                .iter()
                .map(|source| ProviderHealth {
                    source: source.name().to_string(),
                    last_attempt: LastAttempt::Unknown,
                })
                .collect(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StoredNewsRecord {
    pub(crate) items: Vec<NewsItem>,
    pub(crate) checked_at_unix: i64,
    pub(crate) stale: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReadLevel {
    Weak,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LeaseAttempt {
    Acquired,
    HeldByOther { lease_until_unix: i64 },
}

#[derive(Clone)]
pub(crate) struct RqliteStore {
    client: Client,
    base_url: Arc<str>,
}

#[derive(Deserialize)]
struct RqliteEnvelope {
    results: Option<Vec<StatementResult>>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct StatementResult {
    error: Option<String>,
    #[serde(default)]
    rows: Option<Vec<Value>>,
}

#[derive(Deserialize)]
struct SchemaRow {
    int_value: i64,
}

#[derive(Deserialize)]
struct SnapshotMetaRow {
    fetched_at_unix: i64,
    warnings_json: String,
    refreshed_source: Option<String>,
}

#[derive(Deserialize)]
struct QuoteRow {
    source: String,
    price_usd: f64,
    last_success_at_unix: Option<i64>,
    quote_kind: String,
}

#[derive(Deserialize)]
struct HealthRow {
    source: String,
    attempt_outcome: String,
    attempted_at_unix: Option<i64>,
    error_category: Option<String>,
    error_message: Option<String>,
    http_status: Option<u16>,
}

#[derive(Deserialize)]
struct NewsRow {
    items_json: String,
    checked_at_unix: i64,
    stale: i64,
}

#[derive(Deserialize)]
struct LeaseRow {
    holder_id: String,
    lease_until_unix: i64,
    fencing_token: i64,
}

#[derive(Deserialize)]
struct PresenceSumRow {
    total_viewers: i64,
}

pub(crate) const SQL_CREATE_SCHEMA_META: &str = "CREATE TABLE IF NOT EXISTS schema_meta (key TEXT PRIMARY KEY NOT NULL, int_value INTEGER NOT NULL)";
pub(crate) const SQL_SELECT_SCHEMA_VERSION: &str =
    "SELECT int_value FROM schema_meta WHERE key = 'schema_version'";
pub(crate) const SQL_CREATE_SNAPSHOT_META: &str = "CREATE TABLE IF NOT EXISTS snapshot_meta (
    singleton_id INTEGER PRIMARY KEY CHECK (singleton_id = 1),
    fetched_at_unix INTEGER NOT NULL,
    warnings_json TEXT NOT NULL,
    refreshed_source TEXT
)";
pub(crate) const SQL_CREATE_SOURCE_QUOTES: &str = "CREATE TABLE IF NOT EXISTS source_quotes (
    source TEXT PRIMARY KEY NOT NULL,
    price_usd REAL NOT NULL CHECK (price_usd > 0.0),
    last_success_at_unix INTEGER,
    quote_kind TEXT NOT NULL CHECK (quote_kind IN ('aggregate', 'spot', 'last_trade', 'bid', 'unknown'))
)";
pub(crate) const SQL_CREATE_PROVIDER_HEALTH: &str = "CREATE TABLE IF NOT EXISTS provider_health (
    source TEXT PRIMARY KEY NOT NULL,
    attempt_outcome TEXT NOT NULL DEFAULT 'unknown' CHECK (attempt_outcome IN ('unknown', 'success', 'failure')),
    attempted_at_unix INTEGER,
    error_category TEXT CHECK (error_category IN ('timeout', 'transport', 'http', 'invalid_payload', 'invalid_price')),
    error_message TEXT,
    http_status INTEGER CHECK (http_status BETWEEN 100 AND 599),
    CHECK (
        (attempt_outcome = 'unknown' AND attempted_at_unix IS NULL
            AND error_category IS NULL AND error_message IS NULL AND http_status IS NULL)
        OR (attempt_outcome = 'success' AND attempted_at_unix IS NOT NULL
            AND error_category IS NULL AND error_message IS NULL AND http_status IS NULL)
        OR (attempt_outcome = 'failure' AND attempted_at_unix IS NOT NULL
            AND error_category IS NOT NULL AND error_message IS NOT NULL
            AND ((error_category = 'http' AND http_status IS NOT NULL)
                OR (error_category != 'http' AND http_status IS NULL)))
    )
)";
pub(crate) const SQL_CREATE_NEWS_CACHE: &str = "CREATE TABLE IF NOT EXISTS news_cache (
    singleton_id INTEGER PRIMARY KEY CHECK (singleton_id = 1),
    items_json TEXT NOT NULL,
    checked_at_unix INTEGER NOT NULL,
    stale INTEGER NOT NULL CHECK (stale IN (0, 1))
)";
pub(crate) const SQL_CREATE_REFRESH_LEASES: &str = "CREATE TABLE IF NOT EXISTS refresh_leases (
    resource TEXT PRIMARY KEY NOT NULL,
    holder_id TEXT NOT NULL,
    lease_until_unix INTEGER NOT NULL,
    fencing_token INTEGER NOT NULL
)";
pub(crate) const SQL_CREATE_POD_PRESENCE: &str = "CREATE TABLE IF NOT EXISTS pod_presence (
    pod_id TEXT PRIMARY KEY NOT NULL,
    active_viewers INTEGER NOT NULL CHECK (active_viewers >= 0),
    lease_until_unix INTEGER NOT NULL
)";
pub(crate) const SQL_SEED_PROVIDER_HEALTH: &str =
    "INSERT OR IGNORE INTO provider_health (source, attempt_outcome) VALUES (?1, 'unknown')";
pub(crate) const SQL_UPSERT_SCHEMA_VERSION: &str = "INSERT INTO schema_meta (key, int_value) VALUES ('schema_version', ?1) ON CONFLICT(key) DO UPDATE SET int_value = excluded.int_value";
pub(crate) const SQL_PURGE_INVALID_QUOTES: &str =
    "DELETE FROM source_quotes WHERE price_usd <= 0.0";
pub(crate) const SQL_UPSERT_SOURCE_QUOTE: &str =
    "INSERT INTO source_quotes (source, price_usd, last_success_at_unix, quote_kind)
    VALUES (?1, ?2, ?3, ?4)
    ON CONFLICT(source) DO UPDATE SET
        price_usd = excluded.price_usd,
        last_success_at_unix = excluded.last_success_at_unix,
        quote_kind = excluded.quote_kind
    WHERE source_quotes.last_success_at_unix IS NULL
       OR (excluded.last_success_at_unix IS NOT NULL
           AND excluded.last_success_at_unix >= source_quotes.last_success_at_unix)";
pub(crate) const SQL_UPSERT_PROVIDER_HEALTH: &str = "INSERT INTO provider_health (
        source, attempt_outcome, attempted_at_unix, error_category, error_message, http_status
    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
    ON CONFLICT(source) DO UPDATE SET
        attempt_outcome = excluded.attempt_outcome,
        attempted_at_unix = excluded.attempted_at_unix,
        error_category = excluded.error_category,
        error_message = excluded.error_message,
        http_status = excluded.http_status";
pub(crate) const SQL_UPSERT_SNAPSHOT_META: &str =
    "INSERT INTO snapshot_meta (singleton_id, fetched_at_unix, warnings_json, refreshed_source)
    VALUES (1, ?1, ?2, ?3)
    ON CONFLICT(singleton_id) DO UPDATE SET
        fetched_at_unix = excluded.fetched_at_unix,
        warnings_json = excluded.warnings_json,
        refreshed_source = excluded.refreshed_source";
pub(crate) const SQL_SELECT_SNAPSHOT_META: &str = "SELECT fetched_at_unix, warnings_json, refreshed_source FROM snapshot_meta WHERE singleton_id = 1";
pub(crate) const SQL_SELECT_SOURCE_QUOTES: &str =
    "SELECT source, price_usd, last_success_at_unix, quote_kind FROM source_quotes";
pub(crate) const SQL_SELECT_PROVIDER_HEALTH: &str = "SELECT source, attempt_outcome, attempted_at_unix, error_category, error_message, http_status FROM provider_health";
pub(crate) const SQL_UPSERT_NEWS_CACHE: &str =
    "INSERT INTO news_cache (singleton_id, items_json, checked_at_unix, stale)
    VALUES (1, ?1, ?2, ?3)
    ON CONFLICT(singleton_id) DO UPDATE SET
        items_json = excluded.items_json,
        checked_at_unix = excluded.checked_at_unix,
        stale = excluded.stale";
pub(crate) const SQL_SELECT_NEWS_CACHE: &str =
    "SELECT items_json, checked_at_unix, stale FROM news_cache WHERE singleton_id = 1";
pub(crate) const SQL_UPSERT_LEASE: &str =
    "INSERT INTO refresh_leases (resource, holder_id, lease_until_unix, fencing_token)
    VALUES (?1, ?2, ?3, 1)
    ON CONFLICT(resource) DO UPDATE SET
        holder_id = excluded.holder_id,
        lease_until_unix = excluded.lease_until_unix,
        fencing_token = refresh_leases.fencing_token + 1
    WHERE refresh_leases.lease_until_unix <= ?4
       OR refresh_leases.holder_id = excluded.holder_id";
pub(crate) const SQL_SELECT_LEASE: &str =
    "SELECT holder_id, lease_until_unix, fencing_token FROM refresh_leases WHERE resource = ?1";
pub(crate) const SQL_PRUNE_POD_PRESENCE: &str =
    "DELETE FROM pod_presence WHERE lease_until_unix <= ?1";
pub(crate) const SQL_UPSERT_POD_PRESENCE: &str =
    "INSERT INTO pod_presence (pod_id, active_viewers, lease_until_unix)
    VALUES (?1, ?2, ?3)
    ON CONFLICT(pod_id) DO UPDATE SET
        active_viewers = excluded.active_viewers,
        lease_until_unix = excluded.lease_until_unix";
pub(crate) const SQL_SUM_OTHER_POD_PRESENCE: &str = "SELECT COALESCE(SUM(active_viewers), 0) AS total_viewers FROM pod_presence WHERE pod_id != ?1 AND lease_until_unix > ?2";

const BATCH_RESPONSE_LIMIT: usize = 256 * 1024;
// 30 bounded headlines, including escaping in both items_json and its outer envelope.
const NEWS_RESPONSE_LIMIT: usize = 2 * 1024 * 1024;

async fn bounded_body(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>, String> {
    let status = response.status();
    if !status.is_success() {
        return Err(format!("rqlite HTTP {status}"));
    }
    let oversized = || "rqlite response exceeded size limit".to_string();
    if response
        .content_length()
        .is_some_and(|len| len > limit as u64)
    {
        return Err(oversized());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| format!("rqlite response read error: {}", error.without_url()))?
    {
        if chunk.len() > limit - bytes.len() {
            return Err(oversized());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

impl RqliteStore {
    pub(crate) fn new(client: Client, base_url: impl Into<String>) -> Self {
        let normalized = base_url.into().trim_end_matches('/').to_string();
        Self {
            client,
            base_url: Arc::from(normalized),
        }
    }

    async fn request_batch(
        &self,
        query_params: &str,
        statements: Vec<Vec<Value>>,
    ) -> Result<Vec<StatementResult>, String> {
        self.request_bounded(query_params, statements, BATCH_RESPONSE_LIMIT)
            .await
    }

    async fn request_bounded(
        &self,
        query_params: &str,
        statements: Vec<Vec<Value>>,
        limit: usize,
    ) -> Result<Vec<StatementResult>, String> {
        let url = format!("{}/db/request?{query_params}", self.base_url);
        let response = self
            .client
            .post(&url)
            .json(&statements)
            .send()
            .await
            .map_err(|error| format!("rqlite transport error: {}", error.without_url()))?;
        let bytes = bounded_body(response, limit).await?;
        let envelope: RqliteEnvelope = serde_json::from_slice(&bytes)
            .map_err(|error| format!("invalid rqlite JSON envelope: {error}"))?;
        if let Some(error) = envelope.error {
            return Err(format!("rqlite request failed: {error}"));
        }
        let results = envelope
            .results
            .ok_or_else(|| "rqlite response missing results array".to_string())?;
        if results.len() != statements.len() {
            return Err(format!(
                "rqlite returned {} statement results for {} statements",
                results.len(),
                statements.len()
            ));
        }
        for (index, item) in results.iter().enumerate() {
            if let Some(error) = &item.error {
                return Err(format!("rqlite statement {index} failed: {error}"));
            }
        }
        Ok(results)
    }

    pub(crate) async fn init_schema(&self) -> Result<(), String> {
        let probe = self
            .request_batch(
                "transaction&associative",
                vec![
                    vec![json!(SQL_CREATE_SCHEMA_META)],
                    vec![json!(SQL_SELECT_SCHEMA_VERSION)],
                ],
            )
            .await?;
        let existing_version = decode_rows::<SchemaRow>(&probe[1])?
            .into_iter()
            .next()
            .map(|row| row.int_value);
        if let Some(version) = existing_version
            && version != SCHEMA_VERSION
        {
            return Err(format!(
                "unsupported rqlite schema version {version}; supported version is {SCHEMA_VERSION}"
            ));
        }

        let mut ddl = vec![
            vec![json!(SQL_CREATE_SNAPSHOT_META)],
            vec![json!(SQL_CREATE_SOURCE_QUOTES)],
            vec![json!(SQL_CREATE_PROVIDER_HEALTH)],
            vec![json!(SQL_CREATE_NEWS_CACHE)],
            vec![json!(SQL_CREATE_REFRESH_LEASES)],
            vec![json!(SQL_CREATE_POD_PRESENCE)],
        ];
        for source in UpstreamSource::ALL {
            ddl.push(vec![json!(SQL_SEED_PROVIDER_HEALTH), json!(source.name())]);
        }
        ddl.push(vec![
            json!(SQL_UPSERT_SCHEMA_VERSION),
            json!(SCHEMA_VERSION),
        ]);
        self.request_batch("transaction&associative", ddl).await?;
        Ok(())
    }

    pub(crate) async fn check_ready(&self) -> Result<(), String> {
        let results = self
            .request_batch(
                "level=weak&associative",
                vec![vec![json!(SQL_SELECT_SCHEMA_VERSION)]],
            )
            .await?;
        let version = decode_rows::<SchemaRow>(&results[0])?
            .into_iter()
            .next()
            .map(|row| row.int_value)
            .ok_or_else(|| "rqlite schema_version is uninitialized".to_string())?;
        if version != SCHEMA_VERSION {
            return Err(format!("unexpected rqlite schema_version {version}"));
        }
        Ok(())
    }

    pub(crate) async fn load_price_state(&self) -> Result<StoredPriceState, String> {
        self.load_price_state_at(ReadLevel::Weak).await
    }

    pub(crate) async fn load_price_state_best_effort(
        &self,
    ) -> Result<(StoredPriceState, ReadLevel), String> {
        match self.load_price_state_at(ReadLevel::Weak).await {
            Ok(state) => Ok((state, ReadLevel::Weak)),
            Err(weak_error) => self
                .load_price_state_at(ReadLevel::None)
                .await
                .map(|state| (state, ReadLevel::None))
                .map_err(|_| weak_error),
        }
    }

    pub(crate) async fn load_price_state_at(
        &self,
        level: ReadLevel,
    ) -> Result<StoredPriceState, String> {
        let params = match level {
            ReadLevel::Weak => "level=weak&associative",
            ReadLevel::None => "level=none&associative",
        };
        let results = self
            .request_batch(
                params,
                vec![
                    vec![json!(SQL_SELECT_SNAPSHOT_META)],
                    vec![json!(SQL_SELECT_SOURCE_QUOTES)],
                    vec![json!(SQL_SELECT_PROVIDER_HEALTH)],
                ],
            )
            .await?;
        decode_stored_price_state(&results[0], &results[1], &results[2])
    }

    pub(crate) async fn store_refresh(
        &self,
        refreshed: Vec<StoredQuote>,
        health: Vec<ProviderHealth>,
        fetched_at_unix: i64,
    ) -> Result<(bool, StoredPriceState), String> {
        if refreshed
            .iter()
            .any(|quote| !is_valid_price(quote.price_usd))
        {
            return Err("refusing to store an invalid source price".to_string());
        }
        let has_quotes = !refreshed.is_empty();
        let mut statements = Vec::with_capacity(refreshed.len() + health.len() + 5);

        if has_quotes {
            statements.push(vec![json!(SQL_PURGE_INVALID_QUOTES)]);
            for quote in &refreshed {
                statements.push(vec![
                    json!(SQL_UPSERT_SOURCE_QUOTE),
                    json!(quote.source),
                    json!(quote.price_usd),
                    json!(quote.last_success_at_unix),
                    json!(quote_kind_str(quote.quote_kind)),
                ]);
            }
        }

        for record in &health {
            let (outcome, attempted_at, category, message, http_status) =
                encode_last_attempt(&record.last_attempt);
            statements.push(vec![
                json!(SQL_UPSERT_PROVIDER_HEALTH),
                json!(record.source),
                json!(outcome),
                json!(attempted_at),
                json!(category),
                json!(message),
                json!(http_status),
            ]);
        }

        if has_quotes {
            let refreshed_source = match refreshed.as_slice() {
                [single] => single.source.clone(),
                many if many.len() == UpstreamSource::ALL.len() => "all".to_string(),
                _ => "partial".to_string(),
            };
            let warnings: Vec<String> = health
                .iter()
                .filter_map(|record| match &record.last_attempt {
                    LastAttempt::Failure { error, .. } => Some(error.message.clone()),
                    _ => None,
                })
                .collect();
            let warnings_json =
                serde_json::to_string(&warnings).map_err(|error| error.to_string())?;
            statements.push(vec![
                json!(SQL_UPSERT_SNAPSHOT_META),
                json!(fetched_at_unix),
                json!(warnings_json),
                json!(refreshed_source),
            ]);
        }

        let select_start = statements.len();
        statements.push(vec![json!(SQL_SELECT_SNAPSHOT_META)]);
        statements.push(vec![json!(SQL_SELECT_SOURCE_QUOTES)]);
        statements.push(vec![json!(SQL_SELECT_PROVIDER_HEALTH)]);

        let results = self
            .request_batch("transaction&associative", statements)
            .await?;
        let committed = decode_stored_price_state(
            &results[select_start],
            &results[select_start + 1],
            &results[select_start + 2],
        )?;
        Ok((has_quotes, committed))
    }

    pub(crate) async fn load_news(&self) -> Result<Option<StoredNewsRecord>, String> {
        let results = self
            .request_bounded(
                "level=weak&associative",
                vec![vec![json!(SQL_SELECT_NEWS_CACHE)]],
                NEWS_RESPONSE_LIMIT,
            )
            .await?;
        let Some(row) = decode_rows::<NewsRow>(&results[0])?.into_iter().next() else {
            return Ok(None);
        };
        let items: Vec<NewsItem> = serde_json::from_str(&row.items_json)
            .map_err(|error| format!("invalid stored news_cache JSON: {error}"))?;
        if items.len() > MAX_HEADLINES || !items.iter().all(NewsItem::valid) {
            return Err("invalid stored news items".into());
        }
        Ok(Some(StoredNewsRecord {
            items,
            checked_at_unix: row.checked_at_unix,
            stale: row.stale != 0,
        }))
    }

    pub(crate) async fn store_news(
        &self,
        items: &[NewsItem],
        checked_at_unix: i64,
        stale: bool,
    ) -> Result<(), String> {
        if items.len() > MAX_HEADLINES || !items.iter().all(NewsItem::valid) {
            return Err("invalid news items".into());
        }
        let items_json = serde_json::to_string(items).map_err(|error| error.to_string())?;
        self.request_batch(
            "transaction&associative",
            vec![vec![
                json!(SQL_UPSERT_NEWS_CACHE),
                json!(items_json),
                json!(checked_at_unix),
                json!(i64::from(stale)),
            ]],
        )
        .await?;
        Ok(())
    }

    pub(crate) async fn try_acquire_lease(
        &self,
        resource: &str,
        holder_id: &str,
        now_unix: i64,
        ttl_seconds: i64,
    ) -> Result<LeaseAttempt, String> {
        let lease_until = now_unix.saturating_add(ttl_seconds);
        let results = self
            .request_batch(
                "transaction&associative",
                vec![
                    vec![
                        json!(SQL_UPSERT_LEASE),
                        json!(resource),
                        json!(holder_id),
                        json!(lease_until),
                        json!(now_unix),
                    ],
                    vec![json!(SQL_SELECT_LEASE), json!(resource)],
                ],
            )
            .await?;
        let row = decode_rows::<LeaseRow>(&results[1])?
            .into_iter()
            .next()
            .ok_or_else(|| "missing refresh_leases row after upsert".to_string())?;
        if row.holder_id == holder_id {
            tracing::debug!(
                resource,
                holder_id,
                fencing_token = row.fencing_token,
                lease_until_unix = row.lease_until_unix,
                "acquired refresh lease"
            );
            Ok(LeaseAttempt::Acquired)
        } else {
            Ok(LeaseAttempt::HeldByOther {
                lease_until_unix: row.lease_until_unix,
            })
        }
    }

    pub(crate) async fn sync_pod_presence(
        &self,
        pod_id: &str,
        local_viewers: usize,
        now_unix: i64,
        ttl_seconds: i64,
    ) -> Result<usize, String> {
        let lease_until = now_unix.saturating_add(ttl_seconds);
        let local_i64 = i64::try_from(local_viewers).unwrap_or(i64::MAX);
        let results = self
            .request_batch(
                "transaction&associative",
                vec![
                    vec![json!(SQL_PRUNE_POD_PRESENCE), json!(now_unix)],
                    vec![
                        json!(SQL_UPSERT_POD_PRESENCE),
                        json!(pod_id),
                        json!(local_i64),
                        json!(lease_until),
                    ],
                    vec![
                        json!(SQL_SUM_OTHER_POD_PRESENCE),
                        json!(pod_id),
                        json!(now_unix),
                    ],
                ],
            )
            .await?;
        let other = decode_rows::<PresenceSumRow>(&results[2])?
            .into_iter()
            .next()
            .map_or(0, |row| {
                usize::try_from(row.total_viewers.max(0)).unwrap_or(0)
            });
        Ok(other)
    }
}

fn decode_rows<T: for<'de> Deserialize<'de>>(result: &StatementResult) -> Result<Vec<T>, String> {
    let Some(rows) = &result.rows else {
        return Ok(Vec::new());
    };
    rows.iter()
        .cloned()
        .map(|row| {
            serde_json::from_value(row).map_err(|error| format!("row decode failed: {error}"))
        })
        .collect()
}

fn decode_stored_price_state(
    meta_res: &StatementResult,
    quotes_res: &StatementResult,
    health_res: &StatementResult,
) -> Result<StoredPriceState, String> {
    let meta = decode_rows::<SnapshotMetaRow>(meta_res)?.into_iter().next();
    let mut sources: Vec<StoredQuote> = decode_rows::<QuoteRow>(quotes_res)?
        .into_iter()
        .filter(|row| is_valid_price(row.price_usd))
        .map(|row| StoredQuote {
            source: row.source,
            price_usd: row.price_usd,
            last_success_at_unix: row.last_success_at_unix,
            quote_kind: parse_quote_kind(&row.quote_kind),
        })
        .collect();
    sources.sort_by(|left, right| {
        UpstreamSource::sort_key(&left.source).cmp(&UpstreamSource::sort_key(&right.source))
    });

    let snapshot = match meta {
        Some(meta_row) if !sources.is_empty() => {
            let warnings: Vec<String> = serde_json::from_str(&meta_row.warnings_json)
                .map_err(|error| format!("invalid warnings_json: {error}"))?;
            Some(SnapshotRecord {
                fetched_at_unix: meta_row.fetched_at_unix,
                sources,
                warnings,
                refreshed_source: meta_row.refreshed_source,
            })
        }
        _ => None,
    };

    let mut provider_health = Vec::with_capacity(UpstreamSource::ALL.len());
    for row in decode_rows::<HealthRow>(health_res)? {
        provider_health.push(decode_health_row(row)?);
    }
    provider_health.sort_by(|left, right| {
        UpstreamSource::sort_key(&left.source).cmp(&UpstreamSource::sort_key(&right.source))
    });
    for configured in UpstreamSource::ALL {
        if !provider_health
            .iter()
            .any(|entry| entry.source == configured.name())
        {
            provider_health.push(ProviderHealth {
                source: configured.name().to_string(),
                last_attempt: LastAttempt::Unknown,
            });
        }
    }
    provider_health.sort_by(|left, right| {
        UpstreamSource::sort_key(&left.source).cmp(&UpstreamSource::sort_key(&right.source))
    });

    Ok(StoredPriceState {
        snapshot,
        provider_health,
    })
}

fn quote_kind_str(kind: QuoteKind) -> &'static str {
    match kind {
        QuoteKind::Aggregate => "aggregate",
        QuoteKind::Spot => "spot",
        QuoteKind::LastTrade => "last_trade",
        QuoteKind::Bid => "bid",
        QuoteKind::Unknown => "unknown",
    }
}

fn parse_quote_kind(raw: &str) -> QuoteKind {
    match raw {
        "aggregate" => QuoteKind::Aggregate,
        "spot" => QuoteKind::Spot,
        "last_trade" => QuoteKind::LastTrade,
        "bid" => QuoteKind::Bid,
        _ => QuoteKind::Unknown,
    }
}

fn error_category_str(cat: ErrorCategory) -> &'static str {
    match cat {
        ErrorCategory::Timeout => "timeout",
        ErrorCategory::Transport => "transport",
        ErrorCategory::Http => "http",
        ErrorCategory::InvalidPayload => "invalid_payload",
        ErrorCategory::InvalidPrice => "invalid_price",
    }
}

fn parse_error_category(raw: &str) -> Result<ErrorCategory, String> {
    match raw {
        "timeout" => Ok(ErrorCategory::Timeout),
        "transport" => Ok(ErrorCategory::Transport),
        "http" => Ok(ErrorCategory::Http),
        "invalid_payload" => Ok(ErrorCategory::InvalidPayload),
        "invalid_price" => Ok(ErrorCategory::InvalidPrice),
        other => Err(format!("invalid stored error_category `{other}`")),
    }
}

fn encode_last_attempt(
    attempt: &LastAttempt,
) -> (
    &'static str,
    Option<i64>,
    Option<&'static str>,
    Option<&str>,
    Option<u16>,
) {
    match attempt {
        LastAttempt::Unknown => ("unknown", None, None, None, None),
        LastAttempt::Success { attempted_at_unix } => {
            ("success", Some(*attempted_at_unix), None, None, None)
        }
        LastAttempt::Failure {
            attempted_at_unix,
            error,
        } => (
            "failure",
            Some(*attempted_at_unix),
            Some(error_category_str(error.category)),
            Some(error.message.as_str()),
            error.http_status,
        ),
    }
}

fn decode_health_row(row: HealthRow) -> Result<ProviderHealth, String> {
    let last_attempt = match row.attempt_outcome.as_str() {
        "unknown" => LastAttempt::Unknown,
        "success" => {
            let attempted_at_unix = row
                .attempted_at_unix
                .ok_or_else(|| "success health row missing attempted_at_unix".to_string())?;
            LastAttempt::Success { attempted_at_unix }
        }
        "failure" => {
            let attempted_at_unix = row
                .attempted_at_unix
                .ok_or_else(|| "failure health row missing attempted_at_unix".to_string())?;
            let category = parse_error_category(
                row.error_category
                    .as_deref()
                    .ok_or_else(|| "failure health row missing error_category".to_string())?,
            )?;
            let message = row
                .error_message
                .ok_or_else(|| "failure health row missing error_message".to_string())?;
            LastAttempt::Failure {
                attempted_at_unix,
                error: SourceError {
                    category,
                    message,
                    http_status: row.http_status,
                },
            }
        }
        other => return Err(format!("invalid attempt_outcome `{other}`")),
    };
    Ok(ProviderHealth {
        source: row.source,
        last_attempt,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, body::Body, routing::get};

    #[tokio::test]
    async fn bounded_database_reads_check_status_length_and_streamed_bytes() {
        let app = Router::new()
            .route(
                "/chunked",
                get(|| async {
                    Body::from_stream(tokio_stream::iter([
                        Ok::<_, std::io::Error>("abcd"),
                        Ok("efgh"),
                    ]))
                }),
            )
            .route("/fixed", get(|| async { "abcdefgh" }))
            .route(
                "/error",
                get(|| async { (axum::http::StatusCode::SERVICE_UNAVAILABLE, "abcdefgh") }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = crate::config::rqlite_client_builder().build().unwrap();
        for path in ["fixed", "chunked", "error"] {
            let url = format!("http://{address}/{path}");
            let response = client.get(&url).send().await.unwrap();
            if path == "chunked" {
                assert_eq!(response.content_length(), None);
            }
            let error = bounded_body(response, 7).await.unwrap_err();
            if path == "error" {
                assert!(error.contains("503"));
            } else {
                assert!(error.contains("size limit"));
                let response = client.get(&url).send().await.unwrap();
                assert_eq!(bounded_body(response, 8).await.unwrap(), b"abcdefgh");
            }
        }
        server.abort();
        let _ = server.await;
        let failure = RqliteStore::new(client, format!("http://{address}"))
            .check_ready()
            .await
            .unwrap_err();
        assert!(!failure.contains("http://") && !failure.contains(&address.to_string()));
    }

    #[tokio::test]
    async fn largest_escaped_news_round_trips_and_oversize_fields_are_rejected() {
        let app = crate::test_support::TestApp::new().await;
        let mut items = vec![
            NewsItem {
                title: "\u{1}".repeat(2048),
                link: format!(
                    "https://news.bitcoin.com/{}",
                    "a".repeat(4096 - "https://news.bitcoin.com/".len())
                ),
                pub_date: Some("\u{1}".repeat(128)),
            };
            MAX_HEADLINES
        ];
        let db = &app.state.rqlite;
        db.store_news(&items, 100, false).await.unwrap();
        assert_eq!(db.load_news().await.unwrap().unwrap().items, items);
        items[0].title.push('x');
        assert!(db.store_news(&items, 100, false).await.is_err());
        app.rqlite.mutate_data(|data| {
            data.news_cache = Some((serde_json::to_string(&items).unwrap(), 100, 0))
        });
        assert!(db.load_news().await.is_err());
    }
}

use reqwest::Client;
use std::{
    path::PathBuf,
    sync::{Arc, RwLock},
};
use tokio::sync::Mutex;

use crate::{
    config::{RuntimeConfig, UpstreamEndpoints},
    limits::RequestLimits,
    presence::Presence,
    refresh::PriceRefresh,
    storage::{StoredPriceState, load_price_state},
    util::{Clock, SystemClock},
};

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) config: RuntimeConfig,
    pub(crate) limits: Arc<RequestLimits>,
    pub(crate) client: Client,
    pub(crate) news: Arc<Mutex<crate::news::FeedCache>>,
    pub(crate) db_path: PathBuf,
    pub(crate) endpoints: Arc<UpstreamEndpoints>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) presence: Arc<Presence>,
    pub(crate) refresh: Arc<PriceRefresh>,
    pub(crate) price_cache: Arc<RwLock<Option<Arc<StoredPriceState>>>>,
}

impl AppState {
    pub(crate) fn new(client: Client, db_path: PathBuf) -> Self {
        Self::with_dependencies(
            client,
            db_path,
            UpstreamEndpoints::default(),
            Arc::new(SystemClock),
        )
    }

    pub(crate) fn with_config(mut self, config: RuntimeConfig) -> Self {
        self.limits = Arc::new(RequestLimits::new(&config, self.clock.now_monotonic()));
        self.config = config;
        self
    }

    pub(crate) fn with_dependencies(
        client: Client,
        db_path: PathBuf,
        endpoints: UpstreamEndpoints,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let config = RuntimeConfig::default();
        Self {
            limits: Arc::new(RequestLimits::new(&config, clock.now_monotonic())),
            config,
            client,
            news: Arc::new(Mutex::new(crate::news::FeedCache::default())),
            db_path,
            endpoints: Arc::new(endpoints),
            clock,
            presence: Arc::new(Presence::default()),
            refresh: Arc::new(PriceRefresh::default()),
            price_cache: Arc::new(RwLock::new(None)),
        }
    }

    pub(crate) fn cached_price_state(&self) -> Option<Arc<StoredPriceState>> {
        self.price_cache
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub(crate) fn set_cached_price_state(&self, state: StoredPriceState) {
        *self
            .price_cache
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::new(state));
    }

    pub(crate) fn set_cached_price_state_if_empty(
        &self,
        state: StoredPriceState,
    ) -> Arc<StoredPriceState> {
        let mut slot = self
            .price_cache
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = slot.as_ref() {
            return existing.clone();
        }
        let arc = Arc::new(state);
        *slot = Some(arc.clone());
        arc
    }

    pub(crate) async fn warm_price_cache(&self) -> Result<(), String> {
        let loaded = load_price_state(self.db_path.clone()).await?;
        self.set_cached_price_state(loaded);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn clear_price_cache(&self) {
        *self
            .price_cache
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }
}

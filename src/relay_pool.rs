use crate::Error;
use nostr::prelude::RelayUrl;
use nostr_sdk::prelude::{BoxedStream, Client, Filter, Keys, RelayEvent};
use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::time::Duration;
use tracing::{debug, info, warn};

#[derive(Clone, Copy, Debug, Default)]
pub struct RelayStats {
    pub ensure_calls: u64,
    pub relays_added: u64,
    pub connect_successes: u64,
    pub connect_failures: u64,
    /// One-shot `stream_events` queries issued. Personal mode serves only
    /// what sync has stored, so a request must never move this.
    pub stream_calls: u64,
}

/// Persistent nostr-sdk relay pool for one-shot fetches: gateway on-request
/// rendering and `render::fetch_unknowns`. Index-mode sync doesn't use it; it
/// runs on a `nostrdb_net` Session (see `index_sync`).
#[derive(Clone)]
pub struct RelayPool {
    client: Client,
    known_relays: Arc<Mutex<HashSet<String>>>,
    default_relays: Arc<[RelayUrl]>,
    stats: Arc<Mutex<RelayStats>>,
}

impl RelayPool {
    pub async fn new(keys: Keys, default_relays: &[&str]) -> Result<Self, Error> {
        let client = Client::builder().signer(keys).build();
        let parsed_defaults: Vec<RelayUrl> = default_relays
            .iter()
            .filter_map(|url| match RelayUrl::parse(url) {
                Ok(relay) => Some(relay),
                Err(err) => {
                    warn!("failed to parse default relay {url}: {err}");
                    None
                }
            })
            .collect();

        let default_relays = Arc::<[RelayUrl]>::from(parsed_defaults);
        let pool = Self {
            client,
            known_relays: Arc::new(Mutex::new(HashSet::new())),
            default_relays: default_relays.clone(),
            stats: Arc::new(Mutex::new(RelayStats::default())),
        };

        pool.ensure_relays(pool.default_relays().iter().cloned())
            .await?;

        Ok(pool)
    }

    pub fn default_relays(&self) -> &[RelayUrl] {
        self.default_relays.as_ref()
    }

    pub async fn ensure_relays<I>(&self, relays: I) -> Result<(), Error>
    where
        I: IntoIterator<Item = RelayUrl>,
    {
        metrics::counter!("relay_pool_ensure_calls_total", 1);
        let mut new_relays = Vec::new();
        let mut had_new = false;
        let mut relays_added = 0u64;
        {
            let mut guard = self.known_relays.lock().await;
            for relay in relays {
                let key = relay.to_string();
                if guard.insert(key) {
                    new_relays.push(relay);
                    had_new = true;
                    relays_added += 1;
                }
            }
        }

        if relays_added > 0 {
            metrics::counter!("relay_pool_relays_added_total", relays_added);
        }

        let mut connect_success = 0u64;
        let mut connect_failure = 0u64;
        for relay in new_relays {
            debug!("adding relay {}", relay);
            self.client
                .add_relay(relay.clone())
                .await
                .map_err(|err| Error::Generic(format!("failed to add relay {relay}: {err}")))?;
            if let Err(err) = self.client.connect_relay(relay.clone()).await {
                warn!("failed to connect relay {}: {}", relay, err);
                connect_failure += 1;
            } else {
                connect_success += 1;
            }
        }

        if connect_success > 0 {
            metrics::counter!("relay_pool_connect_success_total", connect_success);
        }
        if connect_failure > 0 {
            metrics::counter!("relay_pool_connect_failure_total", connect_failure);
        }

        if had_new {
            self.client.connect().await;

            let mut stats = self.stats.lock().await;
            stats.ensure_calls += 1;
            stats.relays_added += relays_added;
            stats.connect_successes += connect_success;
            stats.connect_failures += connect_failure;
            let snapshot = *stats;
            drop(stats);

            let tracked = {
                let guard = self.known_relays.lock().await;
                guard.len()
            };

            info!(
                total_relays = tracked,
                ensure_calls = snapshot.ensure_calls,
                relays_added = relays_added,
                connect_successes = connect_success,
                connect_failures = connect_failure,
                "relay pool health update"
            );
        } else {
            let mut stats = self.stats.lock().await;
            stats.ensure_calls += 1;
        }

        let tracked = {
            let guard = self.known_relays.lock().await;
            guard.len()
        };
        metrics::gauge!("relay_pool_known_relays", tracked as f64);

        Ok(())
    }

    /// Stream events from `relays`, returning RelayEvent which includes source relay URL.
    /// Takes a single Filter - callers should combine filters before calling.
    ///
    /// An empty `relays` means the default relays, never every relay in the
    /// pool: the pool also holds relays earlier requests' hints added, and
    /// a query sent to all of them grows with every hint ever seen.
    pub async fn stream_events(
        &self,
        filter: Filter,
        relays: &[RelayUrl],
        timeout: Duration,
    ) -> Result<BoxedStream<RelayEvent>, Error> {
        self.stats.lock().await.stream_calls += 1;
        let relays = if relays.is_empty() {
            self.default_relays()
        } else {
            relays
        };
        if relays.is_empty() {
            return Err(Error::Generic("no relays to fetch from".to_string()));
        }
        Ok(self
            .client
            .stream_events_from_with_source(relays.to_vec(), filter, timeout)
            .await?)
    }

    pub async fn relay_stats(&self) -> (RelayStats, usize) {
        let stats = { *self.stats.lock().await };
        let tracked = {
            let guard = self.known_relays.lock().await;
            guard.len()
        };
        (stats, tracked)
    }
}

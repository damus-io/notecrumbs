use crate::Error;
use nostr::prelude::RelayUrl;
use nostr_sdk::prelude::{BoxedStream, Client, Filter, Keys, RelayEvent};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::time::{Duration, Instant};
use tracing::{debug, info, warn};

/// Most relays besides the defaults the pool keeps connected. Requests add
/// relays from their hints (an nevent's relays, a profile's write relays,
/// a quote's hint); past this many, the least recently used are dropped,
/// so a long-running gateway doesn't hold a websocket to every relay any
/// link ever named.
const MAX_EXTRA_RELAYS: usize = 32;

/// How long a relay must go unused before it can be dropped for
/// [`MAX_EXTRA_RELAYS`], so one request's fetch (seconds at most) never
/// loses its relay to another's eviction.
const MIN_IDLE_BEFORE_EVICTION: Duration = Duration::from_secs(60);

/// The non-default relays to drop from `last_used` so at most `max_extra`
/// remain, least recently used first, skipping any used within `min_idle`
/// of `now` (the pool then runs over the cap until they go idle).
fn pick_evictions(
    last_used: &HashMap<RelayUrl, Instant>,
    defaults: &[RelayUrl],
    max_extra: usize,
    min_idle: Duration,
    now: Instant,
) -> Vec<RelayUrl> {
    let mut extras: Vec<&RelayUrl> = last_used
        .keys()
        .filter(|url| !defaults.contains(url))
        .collect();
    let excess = extras.len().saturating_sub(max_extra);
    if excess == 0 {
        return Vec::new();
    }
    extras.sort_by_key(|url| last_used[*url]);
    extras
        .into_iter()
        .filter(|url| now.duration_since(last_used[*url]) >= min_idle)
        .take(excess)
        .cloned()
        .collect()
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RelayStats {
    pub ensure_calls: u64,
    pub relays_added: u64,
    pub connect_successes: u64,
    pub connect_failures: u64,
    /// Relays dropped for [`MAX_EXTRA_RELAYS`].
    pub relays_evicted: u64,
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
    /// Every relay in the pool, with when a request last asked for it.
    known_relays: Arc<Mutex<HashMap<RelayUrl, Instant>>>,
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
            known_relays: Arc::new(Mutex::new(HashMap::new())),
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
        let evicted = {
            let now = Instant::now();
            let mut guard = self.known_relays.lock().await;
            for relay in relays {
                if guard.insert(relay.clone(), now).is_none() {
                    new_relays.push(relay);
                    had_new = true;
                    relays_added += 1;
                }
            }
            let evicted = pick_evictions(
                &guard,
                self.default_relays(),
                MAX_EXTRA_RELAYS,
                MIN_IDLE_BEFORE_EVICTION,
                now,
            );
            for relay in &evicted {
                guard.remove(relay);
            }
            evicted
        };

        if relays_added > 0 {
            metrics::counter!("relay_pool_relays_added_total", relays_added);
        }

        if !evicted.is_empty() {
            metrics::counter!("relay_pool_relays_evicted_total", evicted.len() as u64);
            self.stats.lock().await.relays_evicted += evicted.len() as u64;
        }
        for relay in evicted {
            debug!("dropping idle relay {relay}");
            if let Err(err) = self.client.force_remove_relay(relay.clone()).await {
                warn!("failed to remove relay {relay}: {err}");
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn url(n: usize) -> RelayUrl {
        RelayUrl::parse(&format!("wss://r{n}.example.com")).unwrap()
    }

    #[test]
    fn evicts_least_recently_used_extras_past_the_cap() {
        let now = Instant::now();
        let idle = Duration::from_secs(60);
        let defaults = [url(0)];
        let mut last_used = HashMap::new();
        // The default is the oldest, but never goes.
        last_used.insert(url(0), now - Duration::from_secs(1000));
        for n in 1..=4 {
            last_used.insert(url(n), now - Duration::from_secs(100 * (5 - n as u64)));
        }
        let evicted = pick_evictions(&last_used, &defaults, 2, idle, now);
        assert_eq!(evicted, vec![url(1), url(2)]);
    }

    #[test]
    fn keeps_recently_used_extras_even_over_the_cap() {
        let now = Instant::now();
        let idle = Duration::from_secs(60);
        let mut last_used = HashMap::new();
        last_used.insert(url(1), now - Duration::from_secs(120));
        last_used.insert(url(2), now - Duration::from_secs(5));
        last_used.insert(url(3), now);
        let evicted = pick_evictions(&last_used, &[], 1, idle, now);
        assert_eq!(evicted, vec![url(1)]);
    }

    #[test]
    fn nothing_to_evict_under_the_cap() {
        let now = Instant::now();
        let mut last_used = HashMap::new();
        last_used.insert(url(1), now - Duration::from_secs(1000));
        assert!(pick_evictions(&last_used, &[], 1, Duration::ZERO, now).is_empty());
    }
}

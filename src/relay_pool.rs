use crate::Error;
use nostr::prelude::RelayUrl;
use nostr::util::JsonUtil;
use nostr_sdk::prelude::{
    BoxedStream, Client, Event, Filter, Keys, RelayEvent, RelayPoolNotification, SubscriptionId,
};
use nostrdb::{IngestMetadata, Ndb};
use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio::time::Duration;
use tracing::{debug, error, info, warn};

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

/// Persistent relay pool responsible for maintaining long-lived connections.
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

    /// Stream events from relays, returning RelayEvent which includes source relay URL.
    /// Takes a single Filter - callers should combine filters before calling.
    pub async fn stream_events(
        &self,
        filter: Filter,
        relays: &[RelayUrl],
        timeout: Duration,
    ) -> Result<BoxedStream<RelayEvent>, Error> {
        self.stats.lock().await.stream_calls += 1;
        if relays.is_empty() {
            Ok(self
                .client
                .stream_events_with_source(filter, timeout)
                .await?)
        } else {
            Ok(self
                .client
                .stream_events_from_with_source(relays.to_vec(), filter, timeout)
                .await?)
        }
    }

    /// Open a long-lived subscription on `relays`, connecting any that aren't
    /// in the pool yet. Events arrive on [`Client::notifications`], which
    /// [`RelayPool::spawn_ingest`] drains into nostrdb; the subscription stays
    /// open until [`RelayPool::unsubscribe`] is called.
    #[allow(dead_code)] // used by the index-mode sync engine
    pub async fn subscribe_to(
        &self,
        relays: Vec<RelayUrl>,
        filter: Filter,
    ) -> Result<SubscriptionId, Error> {
        self.ensure_relays(relays.iter().cloned()).await?;
        let output = self.client.subscribe_to(relays, filter, None).await?;
        if output.success.is_empty() {
            warn!(subscription = %output.val, failed = ?output.failed, "subscription reached no relays");
        }
        metrics::counter!("notecrumbs_sync_subscriptions_opened_total", 1);
        Ok(output.val)
    }

    /// Like [`RelayPool::subscribe_to`], over every relay already in the pool.
    #[allow(dead_code)] // used by the index-mode sync engine
    pub async fn subscribe(&self, filter: Filter) -> Result<SubscriptionId, Error> {
        let output = self.client.subscribe(filter, None).await?;
        if output.success.is_empty() {
            warn!(subscription = %output.val, failed = ?output.failed, "subscription reached no relays");
        }
        metrics::counter!("notecrumbs_sync_subscriptions_opened_total", 1);
        Ok(output.val)
    }

    /// Close a subscription opened with `subscribe`/`subscribe_to` on every relay.
    #[allow(dead_code)] // used by the index-mode sync engine
    pub async fn unsubscribe(&self, id: &SubscriptionId) {
        self.client.unsubscribe(id).await;
    }

    /// The underlying nostr-sdk pool, for operations this wrapper doesn't
    /// cover (negentropy `sync_targeted`).
    #[allow(dead_code)] // used by the index-mode negentropy backfill
    pub fn sdk_pool(&self) -> &nostr_sdk::pool::RelayPool {
        self.client.pool()
    }

    /// Spawn the one background task that feeds every event the pool
    /// receives into nostrdb, tagged with the relay it came from.
    ///
    /// The SDK announces an event on `notifications()` only the first time it
    /// sees its id, whichever subscription carried it, so events from one-shot
    /// [`RelayPool::stream_events`] calls land here too. Their callers ingest
    /// them as well; nostrdb dedups by id, so the second write is a no-op.
    pub fn spawn_ingest(&self, ndb: Ndb) -> JoinHandle<()> {
        // Subscribe before spawning so nothing received after this call is missed.
        let mut notifications = self.client.notifications();
        tokio::spawn(async move {
            loop {
                match notifications.recv().await {
                    Ok(RelayPoolNotification::Event {
                        relay_url, event, ..
                    }) => {
                        if let Err(err) = ingest_event(&ndb, &event, &relay_url) {
                            error!("sync ingest: error processing event: {err}");
                            continue;
                        }
                        metrics::counter!("notecrumbs_sync_events_ingested_total", 1);
                    }
                    Ok(RelayPoolNotification::Shutdown) => {
                        info!("sync ingest: relay pool shut down, stopping");
                        break;
                    }
                    Ok(RelayPoolNotification::Message { .. }) => {}
                    Err(RecvError::Lagged(skipped)) => {
                        warn!(skipped, "sync ingest: notification channel lagged");
                        metrics::counter!("notecrumbs_sync_ingest_lagged_total", skipped);
                    }
                    Err(RecvError::Closed) => {
                        info!("sync ingest: notification channel closed, stopping");
                        break;
                    }
                }
            }
        })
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

/// Write one relay event into nostrdb with the relay recorded as its
/// provenance, the same `IngestMetadata` the one-shot fetch paths in
/// `render.rs` build.
pub fn ingest_event(ndb: &Ndb, event: &Event, relay_url: &RelayUrl) -> Result<(), nostrdb::Error> {
    let meta = IngestMetadata::new().relay(relay_url.as_str());
    ndb.process_event_with(&event.as_json(), meta)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::prelude::EventBuilder;
    use nostrdb::{Config, Transaction};
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_db_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time went backwards")
            .as_nanos();
        let dir = PathBuf::from("target/test-dbs").join(format!("{prefix}-{nanos}"));
        std::fs::create_dir_all(&dir).expect("create test db dir");
        dir
    }

    #[tokio::test]
    async fn ingest_event_lands_in_ndb_with_relay_provenance() {
        let keys = Keys::generate();
        let event = EventBuilder::text_note("hello from the sync ingest loop")
            .sign_with_keys(&keys)
            .expect("sign note");
        let relay = RelayUrl::parse("wss://relay.example.com").expect("relay url");

        let db_dir = temp_db_dir("sync-ingest");
        let ndb = Ndb::new(&db_dir.to_string_lossy(), &Config::new()).expect("open ndb");

        let id = event.id.to_bytes();
        let sub = ndb
            .subscribe(&[nostrdb::Filter::new().ids([&id]).build()])
            .expect("ndb subscribe");

        ingest_event(&ndb, &event, &relay).expect("ingest event");
        // Ingesting the same event again (as stream_events callers do) is harmless.
        ingest_event(&ndb, &event, &relay).expect("re-ingest event");

        let keys_seen = tokio::time::timeout(Duration::from_secs(5), ndb.wait_for_notes(sub, 1))
            .await
            .expect("note ingested before timeout")
            .expect("wait_for_notes");
        assert_eq!(keys_seen.len(), 1);

        let txn = Transaction::new(&ndb).expect("txn");
        let note = ndb.get_note_by_id(&txn, &id).expect("note in ndb");
        assert_eq!(note.content(), "hello from the sync ingest loop");
        let relays: Vec<&str> = note.relays(&txn).collect();
        assert_eq!(relays, vec![relay.as_str()]);
    }
}

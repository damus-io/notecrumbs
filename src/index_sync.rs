//! Realtime sync for indexed users.
//!
//! Every indexed user (`Config::users`: the personal-mode owner, or the
//! gateway's users file) is kept live: their own events, and everything that
//! `#p`-tags them, are subscribed with `since = startup` on the configured
//! relays plus each user's NIP-65 relays. Events reach nostrdb through
//! [`RelayPool::spawn_ingest`]; this module only opens subscriptions.
//!
//! History is not requested here (that is the negentropy backfill), and
//! neither are parents, quotes or the profiles of people who show up (the
//! context backfill).
//!
//! **Relay routing.** Every filter is subscribed on the union of all relays
//! (configured ∪ every user's NIP-65 read and write relays), rather than
//! routing authored filters to write relays and interaction filters to read
//! relays. Filters are chunked across users, so per-relay routing would mean
//! one subscription per (user, relay) pair; the union costs a few redundant
//! events, which nostrdb dedups.

use crate::config::IndexedUser;
use crate::relay_pool::RelayPool;
use nostr::prelude::RelayUrl;
use nostr_sdk::prelude::{Filter, Kind, PublicKey, Timestamp};
use nostrdb::{Ndb, Note, Transaction};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

/// Kinds an indexed user authors that we keep.
pub const AUTHORED_KINDS: [u16; 9] = [0, 1, 3, 6, 16, 1111, 9802, 10002, 30023];

/// Kinds of other people's events that `#p`-tag an indexed user.
pub const INTERACTION_KINDS: [u16; 6] = [1, 6, 7, 16, 1111, 9735];

/// Pubkeys per filter, so a gateway with thousands of users doesn't send
/// one enormous REQ that relays reject.
const PUBKEYS_PER_FILTER: usize = 200;

/// NIP-65 relays taken per user, so a hostile relay list can't fan the pool
/// out across hundreds of relays.
const MAX_RELAYS_PER_USER: usize = 8;

const RELAY_LIST_KIND: u16 = 10002;

/// The live filters for `users`: per chunk of [`PUBKEYS_PER_FILTER`]
/// pubkeys, one *authored* filter (`authors`) and one *interactions* filter
/// (`#p`). No `since`: the caller adds it.
pub fn index_filters(users: &[IndexedUser]) -> Vec<Filter> {
    let pubkeys: Vec<PublicKey> = users
        .iter()
        .filter_map(|u| PublicKey::from_slice(&u.pubkey).ok())
        .collect();

    let mut filters = Vec::new();
    for chunk in pubkeys.chunks(PUBKEYS_PER_FILTER) {
        filters.push(
            Filter::new()
                .authors(chunk.iter().copied())
                .kinds(AUTHORED_KINDS.map(Kind::from)),
        );
        filters.push(
            Filter::new()
                .pubkeys(chunk.iter().copied())
                .kinds(INTERACTION_KINDS.map(Kind::from)),
        );
    }
    filters
}

/// Split NIP-65 `r` tags, given as `(url, marker)`, into `(read, write)`
/// relays. A marker-less tag (or one with an unknown marker) counts as both;
/// invalid URLs are dropped and duplicates collapsed, keeping first order.
pub fn parse_relay_list<'a>(
    tags: impl IntoIterator<Item = (&'a str, Option<&'a str>)>,
) -> (Vec<RelayUrl>, Vec<RelayUrl>) {
    let mut read = Vec::new();
    let mut write = Vec::new();
    for (url, marker) in tags {
        let Ok(relay) = RelayUrl::parse(url.trim()) else {
            continue;
        };
        let (is_read, is_write) = match marker {
            Some("read") => (true, false),
            Some("write") => (false, true),
            _ => (true, true),
        };
        if is_read && !read.contains(&relay) {
            read.push(relay.clone());
        }
        if is_write && !write.contains(&relay) {
            write.push(relay);
        }
    }
    (read, write)
}

/// `(read, write)` relays of a kind 10002 relay list note.
pub fn relays_from_10002(note: &Note) -> (Vec<RelayUrl>, Vec<RelayUrl>) {
    parse_relay_list(note.tags().iter().filter_map(|tag| {
        if tag.count() < 2 || tag.get_str(0) != Some("r") {
            return None;
        }
        Some((tag.get_str(1)?, tag.get_str(2)))
    }))
}

/// The relays one user contributes to the sync: write relays first (where
/// their own events live), then read relays, capped at
/// [`MAX_RELAYS_PER_USER`].
fn user_relays(read: Vec<RelayUrl>, write: Vec<RelayUrl>) -> Vec<RelayUrl> {
    let mut out: Vec<RelayUrl> = Vec::new();
    for relay in write.into_iter().chain(read) {
        if out.len() == MAX_RELAYS_PER_USER {
            break;
        }
        if !out.contains(&relay) {
            out.push(relay);
        }
    }
    out
}

/// The newest relay list each user has in nostrdb, as
/// `pubkey → (created_at, capped relays)`.
fn stored_relay_lists(ndb: &Ndb, users: &[IndexedUser]) -> HashMap<[u8; 32], (u64, Vec<RelayUrl>)> {
    let mut lists = HashMap::new();
    let Ok(txn) = Transaction::new(ndb) else {
        warn!("index sync: could not open a transaction to read relay lists");
        return lists;
    };
    for user in users {
        let filter = nostrdb::Filter::new()
            .authors([&user.pubkey])
            .kinds([RELAY_LIST_KIND as u64])
            .limit(1)
            .build();
        let Ok(results) = ndb.query(&txn, &[filter], 1) else {
            continue;
        };
        if let Some(result) = results.first() {
            let (read, write) = relays_from_10002(&result.note);
            lists.insert(
                user.pubkey,
                (result.note.created_at(), user_relays(read, write)),
            );
        }
    }
    lists
}

/// Start realtime sync for `users`. Returns `None` (and does nothing) when
/// there are no indexed users.
pub fn spawn(
    ndb: Ndb,
    pool: Arc<RelayPool>,
    users: Vec<IndexedUser>,
    relays: &[String],
) -> Option<JoinHandle<()>> {
    if users.is_empty() {
        return None;
    }
    let configured: Vec<RelayUrl> = relays
        .iter()
        .filter_map(|r| RelayUrl::parse(r).ok())
        .collect();
    Some(tokio::spawn(run(ndb, pool, users, configured)))
}

/// Relays from `candidates` not yet in `subscribed`, in order, deduped.
fn fresh_relays(
    subscribed: &HashSet<RelayUrl>,
    candidates: impl IntoIterator<Item = RelayUrl>,
) -> Vec<RelayUrl> {
    let mut fresh = Vec::new();
    for relay in candidates {
        if !subscribed.contains(&relay) && !fresh.contains(&relay) {
            fresh.push(relay);
        }
    }
    fresh
}

/// Open every filter on `relays` and record them as subscribed.
async fn subscribe_on(
    pool: &RelayPool,
    filters: &[Filter],
    relays: Vec<RelayUrl>,
    subscribed: &mut HashSet<RelayUrl>,
) {
    if relays.is_empty() {
        return;
    }
    for filter in filters {
        if let Err(err) = pool.subscribe_to(relays.clone(), filter.clone()).await {
            warn!(
                "index sync: subscribe on {} relays failed: {err}",
                relays.len()
            );
        }
    }
    subscribed.extend(relays);
    metrics::gauge!("notecrumbs_index_relays", subscribed.len() as f64);
}

async fn run(ndb: Ndb, pool: Arc<RelayPool>, users: Vec<IndexedUser>, configured: Vec<RelayUrl>) {
    let since = Timestamp::now();
    let filters: Vec<Filter> = index_filters(&users)
        .into_iter()
        .map(|f| f.since(since))
        .collect();

    // Watch for relay list updates before reading the stored ones, so a list
    // that lands in between is still seen.
    let watch_filter = nostrdb::Filter::new()
        .authors(users.iter().map(|u| &u.pubkey))
        .kinds([RELAY_LIST_KIND as u64])
        .build();
    let watch = match ndb.subscribe(&[watch_filter]) {
        Ok(sub) => Some(sub),
        Err(err) => {
            error!("index sync: can't watch relay lists, NIP-65 updates will be missed: {err}");
            None
        }
    };

    let mut lists = stored_relay_lists(&ndb, &users);
    let mut subscribed = HashSet::new();
    let initial = fresh_relays(
        &subscribed,
        configured
            .into_iter()
            .chain(lists.values().flat_map(|(_, r)| r.iter().cloned())),
    );
    subscribe_on(&pool, &filters, initial, &mut subscribed).await;

    metrics::gauge!("notecrumbs_index_users", users.len() as f64);
    info!(
        users = users.len(),
        relays = subscribed.len(),
        filters = filters.len(),
        users_with_relay_lists = lists.len(),
        "index sync: live"
    );

    let Some(watch) = watch else {
        return;
    };
    loop {
        let keys = match ndb.wait_for_notes(watch, 64).await {
            Ok(keys) => keys,
            Err(err) => {
                error!("index sync: relay list watch ended: {err}");
                return;
            }
        };

        // Collect owned relay URLs before awaiting: the transaction can't
        // live across an await.
        let mut candidates = Vec::new();
        if let Ok(txn) = Transaction::new(&ndb) {
            for key in keys {
                let Ok(note) = ndb.get_note_by_key(&txn, key) else {
                    continue;
                };
                let newer = lists
                    .get(note.pubkey())
                    .is_none_or(|(at, _)| note.created_at() > *at);
                if !newer {
                    continue;
                }
                let (read, write) = relays_from_10002(&note);
                let relays = user_relays(read, write);
                candidates.extend(relays.iter().cloned());
                lists.insert(*note.pubkey(), (note.created_at(), relays));
            }
        }

        let fresh = fresh_relays(&subscribed, candidates);
        if !fresh.is_empty() {
            info!(new_relays = fresh.len(), "index sync: relay list update");
            subscribe_on(&pool, &filters, fresh, &mut subscribed).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::prelude::{EventBuilder, Keys, Tag};
    use nostr::util::JsonUtil;

    fn user() -> IndexedUser {
        IndexedUser {
            name: None,
            pubkey: Keys::generate().public_key().to_bytes(),
        }
    }

    fn kinds_of(filter: &Filter) -> Vec<u16> {
        filter
            .kinds
            .as_ref()
            .expect("kinds")
            .iter()
            .map(|k| k.as_u16())
            .collect()
    }

    fn p_tags(filter: &Filter) -> usize {
        let json: serde_json::Value = serde_json::from_str(&filter.as_json()).expect("json");
        json.get("#p")
            .and_then(|v| v.as_array())
            .map_or(0, |a| a.len())
    }

    #[test]
    fn index_filters_one_user() {
        let u = user();
        let filters = index_filters(std::slice::from_ref(&u));
        assert_eq!(filters.len(), 2);

        let authored = &filters[0];
        let mut kinds = kinds_of(authored);
        kinds.sort();
        let mut expected = AUTHORED_KINDS.to_vec();
        expected.sort();
        assert_eq!(kinds, expected);
        let authors = authored.authors.as_ref().expect("authors");
        assert_eq!(authors.len(), 1);
        assert_eq!(authors.iter().next().unwrap().to_bytes(), u.pubkey);
        assert_eq!(p_tags(authored), 0);

        let interactions = &filters[1];
        let mut kinds = kinds_of(interactions);
        kinds.sort();
        let mut expected = INTERACTION_KINDS.to_vec();
        expected.sort();
        assert_eq!(kinds, expected);
        assert!(interactions.authors.is_none());
        assert_eq!(p_tags(interactions), 1);
        let json = interactions.as_json();
        assert!(json.contains(&hex::encode(u.pubkey)), "{json}");
    }

    #[test]
    fn index_filters_chunks_450_users() {
        let users: Vec<IndexedUser> = (0..450).map(|_| user()).collect();
        let filters = index_filters(&users);
        assert_eq!(filters.len(), 6, "3 chunks × (authored, interactions)");

        let author_sizes: Vec<usize> = filters
            .iter()
            .filter_map(|f| f.authors.as_ref().map(|a| a.len()))
            .collect();
        assert_eq!(author_sizes, vec![200, 200, 50]);

        let p_sizes: Vec<usize> = filters
            .iter()
            .filter(|f| f.authors.is_none())
            .map(p_tags)
            .collect();
        assert_eq!(p_sizes, vec![200, 200, 50]);
    }

    #[test]
    fn index_filters_no_users_no_filters() {
        assert!(index_filters(&[]).is_empty());
    }

    fn urls(relays: &[RelayUrl]) -> Vec<String> {
        relays.iter().map(|r| r.to_string()).collect()
    }

    #[test]
    fn parse_relay_list_markers() {
        let (read, write) = parse_relay_list([
            ("wss://both.example.com", None),
            ("wss://read.example.com", Some("read")),
            ("wss://write.example.com", Some("write")),
            ("wss://odd.example.com", Some("sometimes")),
            ("not a url", None),
            ("https://web.example.com", None),
            ("wss://both.example.com", None),
        ]);
        assert_eq!(
            urls(&read),
            vec![
                "wss://both.example.com",
                "wss://read.example.com",
                "wss://odd.example.com"
            ]
        );
        assert_eq!(
            urls(&write),
            vec![
                "wss://both.example.com",
                "wss://write.example.com",
                "wss://odd.example.com"
            ]
        );
    }

    #[test]
    fn user_relays_prefers_write_and_caps() {
        let relay = |i: usize| RelayUrl::parse(&format!("wss://r{i}.example.com")).unwrap();
        let write: Vec<RelayUrl> = (0..3).map(relay).collect();
        let read: Vec<RelayUrl> = (2..20).map(relay).collect();
        let out = user_relays(read, write);
        assert_eq!(out.len(), MAX_RELAYS_PER_USER);
        assert_eq!(out[..3], (0..3).map(relay).collect::<Vec<_>>()[..]);
        let unique: HashSet<_> = out.iter().collect();
        assert_eq!(unique.len(), out.len());
    }

    #[test]
    fn fresh_relays_skips_subscribed_and_dupes() {
        let a = RelayUrl::parse("wss://a.example.com").unwrap();
        let b = RelayUrl::parse("wss://b.example.com").unwrap();
        let subscribed: HashSet<RelayUrl> = [a.clone()].into_iter().collect();
        let fresh = fresh_relays(&subscribed, [a, b.clone(), b.clone()]);
        assert_eq!(fresh, vec![b]);
    }

    fn temp_ndb(prefix: &str) -> Ndb {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time went backwards")
            .as_nanos();
        let dir = std::path::PathBuf::from("target/test-dbs").join(format!("{prefix}-{nanos}"));
        std::fs::create_dir_all(&dir).expect("create test db dir");
        Ndb::new(&dir.to_string_lossy(), &nostrdb::Config::new()).expect("open ndb")
    }

    #[tokio::test]
    async fn stored_relay_lists_reads_newest_10002_from_ndb() {
        let ndb = temp_ndb("index-sync-10002");
        let keys = Keys::generate();
        let relay_list = |created_at: u64, tags: Vec<Tag>| {
            EventBuilder::new(Kind::RelayList, "")
                .tags(tags)
                .custom_created_at(Timestamp::from(created_at))
                .sign_with_keys(&keys)
                .expect("sign")
        };
        let r = |url: &str, marker: Option<&str>| {
            let mut parts = vec!["r".to_string(), url.to_string()];
            if let Some(m) = marker {
                parts.push(m.to_string());
            }
            Tag::parse(parts).expect("tag")
        };
        let old = relay_list(1_700_000_000, vec![r("wss://old.example.com", None)]);
        let new = relay_list(
            1_700_000_100,
            vec![
                r("wss://w.example.com", Some("write")),
                r("wss://r.example.com", Some("read")),
                r("bogus", None),
            ],
        );

        let ids = [old.id.to_bytes(), new.id.to_bytes()];
        let sub = ndb
            .subscribe(&[nostrdb::Filter::new().ids(ids.iter()).build()])
            .expect("subscribe");
        for ev in [&old, &new] {
            ndb.process_event(&ev.as_json()).expect("ingest");
        }
        let mut seen = 0;
        while seen < 2 {
            let got = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                ndb.wait_for_notes(sub, 2),
            )
            .await
            .expect("ingested before timeout")
            .expect("wait_for_notes");
            seen += got.len();
        }

        let u = IndexedUser {
            name: None,
            pubkey: keys.public_key().to_bytes(),
        };
        let lists = stored_relay_lists(&ndb, std::slice::from_ref(&u));
        let (at, relays) = lists.get(&u.pubkey).expect("relay list found");
        assert_eq!(*at, 1_700_000_100);
        assert_eq!(
            urls(relays),
            vec!["wss://w.example.com", "wss://r.example.com"]
        );

        let txn = Transaction::new(&ndb).expect("txn");
        let note = ndb.get_note_by_id(&txn, &new.id.to_bytes()).expect("note");
        let (read, write) = relays_from_10002(&note);
        assert_eq!(urls(&read), vec!["wss://r.example.com"]);
        assert_eq!(urls(&write), vec!["wss://w.example.com"]);
    }

    #[tokio::test]
    async fn new_relay_list_in_ndb_subscribes_its_relays() {
        let ndb = temp_ndb("index-sync-watch");
        let pool = Arc::new(RelayPool::new(Keys::generate(), &[]).await.expect("pool"));
        let keys = Keys::generate();
        let u = IndexedUser {
            name: None,
            pubkey: keys.public_key().to_bytes(),
        };
        let handle = spawn(ndb.clone(), pool.clone(), vec![u], &[]).expect("users → task");

        // Nothing configured, nothing stored: the pool starts empty.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(pool.relay_stats().await.1, 0);

        // Refused ports, so the test never touches the network.
        let list = EventBuilder::new(Kind::RelayList, "")
            .tags([
                Tag::parse(["r", "ws://127.0.0.1:1"]).unwrap(),
                Tag::parse(["r", "ws://127.0.0.1:2", "read"]).unwrap(),
            ])
            .sign_with_keys(&keys)
            .expect("sign");
        ndb.process_event(&list.as_json()).expect("ingest");

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while pool.relay_stats().await.1 < 2 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "relay list's relays never reached the pool"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        handle.abort();
    }
}

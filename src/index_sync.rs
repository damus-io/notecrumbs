//! Realtime sync for indexed users.
//!
//! Every indexed user (`Config::users`: the personal-mode owner, or the
//! gateway's users file) is kept live: their own events, and everything that
//! `#p`-tags them, are subscribed with `since = startup` on the configured
//! relays plus each user's NIP-65 relays. The subscriptions are declared on a
//! [`nostrdb_net::relay::sync::Session`], which owns the websockets, ingests
//! every event into nostrdb with its relay recorded as seen-on, and re-sends
//! the REQs whenever a relay reconnects. This module only decides what to
//! subscribe to, and where.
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
use nostr::prelude::RelayUrl;
use nostrdb::{Filter, Ndb, Note, Transaction};
use nostrdb_net::relay::sync::Session;
use std::collections::{HashMap, HashSet};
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

/// The live REQs for `users`, one per chunk of [`PUBKEYS_PER_FILTER`]
/// pubkeys, each carrying an *authored* filter (`authors`) and an
/// *interactions* filter (`#p`), both from `since`.
///
/// nostrdb filters are `!Send`, so callers build these where they use them
/// rather than holding them across an `.await`.
pub fn index_filters(users: &[IndexedUser], since: u64) -> Vec<Vec<Filter>> {
    let pubkeys: Vec<&[u8; 32]> = users.iter().map(|u| &u.pubkey).collect();
    pubkeys
        .chunks(PUBKEYS_PER_FILTER)
        .map(|chunk| {
            vec![
                Filter::new()
                    .authors(chunk.iter().copied())
                    .kinds(AUTHORED_KINDS.map(u64::from))
                    .since(since)
                    .build(),
                Filter::new()
                    .pubkeys(chunk.iter().copied())
                    .kinds(INTERACTION_KINDS.map(u64::from))
                    .since(since)
                    .build(),
            ]
        })
        .collect()
}

/// The id of chunk `chunk`'s live subscription. The same id is declared on
/// every relay: a [`Session`] keys subscriptions by (relay, id), so one id
/// per chunk keeps it short (NIP-01 caps ids at 64 chars) and makes
/// re-declaring a relay idempotent.
fn subscription_id(chunk: usize) -> String {
    format!("index-{chunk}")
}

/// Where index sync declares its live subscriptions: the [`Session`] in
/// production, a recorder in tests.
pub trait LiveSubs: Send + 'static {
    /// Upsert live subscription `id` on `relay`.
    fn set_live(&self, id: String, relay: &RelayUrl, filters: Vec<Filter>);
}

impl LiveSubs for Session {
    fn set_live(&self, id: String, relay: &RelayUrl, filters: Vec<Filter>) {
        // No history filters: backfill is a separate pass.
        self.set_subscription(id, relay.as_str(), filters, Vec::new());
    }
}

/// One NIP-65 `r` tag: `["r", url]` or `["r", url, marker]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelayTag<'a> {
    pub url: &'a str,
    /// `read`, `write`, or `None` for both.
    pub marker: Option<&'a str>,
}

/// A user's NIP-65 relay list, split by marker.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RelayList {
    /// Where they read: other people's mentions of them.
    pub read: Vec<RelayUrl>,
    /// Where they write: their own events.
    pub write: Vec<RelayUrl>,
}

/// The newest relay list a user has in nostrdb, reduced to the relays the
/// sync follows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredRelayList {
    /// `created_at` of the kind 10002 it came from, so only a newer one
    /// replaces it.
    pub created_at: u64,
    /// [`RelayList::sync_relays`] of that list.
    pub relays: Vec<RelayUrl>,
}

/// Split NIP-65 `r` tags into read and write relays. A marker-less tag (or
/// one with an unknown marker) counts as both; invalid URLs are dropped and
/// duplicates collapsed, keeping first order.
pub fn parse_relay_list<'a>(tags: impl IntoIterator<Item = RelayTag<'a>>) -> RelayList {
    let mut read = Vec::new();
    let mut write = Vec::new();
    for RelayTag { url, marker } in tags {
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
    RelayList { read, write }
}

/// The relay list of a kind 10002 note.
pub fn relays_from_10002(note: &Note) -> RelayList {
    parse_relay_list(note.tags().iter().filter_map(|tag| {
        if tag.count() < 2 || tag.get_str(0) != Some("r") {
            return None;
        }
        Some(RelayTag {
            url: tag.get_str(1)?,
            marker: tag.get_str(2),
        })
    }))
}

impl RelayList {
    /// The relays this user contributes to the sync: write relays first
    /// (where their own events live), then read relays, capped at
    /// [`MAX_RELAYS_PER_USER`].
    pub fn sync_relays(self) -> Vec<RelayUrl> {
        let mut out: Vec<RelayUrl> = Vec::new();
        for relay in self.write.into_iter().chain(self.read) {
            if out.len() == MAX_RELAYS_PER_USER {
                break;
            }
            if !out.contains(&relay) {
                out.push(relay);
            }
        }
        out
    }
}

/// The newest relay list each user has in nostrdb.
fn stored_relay_lists(
    ndb: &Ndb,
    users: &[IndexedUser],
) -> HashMap<[u8; 32], StoredRelayList> {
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
            lists.insert(
                user.pubkey,
                StoredRelayList {
                    created_at: result.note.created_at(),
                    relays: relays_from_10002(&result.note).sync_relays(),
                },
            );
        }
    }
    lists
}

/// Start realtime sync for `users` on `subs` (normally a [`Session`] over
/// the same `ndb`), which the task keeps alive. Returns `None` (and does
/// nothing) when there are no indexed users.
pub fn spawn<S: LiveSubs>(
    ndb: Ndb,
    subs: S,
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
    Some(tokio::spawn(run(ndb, subs, users, configured)))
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

/// Declare every chunk's live subscription on `relays` and record them as
/// subscribed.
fn subscribe_on(
    subs: &impl LiveSubs,
    users: &[IndexedUser],
    since: u64,
    relays: Vec<RelayUrl>,
    subscribed: &mut HashSet<RelayUrl>,
) {
    for relay in relays {
        for (chunk, filters) in index_filters(users, since).into_iter().enumerate() {
            subs.set_live(subscription_id(chunk), &relay, filters);
        }
        subscribed.insert(relay);
    }
    metrics::gauge!("notecrumbs_index_relays", subscribed.len() as f64);
}

async fn run<S: LiveSubs>(ndb: Ndb, subs: S, users: Vec<IndexedUser>, configured: Vec<RelayUrl>) {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());

    // Watch for relay list updates before reading the stored ones, so a list
    // that lands in between is still seen.
    let watch_filter = Filter::new()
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
        configured.into_iter().chain(
            lists
                .values()
                .flat_map(|stored| stored.relays.iter().cloned()),
        ),
    );
    subscribe_on(&subs, &users, since, initial, &mut subscribed);

    metrics::gauge!("notecrumbs_index_users", users.len() as f64);
    info!(
        users = users.len(),
        relays = subscribed.len(),
        subscriptions_per_relay = users.len().div_ceil(PUBKEYS_PER_FILTER),
        users_with_relay_lists = lists.len(),
        "index sync: live"
    );

    let Some(watch) = watch else {
        // Keep `subs` (the Session) alive: dropping it closes every relay.
        std::future::pending::<()>().await;
        return;
    };
    loop {
        let keys = match ndb.wait_for_notes(watch, 64).await {
            Ok(keys) => keys,
            Err(err) => {
                error!("index sync: relay list watch ended: {err}");
                std::future::pending::<()>().await;
                return;
            }
        };

        let mut candidates = Vec::new();
        if let Ok(txn) = Transaction::new(&ndb) {
            for key in keys {
                let Ok(note) = ndb.get_note_by_key(&txn, key) else {
                    continue;
                };
                let newer = lists
                    .get(note.pubkey())
                    .is_none_or(|stored| note.created_at() > stored.created_at);
                if !newer {
                    continue;
                }
                let relays = relays_from_10002(&note).sync_relays();
                candidates.extend(relays.iter().cloned());
                lists.insert(
                    *note.pubkey(),
                    StoredRelayList {
                        created_at: note.created_at(),
                        relays,
                    },
                );
            }
        }

        let fresh = fresh_relays(&subscribed, candidates);
        if !fresh.is_empty() {
            info!(new_relays = fresh.len(), "index sync: relay list update");
            subscribe_on(&subs, &users, since, fresh, &mut subscribed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::prelude::{EventBuilder, Keys, Kind, Tag, Timestamp};
    use nostr::util::JsonUtil;
    use std::sync::{Arc, Mutex};

    fn user() -> IndexedUser {
        IndexedUser {
            name: None,
            pubkey: Keys::generate().public_key().to_bytes(),
        }
    }

    fn json(filter: &Filter) -> serde_json::Value {
        serde_json::from_str(&filter.json().expect("filter json")).expect("parse filter json")
    }

    fn kinds_of(filter: &Filter) -> Vec<u64> {
        let mut kinds: Vec<u64> = json(filter)["kinds"]
            .as_array()
            .expect("kinds")
            .iter()
            .map(|k| k.as_u64().expect("kind"))
            .collect();
        kinds.sort();
        kinds
    }

    fn len_of(filter: &Filter, field: &str) -> usize {
        json(filter)
            .get(field)
            .and_then(|v| v.as_array())
            .map_or(0, |a| a.len())
    }

    fn sorted(kinds: &[u16]) -> Vec<u64> {
        let mut out: Vec<u64> = kinds.iter().copied().map(u64::from).collect();
        out.sort();
        out
    }

    #[test]
    fn index_filters_one_user() {
        let u = user();
        let reqs = index_filters(std::slice::from_ref(&u), 1_700_000_000);
        assert_eq!(reqs.len(), 1, "one chunk");
        let filters = &reqs[0];
        assert_eq!(filters.len(), 2);
        let pk = hex::encode(u.pubkey);

        let authored = &filters[0];
        assert_eq!(kinds_of(authored), sorted(&AUTHORED_KINDS));
        assert_eq!(json(authored)["authors"], serde_json::json!([pk]));
        assert_eq!(len_of(authored, "#p"), 0);
        assert_eq!(authored.since(), Some(1_700_000_000));

        let interactions = &filters[1];
        assert_eq!(kinds_of(interactions), sorted(&INTERACTION_KINDS));
        assert_eq!(len_of(interactions, "authors"), 0);
        assert_eq!(json(interactions)["#p"], serde_json::json!([pk]));
        assert_eq!(interactions.since(), Some(1_700_000_000));
    }

    #[test]
    fn index_filters_chunks_450_users() {
        let users: Vec<IndexedUser> = (0..450).map(|_| user()).collect();
        let reqs = index_filters(&users, 1);
        assert_eq!(reqs.len(), 3, "3 chunks of ≤ 200");
        let authors: Vec<usize> = reqs.iter().map(|r| len_of(&r[0], "authors")).collect();
        let p_tags: Vec<usize> = reqs.iter().map(|r| len_of(&r[1], "#p")).collect();
        assert_eq!(authors, vec![200, 200, 50]);
        assert_eq!(p_tags, vec![200, 200, 50]);
    }

    #[test]
    fn index_filters_no_users_no_filters() {
        assert!(index_filters(&[], 1).is_empty());
    }

    #[tokio::test]
    async fn index_filters_match_authored_and_tagging_notes() {
        let ndb = temp_ndb("index-sync-match");
        let owner = Keys::generate();
        let other = Keys::generate();
        let u = IndexedUser {
            name: None,
            pubkey: owner.public_key().to_bytes(),
        };
        let reqs = index_filters(std::slice::from_ref(&u), 0);
        let (authored, interactions) = (&reqs[0][0], &reqs[0][1]);

        let own_note = EventBuilder::text_note("mine")
            .sign_with_keys(&owner)
            .unwrap();
        let reply = EventBuilder::text_note("hi")
            .tags([Tag::public_key(owner.public_key())])
            .sign_with_keys(&other)
            .unwrap();
        let unrelated = EventBuilder::text_note("nope")
            .sign_with_keys(&other)
            .unwrap();
        let ids: Vec<[u8; 32]> = [&own_note, &reply, &unrelated]
            .iter()
            .map(|e| e.id.to_bytes())
            .collect();
        let sub = ndb
            .subscribe(&[Filter::new().ids(ids.iter()).build()])
            .expect("subscribe");
        for ev in [&own_note, &reply, &unrelated] {
            ndb.process_event(&ev.as_json()).expect("ingest");
        }
        wait_for(&ndb, sub, 3).await;

        let txn = Transaction::new(&ndb).unwrap();
        let note = |i: usize| ndb.get_note_by_id(&txn, &ids[i]).unwrap();
        assert!(authored.matches(&note(0)));
        assert!(!interactions.matches(&note(0)));
        assert!(interactions.matches(&note(1)));
        assert!(!authored.matches(&note(1)));
        assert!(!authored.matches(&note(2)) && !interactions.matches(&note(2)));
    }

    fn urls(relays: &[RelayUrl]) -> Vec<String> {
        relays.iter().map(|r| r.to_string()).collect()
    }

    #[test]
    fn parse_relay_list_markers() {
        let tag = |url, marker| RelayTag { url, marker };
        let list = parse_relay_list([
            tag("wss://both.example.com", None),
            tag("wss://read.example.com", Some("read")),
            tag("wss://write.example.com", Some("write")),
            tag("wss://odd.example.com", Some("sometimes")),
            tag("not a url", None),
            tag("https://web.example.com", None),
            tag("wss://both.example.com", None),
        ]);
        assert_eq!(
            urls(&list.read),
            vec![
                "wss://both.example.com",
                "wss://read.example.com",
                "wss://odd.example.com"
            ]
        );
        assert_eq!(
            urls(&list.write),
            vec![
                "wss://both.example.com",
                "wss://write.example.com",
                "wss://odd.example.com"
            ]
        );
    }

    #[test]
    fn sync_relays_prefers_write_and_caps() {
        let relay = |i: usize| RelayUrl::parse(&format!("wss://r{i}.example.com")).unwrap();
        let write: Vec<RelayUrl> = (0..3).map(relay).collect();
        let read: Vec<RelayUrl> = (2..20).map(relay).collect();
        let out = RelayList { read, write }.sync_relays();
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
        let stored = lists.get(&u.pubkey).expect("relay list found");
        assert_eq!(stored.created_at, 1_700_000_100);
        assert_eq!(
            urls(&stored.relays),
            vec!["wss://w.example.com", "wss://r.example.com"]
        );

        let txn = Transaction::new(&ndb).expect("txn");
        let note = ndb.get_note_by_id(&txn, &new.id.to_bytes()).expect("note");
        let list = relays_from_10002(&note);
        assert_eq!(urls(&list.read), vec!["wss://r.example.com"]);
        assert_eq!(urls(&list.write), vec!["wss://w.example.com"]);
    }

    async fn wait_for(ndb: &Ndb, sub: nostrdb::Subscription, n: usize) {
        let mut seen = 0;
        while seen < n {
            let got = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                ndb.wait_for_notes(sub, n as u32),
            )
            .await
            .expect("ingested before timeout")
            .expect("wait_for_notes");
            seen += got.len();
        }
    }

    /// Records every `set_live` call as `(id, relay)`.
    #[derive(Clone, Default)]
    struct Recorder(Arc<Mutex<Vec<(String, String)>>>);

    impl LiveSubs for Recorder {
        fn set_live(&self, id: String, relay: &RelayUrl, filters: Vec<Filter>) {
            assert_eq!(filters.len(), 2, "authored + interactions per REQ");
            self.0.lock().unwrap().push((id, relay.to_string()));
        }
    }

    impl Recorder {
        fn relays(&self) -> HashSet<String> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .map(|(_, r)| r.clone())
                .collect()
        }
    }

    #[tokio::test]
    async fn new_relay_list_in_ndb_subscribes_its_relays() {
        let ndb = temp_ndb("index-sync-watch");
        let subs = Recorder::default();
        let keys = Keys::generate();
        let u = IndexedUser {
            name: None,
            pubkey: keys.public_key().to_bytes(),
        };
        let handle = spawn(
            ndb.clone(),
            subs.clone(),
            vec![u],
            &["wss://configured.example.com".to_string()],
        )
        .expect("users → task");

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while subs.relays().is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "configured relay never subscribed"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(
            *subs.0.lock().unwrap(),
            vec![(
                "index-0".to_string(),
                "wss://configured.example.com".to_string()
            )]
        );

        let list = EventBuilder::new(Kind::RelayList, "")
            .tags([
                Tag::parse(["r", "wss://configured.example.com"]).unwrap(),
                Tag::parse(["r", "wss://w.example.com", "write"]).unwrap(),
                Tag::parse(["r", "wss://r.example.com", "read"]).unwrap(),
            ])
            .sign_with_keys(&keys)
            .expect("sign");
        ndb.process_event(&list.as_json()).expect("ingest");

        while subs.relays().len() < 3 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "relay list's relays never subscribed"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        // The already-subscribed configured relay isn't re-declared.
        assert_eq!(subs.0.lock().unwrap().len(), 3);
        handle.abort();
    }

    #[tokio::test]
    async fn session_against_unreachable_relay_is_harmless() {
        let ndb = temp_ndb("index-sync-session");
        let session = Session::new(ndb.clone());
        let u = user();
        // A refused port: the Session retries in the background, never panics.
        let relay = RelayUrl::parse("ws://127.0.0.1:1").unwrap();
        for (chunk, filters) in index_filters(std::slice::from_ref(&u), 0)
            .into_iter()
            .enumerate()
        {
            session.set_live(subscription_id(chunk), &relay, filters);
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        session.drop_subscription(subscription_id(0));
        // No history filters were declared, so there is nothing to settle.
        tokio::time::timeout(std::time::Duration::from_secs(5), session.wait_for_sync())
            .await
            .expect("wait_for_sync resolves with no backfills");
        drop(session);
    }
}

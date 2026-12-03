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
//! **History.** Each subscription also carries *history* filters, which
//! the Session backfills with NIP-77 negentropy against nostrdb: it diffs
//! what the relay holds with what nostrdb already has and pulls only the
//! missing ids, and re-runs the diff whenever the relay reconnects, so the
//! gap a disconnect leaves is filled too. The window is
//! [`history_filters`]: all of an indexed user's own authored events (no
//! `since`), and the last [`INTERACTION_HISTORY_SECS`] of interactions.
//! Serving never waits on it; one `info` line reports when a round settles.
//!
//! The Session has no fallback for a relay that doesn't speak NIP-77: it
//! logs the NOTICE and skips the filter, or gives up after its retries if
//! the relay never answers. relay.damus.io and nos.lol both reply
//! "negentropy disabled". So each round also pulls the same history with
//! one plain NIP-01 `REQ` per filter per relay, capped at
//! [`REQ_FALLBACK_LIMIT`] (the newest events), straight into nostrdb. On a
//! relay that does speak NIP-77 this re-sends at most that many events,
//! which nostrdb dedups. It runs once per round, not on reconnect: there the
//! live REQs, re-sent with `since = startup`, cover the gap. The fallback
//! is [`relay_req::req_backfill`], so a relay that rate-limits it is waited
//! out and resumed from the closed filter, not abandoned.
//!
//! Parents, quotes and the profiles of people who show up are not requested
//! here (that is the context backfill).
//!
//! **Relay routing.** Every filter is subscribed on the union of all relays
//! (configured ∪ every user's NIP-65 read and write relays), rather than
//! routing authored filters to write relays and interaction filters to read
//! relays. Filters are chunked across users, so per-relay routing would mean
//! one subscription per (user, relay) pair; the union costs a few redundant
//! events, which nostrdb dedups.

use crate::config::IndexedUser;
use crate::relay_req::{self, RelayBackoff};
use nostr::prelude::RelayUrl;
use nostr_sdk::async_utility::futures_util::StreamExt;
use nostrdb::{Filter, Ndb, Note, Transaction};
use nostrdb_net::relay::sync::Session;
use std::collections::HashSet;
use std::future::Future;
use std::sync::Arc;
use std::time::Instant;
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

/// How far back interactions are backfilled: one year.
///
/// An indexed user's own events are backfilled in full, since they are
/// the index and there are few of them. Mentions, replies, reactions and
/// zaps from everyone else grow with popularity and get stale, so they stop
/// at a year: enough that a recent note's page shows its replies and zap
/// totals, without pulling a popular account's whole history of reactions.
pub const INTERACTION_HISTORY_SECS: u64 = 365 * 24 * 60 * 60;

/// `limit` on each history filter's NIP-01 `REQ` fallback: strfry's default
/// maximum, so relays don't clamp it lower.
pub const REQ_FALLBACK_LIMIT: u64 = 500;

/// The live REQs for `users`, one per chunk of [`PUBKEYS_PER_FILTER`]
/// pubkeys, each carrying an *authored* filter (`authors`) and an
/// *interactions* filter (`#p`), both from `since`.
///
/// nostrdb filters are `!Send`, so callers build these where they use them
/// rather than holding them across an `.await`.
pub fn index_filters(users: &[IndexedUser], since: u64) -> Vec<Vec<Filter>> {
    chunked_filters(users, Some(since), Some(since))
}

/// The history the Session backfills for `users`, chunked exactly like
/// [`index_filters`] so chunk `i` of each goes in one subscription: every
/// authored event (no `since`), and interactions from
/// [`INTERACTION_HISTORY_SECS`] before `now`.
pub fn history_filters(users: &[IndexedUser], now: u64) -> Vec<Vec<Filter>> {
    chunked_filters(
        users,
        None,
        Some(now.saturating_sub(INTERACTION_HISTORY_SECS)),
    )
}

/// [`history_filters`] as wire JSON for the NIP-01 `REQ` fallback, each
/// capped at [`REQ_FALLBACK_LIMIT`], flattened across chunks.
pub fn history_req_filters(users: &[IndexedUser], now: u64) -> Vec<String> {
    history_filters(users, now)
        .iter()
        .flatten()
        .filter_map(|filter| {
            let mut json: serde_json::Value = serde_json::from_str(&filter.json().ok()?).ok()?;
            json["limit"] = REQ_FALLBACK_LIMIT.into();
            Some(json.to_string())
        })
        .collect()
}

/// The authored + interactions filter pair per chunk of
/// [`PUBKEYS_PER_FILTER`] pubkeys, each bounded below by its `since`.
fn chunked_filters(
    users: &[IndexedUser],
    authored_since: Option<u64>,
    interactions_since: Option<u64>,
) -> Vec<Vec<Filter>> {
    let with_since = |builder: nostrdb::FilterBuilder, since: Option<u64>| match since {
        Some(since) => builder.since(since).build(),
        None => builder.build(),
    };
    let pubkeys: Vec<&[u8; 32]> = users.iter().map(|u| &u.pubkey).collect();
    pubkeys
        .chunks(PUBKEYS_PER_FILTER)
        .map(|chunk| {
            vec![
                with_since(
                    Filter::new()
                        .authors(chunk.iter().copied())
                        .kinds(AUTHORED_KINDS.map(u64::from)),
                    authored_since,
                ),
                with_since(
                    Filter::new()
                        .pubkeys(chunk.iter().copied())
                        .kinds(INTERACTION_KINDS.map(u64::from)),
                    interactions_since,
                ),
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

/// Where index sync declares its subscriptions: the [`Session`] in
/// production, a recorder in tests.
pub trait IndexSubs: Send + Sync + 'static {
    /// Upsert subscription `id` on `relay`: a live REQ of `live`, and a
    /// negentropy backfill of `history`.
    fn declare(&self, id: String, relay: &RelayUrl, live: Vec<Filter>, history: Vec<Filter>);

    /// Resolve once every backfill declared so far has settled, whether it
    /// synced or gave up.
    fn settled(&self) -> impl Future<Output = ()> + Send;

    /// Pull `filters` (wire JSON) from `relay` with one NIP-01 `REQ` each,
    /// into `ndb`. Returns how many events arrived.
    fn fetch(
        &self,
        ndb: Ndb,
        relay: RelayUrl,
        filters: Vec<String>,
    ) -> impl Future<Output = usize> + Send + 'static;
}

/// The production [`IndexSubs`]: a [`Session`] for live subscriptions and
/// negentropy, and [`relay_req::req_backfill`] for the `REQ` fallback,
/// which honors relay rate limits through `backoff` (shared with context
/// backfill, since a relay's read budget is per client).
pub struct SessionSubs {
    pub session: Session,
    pub backoff: RelayBackoff,
}

impl IndexSubs for SessionSubs {
    fn declare(&self, id: String, relay: &RelayUrl, live: Vec<Filter>, history: Vec<Filter>) {
        self.session
            .set_subscription(id, relay.as_str(), live, history);
    }

    fn settled(&self) -> impl Future<Output = ()> + Send {
        self.session.wait_for_sync()
    }

    fn fetch(
        &self,
        ndb: Ndb,
        relay: RelayUrl,
        filters: Vec<String>,
    ) -> impl Future<Output = usize> + Send + 'static {
        let backoff = self.backoff.clone();
        async move {
            relay_req::req_backfill(ndb, relay, filters, backoff)
                .await
                .events
        }
    }
}

/// One NIP-65 `r` tag, borrowed from its note: `["r", url]` or
/// `["r", url, marker]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelayTag<'a> {
    pub url: &'a str,
    /// `read`, `write`, or `None` for both.
    pub marker: Option<&'a str>,
}

impl RelayTag<'_> {
    /// Whether the user writes here (their own events live here). A
    /// marker-less tag, or one with an unknown marker, counts as both read
    /// and write.
    pub fn is_write(&self) -> bool {
        self.marker != Some("read")
    }

    /// Whether the user reads here (other people's mentions of them).
    pub fn is_read(&self) -> bool {
        self.marker != Some("write")
    }
}

/// The `r` tags of a kind 10002 note, read in place: each `url` and
/// `marker` borrows the note's own bytes.
pub fn relay_tags<'a>(note: &Note<'a>) -> impl Iterator<Item = RelayTag<'a>> + Clone + 'a {
    note.tags().iter().filter_map(|tag| {
        if tag.count() < 2 || tag.get_str(0) != Some("r") {
            return None;
        }
        Some(RelayTag {
            url: tag.get_str(1)?,
            marker: tag.get_str(2),
        })
    })
}

/// The relay URLs a user's list contributes to the sync, still borrowed:
/// write relays first (where their own events live), then read-only ones,
/// each once, capped at [`MAX_RELAYS_PER_USER`].
///
/// Walks `tags` twice rather than collecting them. Anything that isn't a
/// `ws://`/`wss://` URL is skipped here so it can't take a slot; the full
/// parse happens in [`claim`], only for relays not yet subscribed.
/// Duplicates are matched on the trimmed string, so a URL spelled two ways
/// (`wss://a/` and `wss://a`) can take two slots and is then collapsed by
/// [`claim`].
pub fn select_sync_relays<'a>(
    tags: impl Iterator<Item = RelayTag<'a>> + Clone,
) -> impl Iterator<Item = &'a str> {
    let writes = tags.clone().filter(RelayTag::is_write);
    let read_only = tags.filter(|tag| tag.is_read() && !tag.is_write());
    let mut taken: [&str; MAX_RELAYS_PER_USER] = [""; MAX_RELAYS_PER_USER];
    let mut len = 0;
    writes
        .chain(read_only)
        .map(|tag| tag.url.trim())
        .filter(|url| url.starts_with("wss://") || url.starts_with("ws://"))
        .filter(move |url| {
            if len == MAX_RELAYS_PER_USER || taken[..len].contains(url) {
                return false;
            }
            taken[len] = url;
            len += 1;
            true
        })
        .take(MAX_RELAYS_PER_USER)
}

/// [`select_sync_relays`] of a kind 10002 note.
pub fn sync_relay_urls<'a>(note: &Note<'a>) -> impl Iterator<Item = &'a str> + 'a {
    select_sync_relays(relay_tags(note))
}

/// `pubkey`'s newest kind 10002 in nostrdb, read in place within `txn`:
/// one `authors=[pubkey] kinds=[10002] limit 1` lookup. (Not
/// `nostrdb_net::query_replaceable`: it groups by `d` tag, which a 10002
/// doesn't have.)
pub fn newest_relay_list<'a>(
    ndb: &Ndb,
    txn: &'a Transaction,
    pubkey: &[u8; 32],
) -> Option<Note<'a>> {
    let filter = Filter::new()
        .authors([pubkey])
        .kinds([RELAY_LIST_KIND as u64])
        .limit(1)
        .build();
    let results = ndb.query(txn, &[filter], 1).ok()?;
    results.into_iter().next().map(|result| result.note)
}

/// Start realtime sync for `users` on `subs` (normally a [`Session`] over
/// the same `ndb`), which the task keeps alive. Returns `None` (and does
/// nothing) when there are no indexed users.
pub fn spawn<S: IndexSubs>(
    ndb: Ndb,
    subs: S,
    users: Vec<IndexedUser>,
    relays: &[String],
) -> Option<JoinHandle<()>> {
    if users.is_empty() {
        return None;
    }
    Some(tokio::spawn(run(
        ndb,
        Arc::new(subs),
        users,
        relays.to_vec(),
    )))
}
/// Claim `url` for the sync: if it is a valid relay URL not yet in
/// `subscribed` (keyed without a trailing slash), record it there and return
/// it parsed, to hand to the [`Session`]. This is the one place a relay
/// list's URL becomes an owned [`RelayUrl`]; one already subscribed is
/// skipped before it is parsed.
fn claim(subscribed: &mut HashSet<String>, url: &str) -> Option<RelayUrl> {
    let url = url.trim();
    if subscribed.contains(url.trim_end_matches('/')) {
        return None;
    }
    let relay = RelayUrl::parse(url).ok()?;
    subscribed
        .insert(relay.as_str_without_trailing_slash().to_owned())
        .then_some(relay)
}

/// Declare every chunk's subscription (live from `since`, plus its history)
/// on `relays`.
fn subscribe_on(subs: &impl IndexSubs, users: &[IndexedUser], since: u64, relays: &[RelayUrl]) {
    for relay in relays {
        let live = index_filters(users, since);
        let history = history_filters(users, since);
        for (chunk, (live, history)) in live.into_iter().zip(history).enumerate() {
            subs.declare(subscription_id(chunk), relay, live, history);
        }
    }
}

/// Run a round's `REQ` fallback on `relays`, then wait for the Session's
/// negentropy backfills declared so far, and log one `info` line. Runs on
/// its own task: nothing waits for history.
fn backfill_round<S: IndexSubs>(
    subs: &Arc<S>,
    ndb: &Ndb,
    round: &'static str,
    users: &[IndexedUser],
    since: u64,
    relays: Vec<RelayUrl>,
) {
    let filters = history_req_filters(users, since);
    let (subs, ndb, users) = (subs.clone(), ndb.clone(), users.len());
    let started = Instant::now();
    tokio::spawn(async move {
        let relay_count = relays.len();
        let mut fetches = tokio::task::JoinSet::new();
        for relay in relays {
            fetches.spawn(subs.fetch(ndb.clone(), relay, filters.clone()));
        }
        // Poll the settle barrier right away, so it snapshots this round's
        // backfills rather than whatever a later round declared meanwhile.
        let (req_events, ()) = tokio::join!(
            async { fetches.join_all().await.into_iter().sum::<usize>() },
            subs.settled()
        );
        info!(
            round,
            users,
            relays = relay_count,
            req_events,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "index sync: history backfill settled"
        );
    });
}

async fn run<S: IndexSubs>(
    ndb: Ndb,
    subs: Arc<S>,
    users: Vec<IndexedUser>,
    configured: Vec<String>,
) {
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

    // The relays we have subscribed: the sync's own state. Relay lists stay
    // in nostrdb and are read in place whenever they're needed.
    let mut subscribed: HashSet<String> = HashSet::new();
    let mut initial: Vec<RelayUrl> = configured
        .iter()
        .filter_map(|url| claim(&mut subscribed, url))
        .collect();
    let mut users_with_relay_lists = 0;
    match Transaction::new(&ndb) {
        Ok(txn) => {
            for user in &users {
                let Some(list) = newest_relay_list(&ndb, &txn, &user.pubkey) else {
                    continue;
                };
                users_with_relay_lists += 1;
                initial
                    .extend(sync_relay_urls(&list).filter_map(|url| claim(&mut subscribed, url)));
            }
        }
        Err(err) => warn!("index sync: could not open a transaction to read relay lists: {err}"),
    }
    subscribe_on(&*subs, &users, since, &initial);
    metrics::gauge!("notecrumbs_index_relays", subscribed.len() as f64);
    backfill_round(&subs, &ndb, "startup", &users, since, initial);

    metrics::gauge!("notecrumbs_index_users", users.len() as f64);
    info!(
        users = users.len(),
        relays = subscribed.len(),
        subscriptions_per_relay = users.len().div_ceil(PUBKEYS_PER_FILTER),
        users_with_relay_lists,
        "index sync: live"
    );

    let Some(watch) = watch else {
        // Keep `subs` (the Session) alive: dropping it closes every relay.
        std::future::pending::<()>().await;
        return;
    };
    // One stream for the watch's whole life: `Ndb::wait_for_notes` would
    // unsubscribe after the first batch, so every update after it was missed.
    let mut watch = watch.stream(&ndb).notes_per_await(64);
    loop {
        let Some(keys) = watch.next().await else {
            error!("index sync: relay list watch ended");
            std::future::pending::<()>().await;
            return;
        };

        let mut fresh = Vec::new();
        if let Ok(txn) = Transaction::new(&ndb) {
            for key in keys {
                let Ok(note) = ndb.get_note_by_key(&txn, key) else {
                    continue;
                };
                // Only the author's newest list counts. If a newer revision
                // is already stored, this one is stale: it names relays they
                // have since dropped.
                let newest = newest_relay_list(&ndb, &txn, note.pubkey());
                if newest.and_then(|newest| newest.key()) != Some(key) {
                    continue;
                }
                fresh.extend(sync_relay_urls(&note).filter_map(|url| claim(&mut subscribed, url)));
            }
        }

        if !fresh.is_empty() {
            info!(new_relays = fresh.len(), "index sync: relay list update");
            subscribe_on(&*subs, &users, since, &fresh);
            metrics::gauge!("notecrumbs_index_relays", subscribed.len() as f64);
            backfill_round(&subs, &ndb, "relay list update", &users, since, fresh);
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
        assert!(history_filters(&[], 1).is_empty());
    }

    #[test]
    fn history_filters_one_user() {
        let u = user();
        let now = 1_700_000_000;
        let reqs = history_filters(std::slice::from_ref(&u), now);
        assert_eq!(reqs.len(), 1, "one chunk");
        let filters = &reqs[0];
        assert_eq!(filters.len(), 2);
        let pk = hex::encode(u.pubkey);

        let authored = &filters[0];
        assert_eq!(kinds_of(authored), sorted(&AUTHORED_KINDS));
        assert_eq!(json(authored)["authors"], serde_json::json!([pk]));
        assert_eq!(authored.since(), None, "own events: whole history");
        assert_eq!(authored.limit(), None);

        let interactions = &filters[1];
        assert_eq!(kinds_of(interactions), sorted(&INTERACTION_KINDS));
        assert_eq!(json(interactions)["#p"], serde_json::json!([pk]));
        assert_eq!(
            interactions.since(),
            Some(now - INTERACTION_HISTORY_SECS),
            "interactions: the last year"
        );
        assert_eq!(interactions.limit(), None);
    }

    #[test]
    fn history_filters_since_saturates_near_epoch() {
        let reqs = history_filters(&[user()], 5);
        assert_eq!(reqs[0][1].since(), Some(0));
    }

    #[test]
    fn history_req_filters_are_capped_history() {
        let now = 1_700_000_000;
        let reqs = history_req_filters(&[user()], now);
        assert_eq!(reqs.len(), 2);
        let parsed: Vec<serde_json::Value> = reqs
            .iter()
            .map(|r| serde_json::from_str(r).unwrap())
            .collect();
        for req in &parsed {
            assert_eq!(req["limit"], REQ_FALLBACK_LIMIT);
        }
        assert!(parsed[0].get("since").is_none());
        assert_eq!(parsed[1]["since"], now - INTERACTION_HISTORY_SECS);
    }

    #[test]
    fn history_filters_chunk_like_live() {
        let users: Vec<IndexedUser> = (0..450).map(|_| user()).collect();
        let live = index_filters(&users, 1_700_000_000);
        let history = history_filters(&users, 1_700_000_000);
        assert_eq!(history.len(), live.len());
        for (l, h) in live.iter().zip(&history) {
            assert_eq!(json(&l[0])["authors"], json(&h[0])["authors"]);
            assert_eq!(json(&l[1])["#p"], json(&h[1])["#p"]);
        }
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

    fn tag<'a>(url: &'a str, marker: Option<&'a str>) -> RelayTag<'a> {
        RelayTag { url, marker }
    }

    #[test]
    fn relay_tag_markers() {
        let both = tag("wss://a.example.com", None);
        assert!(both.is_read() && both.is_write(), "marker-less: both");
        let read = tag("wss://a.example.com", Some("read"));
        assert!(read.is_read() && !read.is_write());
        let write = tag("wss://a.example.com", Some("write"));
        assert!(!write.is_read() && write.is_write());
        let odd = tag("wss://a.example.com", Some("sometimes"));
        assert!(odd.is_read() && odd.is_write(), "unknown marker: both");
    }

    #[test]
    fn select_sync_relays_write_first_once_each() {
        let tags = [
            tag("wss://read.example.com", Some("read")),
            tag("wss://both.example.com", None),
            tag("wss://write.example.com", Some("write")),
            tag("wss://odd.example.com", Some("sometimes")),
            tag("not a url", None),
            tag("https://web.example.com", None),
            tag(" wss://both.example.com ", None),
            tag("wss://read.example.com", Some("read")),
        ];
        let selected: Vec<&str> = select_sync_relays(tags.into_iter()).collect();
        assert_eq!(
            selected,
            vec![
                "wss://both.example.com",
                "wss://write.example.com",
                "wss://odd.example.com",
                "wss://read.example.com",
            ]
        );
    }

    #[test]
    fn select_sync_relays_caps_with_write_relays_kept() {
        let urls: Vec<String> = (0..20).map(|i| format!("wss://r{i}.example.com")).collect();
        // Reads first in the list, writes last: the writes still win slots.
        let mut tags: Vec<RelayTag> = urls[3..].iter().map(|url| tag(url, Some("read"))).collect();
        tags.push(tag("bogus", Some("write")));
        tags.extend(urls[..3].iter().map(|url| tag(url, Some("write"))));
        let selected: Vec<&str> = select_sync_relays(tags.into_iter()).collect();
        assert_eq!(selected.len(), MAX_RELAYS_PER_USER);
        assert_eq!(
            selected[..3],
            [
                "wss://r0.example.com",
                "wss://r1.example.com",
                "wss://r2.example.com"
            ]
        );
        assert_eq!(selected[3], "wss://r3.example.com");
    }

    #[test]
    fn claim_parses_only_new_valid_relays() {
        let mut subscribed = HashSet::new();
        let a = claim(&mut subscribed, "wss://a.example.com").expect("new relay");
        assert_eq!(a.as_str_without_trailing_slash(), "wss://a.example.com");
        assert_eq!(
            claim(&mut subscribed, "wss://a.example.com"),
            None,
            "already subscribed"
        );
        assert_eq!(
            claim(&mut subscribed, "wss://a.example.com/"),
            None,
            "same relay, trailing slash"
        );
        assert_eq!(
            claim(&mut subscribed, "wss://A.example.com"),
            None,
            "same relay, host case"
        );
        assert_eq!(claim(&mut subscribed, "wss://"), None, "invalid");
        assert!(claim(&mut subscribed, "wss://b.example.com").is_some());
        assert_eq!(subscribed.len(), 2);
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

    fn relay_list_event(keys: &Keys, created_at: u64, tags: &[&[&str]]) -> nostr::Event {
        EventBuilder::new(Kind::RelayList, "")
            .tags(
                tags.iter()
                    .map(|t| Tag::parse(t.iter().copied()).expect("tag")),
            )
            .custom_created_at(Timestamp::from(created_at))
            .sign_with_keys(keys)
            .expect("sign")
    }

    #[tokio::test]
    async fn newest_relay_list_reads_newest_10002_in_place() {
        let ndb = temp_ndb("index-sync-10002");
        let keys = Keys::generate();
        let old = relay_list_event(&keys, 1_700_000_000, &[&["r", "wss://old.example.com"]]);
        let new = relay_list_event(
            &keys,
            1_700_000_100,
            &[
                &["r", "wss://r.example.com", "read"],
                &["r", "wss://w.example.com", "write"],
                &["r", "bogus"],
            ],
        );
        let ids = [old.id.to_bytes(), new.id.to_bytes()];
        let sub = ndb
            .subscribe(&[nostrdb::Filter::new().ids(ids.iter()).build()])
            .expect("subscribe");
        for ev in [&old, &new] {
            ndb.process_event(&ev.as_json()).expect("ingest");
        }
        wait_for(&ndb, sub, 2).await;

        let txn = Transaction::new(&ndb).expect("txn");
        let list =
            newest_relay_list(&ndb, &txn, &keys.public_key().to_bytes()).expect("relay list found");
        assert_eq!(list.created_at(), 1_700_000_100);
        assert_eq!(list.id(), &new.id.to_bytes());
        assert_eq!(
            relay_tags(&list).collect::<Vec<_>>(),
            vec![
                tag("wss://r.example.com", Some("read")),
                tag("wss://w.example.com", Some("write")),
                tag("bogus", None),
            ]
        );
        assert_eq!(
            sync_relay_urls(&list).collect::<Vec<_>>(),
            vec!["wss://w.example.com", "wss://r.example.com"]
        );
        assert!(newest_relay_list(&ndb, &txn, &Keys::generate().public_key().to_bytes()).is_none());
    }

    /// Wait until `n` notes on `sub` have committed. (Not a loop over
    /// `Ndb::wait_for_notes`: it unsubscribes after one batch.)
    async fn wait_for(ndb: &Ndb, sub: nostrdb::Subscription, n: usize) {
        ndb.wait_for_all_notes_within(sub, n as u32, std::time::Duration::from_secs(5))
            .await
            .expect("ingested before timeout");
    }

    /// Records every `declare` call as `(id, relay)`, and counts `settled`
    /// waits (which resolve at once).
    #[derive(Clone, Default)]
    struct Recorder {
        declared: Arc<Mutex<Vec<(String, String)>>>,
        settles: Arc<Mutex<usize>>,
        fetched: Arc<Mutex<Vec<String>>>,
    }

    impl IndexSubs for Recorder {
        fn declare(&self, id: String, relay: &RelayUrl, live: Vec<Filter>, history: Vec<Filter>) {
            assert_eq!(live.len(), 2, "authored + interactions per REQ");
            assert_eq!(history.len(), 2, "authored + interactions history");
            assert!(live.iter().all(|f| f.since().is_some()));
            assert_eq!(history[0].since(), None, "authored history unbounded");
            assert!(history[1].since() < live[1].since());
            self.declared.lock().unwrap().push((id, relay.to_string()));
        }

        fn settled(&self) -> impl Future<Output = ()> + Send {
            *self.settles.lock().unwrap() += 1;
            std::future::ready(())
        }

        fn fetch(
            &self,
            _ndb: Ndb,
            relay: RelayUrl,
            filters: Vec<String>,
        ) -> impl Future<Output = usize> + Send + 'static {
            assert_eq!(filters.len(), 2, "authored + interactions REQs");
            self.fetched.lock().unwrap().push(relay.to_string());
            std::future::ready(0)
        }
    }

    impl Recorder {
        fn relays(&self) -> HashSet<String> {
            self.declared
                .lock()
                .unwrap()
                .iter()
                .map(|(_, r)| r.clone())
                .collect()
        }

        fn settles(&self) -> usize {
            *self.settles.lock().unwrap()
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
            *subs.declared.lock().unwrap(),
            vec![(
                "index-0".to_string(),
                "wss://configured.example.com".to_string()
            )]
        );

        let list = relay_list_event(
            &keys,
            1_700_000_100,
            &[
                &["r", "wss://configured.example.com/"],
                &["r", "wss://w.example.com", "write"],
                &["r", "wss://r.example.com", "read"],
            ],
        );
        ndb.process_event(&list.as_json()).expect("ingest");

        while subs.relays().len() < 3 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "relay list's relays never subscribed"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        // The already-subscribed configured relay isn't re-declared.
        assert_eq!(subs.declared.lock().unwrap().len(), 3);
        // One settle wait for the startup round, one for the update.
        while subs.settles() < 2 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "settle waits: {}",
                subs.settles()
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        // Each newly subscribed relay got the REQ fallback exactly once.
        let mut fetched = subs.fetched.lock().unwrap().clone();
        fetched.sort();
        assert_eq!(
            fetched,
            vec![
                "wss://configured.example.com",
                "wss://r.example.com",
                "wss://w.example.com"
            ]
        );

        // An older revision arriving late is stale: its relay is never
        // subscribed. A newer one after it is, which also shows the stale
        // one was already passed over.
        let stale = relay_list_event(&keys, 1_700_000_000, &[&["r", "wss://stale.example.com"]]);
        ndb.process_event(&stale.as_json()).expect("ingest");
        let newer = relay_list_event(&keys, 1_700_000_200, &[&["r", "wss://later.example.com"]]);
        ndb.process_event(&newer.as_json()).expect("ingest");
        while !subs.relays().contains("wss://later.example.com") {
            assert!(
                tokio::time::Instant::now() < deadline,
                "newer relay list's relay never subscribed"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            !subs.relays().contains("wss://stale.example.com"),
            "stale revision's relay subscribed: {:?}",
            subs.relays()
        );
        assert_eq!(subs.declared.lock().unwrap().len(), 4);
        handle.abort();
    }

    #[tokio::test]
    async fn session_against_unreachable_relay_is_harmless() {
        let ndb = temp_ndb("index-sync-session");
        let session = SessionSubs {
            session: Session::new(ndb.clone()),
            backoff: RelayBackoff::new(),
        };
        let u = user();
        // A refused port: the Session retries in the background, never panics.
        let relay = RelayUrl::parse("ws://127.0.0.1:1").unwrap();
        let users = std::slice::from_ref(&u);
        let live = index_filters(users, 1_700_000_000);
        let history = history_filters(users, 1_700_000_000);
        for (chunk, (live, history)) in live.into_iter().zip(history).enumerate() {
            session.declare(subscription_id(chunk), &relay, live, history);
        }
        // The backfill's refused connects give up after the Session's
        // retries (~3s of backoff), and that counts as settled.
        tokio::time::timeout(std::time::Duration::from_secs(30), session.settled())
            .await
            .expect("settled resolves once the failing backfill gives up");
        session.session.drop_subscription(subscription_id(0));
        drop(session);
    }
}

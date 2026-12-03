//! Context backfill for indexed users.
//!
//! Index sync ([`crate::index_sync`]) brings in the indexed users' own notes
//! and everything that tags them, but their pages need more than that: the
//! notes they reply to and quote, the kind 0 profile of every author who
//! shows up, and the indexed users' follows' profiles. In personal mode
//! nothing is fetched on request, so this module fills that context in ahead
//! of time, in every mode.
//!
//! **What triggers it.** A local nostrdb subscription on the same history
//! filters index sync backfills ([`index_sync::history_filters`]), opened
//! before index sync starts so every note it ingests is seen here, plus one
//! startup pass over what ndb already holds for each user (the newest
//! [`STARTUP_NOTES_PER_USER`] authored and the newest as many interactions,
//! and their newest contact list), so a db synced before this existed gets
//! its context too.
//!
//! **Batching.** A cold start ingests on the order of ten thousand notes in
//! half a minute, so notes are gathered for up to [`BATCH_WINDOW`] or
//! [`BATCH_MAX_NOTES`] notes, whichever comes first, and batches run one at
//! a time. For each batch, [`batch_unknowns`] collects what is missing
//! ([`UnknownIds::collect_note_context`], plus the follows of an indexed
//! user's newest kind 3), and [`render::fetch_unknowns_from`] fetches it in
//! filters of at most [`IDS_PER_FETCH`] ids. A second pass over the same
//! notes picks up what the first made findable: the authors of the parents
//! and quotes that just arrived.
//!
//! Every id is requested once per process (until [`TRIED_MAX`] ids have
//! been tried, when the record starts over), so a thread with a root no
//! relay has doesn't re-request it with every reply.

use crate::config::IndexedUser;
use crate::index_sync::{self, AUTHORED_KINDS, INTERACTION_KINDS};
use crate::relay_pool::RelayPool;
use crate::render;
use crate::unknowns::{UnknownId, UnknownIds};
use nostr::RelayUrl;
use nostr_sdk::async_utility::futures_util::StreamExt;
use nostrdb::{Filter, Ndb, Note, NoteKey, Subscription, Transaction};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

/// How long a batch waits for more notes after its first one arrives.
pub const BATCH_WINDOW: Duration = Duration::from_secs(2);

/// Notes per batch: a batch is cut at this many even inside its window.
pub const BATCH_MAX_NOTES: usize = 100;

/// How many of each indexed user's newest notes, and of the newest notes
/// tagging them, the startup pass covers.
pub const STARTUP_NOTES_PER_USER: usize = 500;

/// Ids per fetch, so a follow list of thousands doesn't become one filter
/// relays reject.
pub const IDS_PER_FETCH: usize = 200;

/// Relay hints a batch adds to the configured relays. Hints come from
/// strangers' notes and each one joins the relay pool for good, so a batch
/// takes only a few.
const MAX_HINT_RELAYS: usize = 4;

/// Collect-and-fetch passes per batch: the first fetches parents, quotes
/// and profiles; the second, the profiles of the parents and quotes that
/// just arrived.
const FETCH_PASSES: usize = 2;

/// Ids remembered as already requested before the record starts over.
const TRIED_MAX: usize = 100_000;

/// Start context backfill for `users`, fetching through `pool`. Subscribes
/// to ndb synchronously, so call this *before* [`index_sync::spawn`] to see
/// every note it brings in. `None` (and nothing started) when there are no
/// users or the subscription fails.
pub fn spawn(ndb: Ndb, pool: Arc<RelayPool>, users: Vec<IndexedUser>) -> Option<JoinHandle<()>> {
    if users.is_empty() {
        return None;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let filters: Vec<Filter> = index_sync::history_filters(&users, now)
        .into_iter()
        .flatten()
        .collect();
    let sub = match ndb.subscribe(&filters) {
        Ok(sub) => sub,
        Err(err) => {
            error!("context backfill: can't subscribe to indexed notes, no context will be fetched: {err}");
            return None;
        }
    };
    drop(filters);

    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(pump(ndb.clone(), sub, tx));
    Some(tokio::spawn(run(ndb, pool, users, rx)))
}

/// Move newly ingested note keys from the ndb subscription onto `tx`,
/// promptly, so the subscription's queue never backs up while a batch is
/// fetching.
async fn pump(ndb: Ndb, sub: Subscription, tx: UnboundedSender<Vec<NoteKey>>) {
    // One stream for the subscription's whole life: `Ndb::wait_for_notes`
    // would unsubscribe after the first batch.
    let mut stream = sub.stream(&ndb).notes_per_await(BATCH_MAX_NOTES as u32);
    while let Some(keys) = stream.next().await {
        if tx.send(keys).is_err() {
            return;
        }
    }
    error!("context backfill: note subscription ended");
}

async fn run(
    ndb: Ndb,
    pool: Arc<RelayPool>,
    users: Vec<IndexedUser>,
    mut rx: UnboundedReceiver<Vec<NoteKey>>,
) {
    let indexed: HashSet<[u8; 32]> = users.iter().map(|u| u.pubkey).collect();
    let mut tried = HashSet::new();

    let started = Instant::now();
    let startup = startup_keys(&ndb, &users);
    let mut requested = 0;
    for batch in startup.chunks(BATCH_MAX_NOTES) {
        requested += backfill_batch(&ndb, &pool, &indexed, &mut tried, batch).await;
    }
    info!(
        notes = startup.len(),
        requested,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "context backfill: startup pass done"
    );

    while let Some(batch) = next_batch(&mut rx).await {
        backfill_batch(&ndb, &pool, &indexed, &mut tried, &batch).await;
    }
}

/// The next batch from `rx`: wait for a first set of keys, then take more
/// until [`BATCH_WINDOW`] has passed or [`BATCH_MAX_NOTES`] are in hand.
/// `None` once the sender is gone and everything has been taken.
async fn next_batch(rx: &mut UnboundedReceiver<Vec<NoteKey>>) -> Option<Vec<NoteKey>> {
    let mut batch = rx.recv().await?;
    let deadline = tokio::time::Instant::now() + BATCH_WINDOW;
    while batch.len() < BATCH_MAX_NOTES {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Some(more)) => batch.extend(more),
            Ok(None) | Err(_) => break,
        }
    }
    Some(batch)
}

/// Fetch the context of the notes at `keys`, skipping ids in `tried` and
/// recording the rest there. Returns how many ids were requested.
async fn backfill_batch(
    ndb: &Ndb,
    pool: &Arc<RelayPool>,
    indexed: &HashSet<[u8; 32]>,
    tried: &mut HashSet<UnknownId>,
    keys: &[NoteKey],
) -> usize {
    let mut requested = 0;
    for _ in 0..FETCH_PASSES {
        let mut unknowns = match Transaction::new(ndb) {
            Ok(txn) => batch_unknowns(ndb, &txn, keys, indexed),
            Err(err) => {
                warn!("context backfill: {err}");
                break;
            }
        };
        if tried.len() > TRIED_MAX {
            tried.clear();
        }
        unknowns.retain(|id| tried.insert(id.clone()));
        if unknowns.is_empty() {
            break;
        }
        requested += unknowns.ids_len();

        let targets = fetch_targets(pool.default_relays(), &unknowns);
        for chunk in unknowns.split(IDS_PER_FETCH) {
            if let Err(err) = render::fetch_unknowns_from(pool, ndb, chunk, targets.clone()).await {
                warn!("context backfill: fetch failed: {err}");
            }
        }
    }
    metrics::counter!(
        "notecrumbs_context_backfill_requested_total",
        requested as u64
    );
    debug!(notes = keys.len(), requested, "context backfill: batch");
    requested
}

/// The configured relays, plus up to [`MAX_HINT_RELAYS`] of the relay hints
/// `unknowns` carries. Unlike [`render::fetch_unknowns`], hints add to the
/// configured relays rather than replace them: a batch mixes many notes,
/// and one note's hint says nothing about where the rest live.
fn fetch_targets(configured: &[RelayUrl], unknowns: &UnknownIds) -> Vec<RelayUrl> {
    let mut targets = configured.to_vec();
    let mut hints: Vec<RelayUrl> = unknowns
        .relay_hints()
        .into_iter()
        .filter(|hint| !configured.contains(hint))
        .collect();
    hints.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    targets.extend(hints.into_iter().take(MAX_HINT_RELAYS));
    targets
}

/// What the notes at `keys` need that ndb doesn't have: each note's
/// context ([`UnknownIds::collect_note_context`]: author, reply parents,
/// mentions, quotes), and, for an indexed user's newest contact list, the
/// profile of everyone they follow.
pub fn batch_unknowns(
    ndb: &Ndb,
    txn: &Transaction,
    keys: &[NoteKey],
    indexed: &HashSet<[u8; 32]>,
) -> UnknownIds {
    let mut unknowns = UnknownIds::new();
    for &key in keys {
        let Ok(note) = ndb.get_note_by_key(txn, key) else {
            continue;
        };
        unknowns.collect_note_context(ndb, txn, &note);
        if note.kind() == CONTACTS_KIND
            && indexed.contains(note.pubkey())
            && is_newest_contact_list(ndb, txn, &note)
        {
            collect_follows(ndb, txn, &note, &mut unknowns);
        }
    }
    unknowns
}

const CONTACTS_KIND: u32 = 3;

/// Whether `contacts` is its author's newest kind 3 in ndb. An older list
/// arriving from history says nothing about whom they follow now.
fn is_newest_contact_list(ndb: &Ndb, txn: &Transaction, contacts: &Note) -> bool {
    let filter = Filter::new()
        .authors([contacts.pubkey()])
        .kinds([CONTACTS_KIND as u64])
        .limit(1)
        .build();
    ndb.query(txn, &[filter], 1)
        .ok()
        .and_then(|results| results.into_iter().next())
        .is_some_and(|newest| newest.note.id() == contacts.id())
}

/// Every followed pubkey (`p` tag) in `contacts` that has no profile in ndb.
fn collect_follows(ndb: &Ndb, txn: &Transaction, contacts: &Note, unknowns: &mut UnknownIds) {
    for tag in contacts.tags() {
        if tag.count() < 2 || tag.get_str(0) != Some("p") {
            continue;
        }
        if let Some(pk) = tag.get_id(1) {
            unknowns.add_profile_if_missing(ndb, txn, pk);
        }
    }
}

/// The notes the startup pass covers, deduped: per user, the newest
/// [`STARTUP_NOTES_PER_USER`] authored notes, the newest contact list, and
/// the newest [`STARTUP_NOTES_PER_USER`] notes tagging them.
fn startup_keys(ndb: &Ndb, users: &[IndexedUser]) -> Vec<NoteKey> {
    let txn = match Transaction::new(ndb) {
        Ok(txn) => txn,
        Err(err) => {
            warn!("context backfill: startup pass skipped: {err}");
            return Vec::new();
        }
    };
    let limit = STARTUP_NOTES_PER_USER as u64;
    let mut seen = HashSet::new();
    let mut keys = Vec::new();
    for user in users {
        let pk = [&user.pubkey];
        let filters = [
            Filter::new()
                .authors(pk)
                .kinds(AUTHORED_KINDS.map(u64::from))
                .limit(limit)
                .build(),
            Filter::new()
                .authors(pk)
                .kinds([CONTACTS_KIND as u64])
                .limit(1)
                .build(),
            Filter::new()
                .pubkeys(pk)
                .kinds(INTERACTION_KINDS.map(u64::from))
                .limit(limit)
                .build(),
        ];
        for filter in filters {
            let Ok(results) = ndb.query(&txn, &[filter], STARTUP_NOTES_PER_USER as i32) else {
                continue;
            };
            for result in results {
                if seen.insert(result.note_key) {
                    keys.push(result.note_key);
                }
            }
        }
    }
    keys
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::prelude::{EventBuilder, Keys, Kind, Metadata, Tag};
    use nostr::util::JsonUtil;
    use nostr::Event;

    fn temp_ndb(prefix: &str) -> Ndb {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time went backwards")
            .as_nanos();
        let dir = std::path::PathBuf::from("target/test-dbs").join(format!("{prefix}-{nanos}"));
        std::fs::create_dir_all(&dir).expect("create test db dir");
        Ndb::new(&dir.to_string_lossy(), &nostrdb::Config::new()).expect("open ndb")
    }

    /// Ingest `events` and wait until all of them are queryable. Returns
    /// their note keys, in order.
    async fn ingest(ndb: &Ndb, events: &[&Event]) -> Vec<NoteKey> {
        let ids: Vec<[u8; 32]> = events.iter().map(|e| e.id.to_bytes()).collect();
        let sub = ndb
            .subscribe(&[Filter::new().ids(ids.iter()).build()])
            .expect("subscribe");
        let mut stream = sub.stream(ndb);
        for ev in events {
            ndb.process_event(&ev.as_json()).expect("ingest");
        }
        stream
            .wait_for_notes(events.len(), Duration::from_secs(5))
            .await
            .expect("ingested before timeout");
        let txn = Transaction::new(ndb).unwrap();
        ids.iter()
            .map(|id| ndb.get_notekey_by_id(&txn, id).expect("note key"))
            .collect()
    }

    fn profile(keys: &Keys) -> Event {
        EventBuilder::metadata(&Metadata::new().name("someone"))
            .sign_with_keys(keys)
            .unwrap()
    }

    fn tag(parts: &[&str]) -> Tag {
        Tag::parse(parts.iter().copied()).expect("tag")
    }

    fn sorted(unknowns: &UnknownIds) -> Vec<String> {
        let mut out: Vec<String> = unknowns
            .ids()
            .map(|id| match id {
                UnknownId::NoteId(id) => format!("note:{}", hex::encode(id)),
                UnknownId::Profile(pk) => format!("profile:{}", hex::encode(pk)),
            })
            .collect();
        out.sort();
        out
    }

    #[tokio::test]
    async fn batch_unknowns_finds_missing_parents_quotes_and_profiles() {
        let ndb = temp_ndb("backfill-batch");
        let alice = Keys::generate(); // has a profile
        let bob = Keys::generate(); // has none
        let missing_parent = [0x11u8; 32];
        let missing_quote = [0x22u8; 32];

        let alice_profile = profile(&alice);
        let present_parent = EventBuilder::text_note("hello")
            .sign_with_keys(&alice)
            .unwrap();
        let reply_to_missing = EventBuilder::text_note("re: something gone")
            .tags([tag(&["e", &hex::encode(missing_parent), "", "root"])])
            .sign_with_keys(&bob)
            .unwrap();
        let quote_of_missing = EventBuilder::text_note("look at this")
            .tags([tag(&["q", &hex::encode(missing_quote)])])
            .sign_with_keys(&alice)
            .unwrap();
        let reply_to_present = EventBuilder::text_note("hi alice")
            .tags([tag(&["e", &present_parent.id.to_hex(), "", "root"])])
            .sign_with_keys(&alice)
            .unwrap();

        let keys = ingest(
            &ndb,
            &[
                &alice_profile,
                &present_parent,
                &reply_to_missing,
                &quote_of_missing,
                &reply_to_present,
            ],
        )
        .await;

        let txn = Transaction::new(&ndb).unwrap();
        let unknowns = batch_unknowns(&ndb, &txn, &keys[2..], &HashSet::new());
        let mut expected = vec![
            format!("note:{}", hex::encode(missing_parent)),
            format!("note:{}", hex::encode(missing_quote)),
            format!("profile:{}", bob.public_key().to_hex()),
        ];
        expected.sort();
        assert_eq!(sorted(&unknowns), expected);
    }

    #[tokio::test]
    async fn batch_unknowns_fetches_indexed_users_follows() {
        let ndb = temp_ndb("backfill-follows");
        let owner = Keys::generate();
        let follows: Vec<Keys> = (0..3).map(|_| Keys::generate()).collect();

        let owner_profile = profile(&owner);
        let known_profile = profile(&follows[0]);
        let contacts = EventBuilder::new(Kind::ContactList, "")
            .tags(follows.iter().map(|k| Tag::public_key(k.public_key())))
            .sign_with_keys(&owner)
            .unwrap();
        let keys = ingest(&ndb, &[&owner_profile, &known_profile, &contacts]).await;
        let contacts_key = &keys[2..];

        let txn = Transaction::new(&ndb).unwrap();
        let indexed: HashSet<[u8; 32]> = [owner.public_key().to_bytes()].into();
        let unknowns = batch_unknowns(&ndb, &txn, contacts_key, &indexed);
        let mut expected: Vec<String> = follows[1..]
            .iter()
            .map(|k| format!("profile:{}", k.public_key().to_hex()))
            .collect();
        expected.sort();
        assert_eq!(sorted(&unknowns), expected, "2 follows lack a profile");

        // Someone else's follows aren't ours to fetch.
        let unknowns = batch_unknowns(&ndb, &txn, contacts_key, &HashSet::new());
        assert!(unknowns.is_empty());
    }

    #[tokio::test]
    async fn batch_unknowns_ignores_stale_contact_lists() {
        let ndb = temp_ndb("backfill-stale-follows");
        let owner = Keys::generate();
        let old_follow = Keys::generate();
        let contact_list = |created_at: u64, follow: &Keys| {
            EventBuilder::new(Kind::ContactList, "")
                .tags([Tag::public_key(follow.public_key())])
                .custom_created_at(nostr::Timestamp::from(created_at))
                .sign_with_keys(&owner)
                .unwrap()
        };
        let old = contact_list(1_700_000_000, &old_follow);
        let new = contact_list(1_700_000_100, &owner);
        let keys = ingest(&ndb, &[&profile(&owner), &old, &new]).await;

        let txn = Transaction::new(&ndb).unwrap();
        let indexed: HashSet<[u8; 32]> = [owner.public_key().to_bytes()].into();
        let unknowns = batch_unknowns(&ndb, &txn, &keys[1..2], &indexed);
        assert!(unknowns.is_empty(), "an older contact list is skipped");
    }

    #[tokio::test]
    async fn next_batch_gathers_until_sender_closes() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(vec![NoteKey::new(1)]).unwrap();
        tx.send(vec![NoteKey::new(2), NoteKey::new(3)]).unwrap();
        drop(tx);
        let batch = next_batch(&mut rx).await.expect("a batch");
        assert_eq!(
            batch,
            vec![NoteKey::new(1), NoteKey::new(2), NoteKey::new(3)]
        );
        assert!(next_batch(&mut rx).await.is_none());
    }

    #[tokio::test]
    async fn next_batch_cuts_at_max_notes() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let keys = |from: u64| (from..from + 60).map(NoteKey::new).collect::<Vec<_>>();
        tx.send(keys(0)).unwrap();
        tx.send(keys(60)).unwrap();
        tx.send(keys(120)).unwrap();
        drop(tx);
        let batch = next_batch(&mut rx).await.expect("a batch");
        assert_eq!(batch.len(), 120, "stops once it has {BATCH_MAX_NOTES}");
        let rest = next_batch(&mut rx).await.expect("the rest");
        assert_eq!(rest.len(), 60);
    }

    #[test]
    fn fetch_targets_adds_a_few_hints_to_configured() {
        let ndb = temp_ndb("backfill-targets");
        let txn = Transaction::new(&ndb).unwrap();
        let relay = |name: &str| RelayUrl::parse(&format!("wss://{name}.example.com")).unwrap();
        let configured = vec![relay("a"), relay("b")];
        assert_eq!(
            fetch_targets(&configured, &UnknownIds::new()),
            configured,
            "no hints: configured only"
        );

        let mut unknowns = UnknownIds::new();
        for (i, hint) in ["h5", "a", "h1", "h4", "h2", "h3", "h0"].iter().enumerate() {
            unknowns.add_note_if_missing(&ndb, &txn, &[i as u8; 32], [relay(hint)]);
        }
        let mut expected = configured.clone();
        expected.extend(["h0", "h1", "h2", "h3"].map(relay));
        assert_eq!(fetch_targets(&configured, &unknowns), expected);
    }
}

//! Context backfill for indexed users.
//!
//! Index sync ([`crate::index_sync`]) brings in the indexed users' own notes
//! and everything that tags them, but their pages need more than that: the
//! notes they reply to and quote, and the kind 0 profile of every author
//! who shows up. In personal mode nothing is fetched on request, so this
//! module fills that context in ahead of time, in every mode.
//!
//! **What triggers it.** A local nostrdb subscription on the same history
//! filters index sync backfills ([`index_sync::history_filters`]), opened
//! before index sync starts so every note it ingests is seen here, plus one
//! startup pass over what ndb already holds for each user (the newest
//! [`STARTUP_NOTES_PER_USER`] authored and the newest as many
//! interactions), so a db synced before this existed gets its context too.
//!
//! **Batching.** A cold start ingests on the order of ten thousand notes in
//! half a minute, so notes are gathered for up to [`BATCH_WINDOW`] or
//! [`BATCH_MAX_NOTES`] notes, whichever comes first, and batches run one at
//! a time, starting at least [`BATCH_GAP`] apart so a backlog doesn't turn
//! into back-to-back reads from the same relays. For each batch,
//! [`batch_unknowns`] collects what is missing
//! ([`UnknownIds::collect_note_context`]), and a [`RelayReq`] per target
//! relay fetches it in filters of at most [`IDS_PER_FETCH`] ids, all relays
//! at once. The configured relays' connections stay open between batches;
//! a hint relay's lasts one batch. A second pass over the same notes picks up what
//! the first made findable: the authors of the parents and quotes that just
//! arrived.
//!
//! **Rate limits.** A relay that rate-limits a fetch is held in the
//! [`RelayBackoff`] shared with index sync's `REQ` fallback, and batches
//! skip it until the hold runs out rather than wait, so the other relays
//! keep answering. An id counts as tried only once some relay has answered
//! its filter with `EOSE`. When no relay did (each was held, closed it, or
//! timed out), its ids stay untried and the batch runs again after
//! [`RETRY_DELAY`], up to [`MAX_BATCH_RETRIES`] times.
//!
//! An answered id is requested once per process (until [`TRIED_MAX`] ids
//! have been tried, when the record starts over), so a thread with a root
//! no relay has doesn't re-request it with every reply.

use crate::config::IndexedUser;
use crate::index_sync::{self, AUTHORED_KINDS, INTERACTION_KINDS};
use crate::relay_req::{RelayBackoff, RelayReq};
use crate::unknowns::{UnknownId, UnknownIds};
use nostr::RelayUrl;
use nostr_sdk::async_utility::futures_util::{future::join_all, StreamExt};
use nostrdb::{Filter, Ndb, NoteKey, Subscription, Transaction};
use std::collections::{HashSet, VecDeque};
use std::time::Duration;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{debug, error, info, warn};

/// How long a batch waits for more notes after its first one arrives.
pub const BATCH_WINDOW: Duration = Duration::from_secs(2);

/// Notes per batch: a batch is cut at this many even inside its window.
pub const BATCH_MAX_NOTES: usize = 100;

/// The least time between the starts of two batches.
pub const BATCH_GAP: Duration = Duration::from_secs(1);

/// How long a batch with unanswered ids waits before it runs again.
pub const RETRY_DELAY: Duration = Duration::from_secs(60);

/// How many times a batch with unanswered ids runs again before its
/// unanswered ids are left to whichever later batch needs them.
pub const MAX_BATCH_RETRIES: u32 = 3;

/// How many of each indexed user's newest notes, and of the newest notes
/// tagging them, the startup pass covers.
pub const STARTUP_NOTES_PER_USER: usize = 500;

/// Ids per fetch, so one filter never gets big enough for relays to reject.
pub const IDS_PER_FETCH: usize = 200;

/// Relay hints a batch adds to the configured relays. Hints come from
/// strangers' notes, and each is a new connection for one batch, so a
/// batch takes only a few.
const MAX_HINT_RELAYS: usize = 4;

/// Collect-and-fetch passes per batch: the first fetches parents, quotes
/// and profiles; the second, the profiles of the parents and quotes that
/// just arrived.
const FETCH_PASSES: usize = 2;

/// Ids remembered as already requested before the record starts over.
const TRIED_MAX: usize = 100_000;

/// Start context backfill for `users`, fetching from `relays` (plus a few
/// hints per batch) and honoring the rate limits recorded in `backoff`.
/// Subscribes to ndb synchronously, so call this *before*
/// [`index_sync::spawn`] to see every note it brings in. `None` (and
/// nothing started) when there are no users or the subscription fails.
pub fn spawn(
    ndb: Ndb,
    relays: Vec<RelayUrl>,
    backoff: RelayBackoff,
    users: Vec<IndexedUser>,
) -> Option<JoinHandle<()>> {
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
    let relays = relays
        .into_iter()
        .map(|relay| RelayReq::new(relay, backoff.clone()))
        .collect();
    let backfill = Backfill::new(ndb, relays, backoff);
    Some(tokio::spawn(backfill.run(users, rx)))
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

/// Notes whose context is fetched together.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Batch {
    keys: Vec<NoteKey>,
    /// How many times this batch has already run.
    retries: u32,
    /// When it may run.
    due: Instant,
}

impl Batch {
    fn new(keys: Vec<NoteKey>) -> Self {
        Batch {
            keys,
            retries: 0,
            due: Instant::now(),
        }
    }
}

/// What one batch fetched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BatchOutcome {
    /// Ids requested.
    requested: usize,
    /// Ids no relay answered, left out of the tried set.
    unanswered: usize,
}

/// The context backfill task's state.
struct Backfill {
    ndb: Ndb,
    /// The configured relays, connections kept open between batches.
    relays: Vec<RelayReq>,
    backoff: RelayBackoff,
    /// Ids some relay has answered: not requested again.
    tried: HashSet<UnknownId>,
    /// Batches with unanswered ids, in the order they come due.
    retries: VecDeque<Batch>,
    last_start: Option<Instant>,
}

impl Backfill {
    fn new(ndb: Ndb, relays: Vec<RelayReq>, backoff: RelayBackoff) -> Self {
        Backfill {
            ndb,
            relays,
            backoff,
            tried: HashSet::new(),
            retries: VecDeque::new(),
            last_start: None,
        }
    }

    async fn run(mut self, users: Vec<IndexedUser>, mut rx: UnboundedReceiver<Vec<NoteKey>>) {
        let started = std::time::Instant::now();
        let startup = startup_keys(&self.ndb, &users);
        let mut requested = 0;
        for keys in startup.chunks(BATCH_MAX_NOTES) {
            requested += self.run_batch(Batch::new(keys.to_vec())).await;
        }
        info!(
            notes = startup.len(),
            requested,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "context backfill: startup pass done"
        );

        while let Some(batch) = next_work(&mut rx, &mut self.retries).await {
            self.run_batch(batch).await;
        }
    }

    /// Wait out [`BATCH_GAP`], fetch `batch`'s context, and queue it to run
    /// again if some of its ids went unanswered. Returns how many ids were
    /// requested.
    async fn run_batch(&mut self, batch: Batch) -> usize {
        if let Some(last) = self.last_start {
            tokio::time::sleep_until(last + BATCH_GAP).await;
        }
        self.last_start = Some(Instant::now());

        let outcome = backfill_batch(
            &self.ndb,
            &mut self.relays,
            &self.backoff,
            &mut self.tried,
            &batch.keys,
        )
        .await;
        if outcome.unanswered > 0 {
            if batch.retries < MAX_BATCH_RETRIES {
                info!(
                    unanswered = outcome.unanswered,
                    retry = batch.retries + 1,
                    "context backfill: no relay answered some ids, batch requeued"
                );
                self.retries.push_back(Batch {
                    keys: batch.keys,
                    retries: batch.retries + 1,
                    due: Instant::now() + RETRY_DELAY,
                });
            } else {
                warn!(
                    unanswered = outcome.unanswered,
                    "context backfill: no relay answered some ids, giving up on this batch"
                );
            }
        }
        outcome.requested
    }
}

/// The next batch to run: a requeued batch once it is due, else the next
/// batch from `rx` ([`gather`]). `None` once the sender is gone and
/// nothing is left in either.
async fn next_work(
    rx: &mut UnboundedReceiver<Vec<NoteKey>>,
    retries: &mut VecDeque<Batch>,
) -> Option<Batch> {
    let Some(due) = retries.front().map(|b| b.due) else {
        let first = rx.recv().await?;
        return Some(Batch::new(gather(rx, first).await));
    };
    if due <= Instant::now() {
        return retries.pop_front();
    }
    // `recv` is cancel-safe, so losing the race to the timer drops nothing.
    tokio::select! {
        first = rx.recv() => match first {
            Some(first) => Some(Batch::new(gather(rx, first).await)),
            None => {
                tokio::time::sleep_until(due).await;
                retries.pop_front()
            }
        },
        () = tokio::time::sleep_until(due) => retries.pop_front(),
    }
}

/// `first`, plus more keys from `rx` until [`BATCH_WINDOW`] has passed or
/// [`BATCH_MAX_NOTES`] are in hand.
async fn gather(rx: &mut UnboundedReceiver<Vec<NoteKey>>, first: Vec<NoteKey>) -> Vec<NoteKey> {
    let mut batch = first;
    let deadline = Instant::now() + BATCH_WINDOW;
    while batch.len() < BATCH_MAX_NOTES {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Some(more)) => batch.extend(more),
            Ok(None) | Err(_) => break,
        }
    }
    batch
}

/// Fetch the context of the notes at `keys`, skipping ids in `tried`. Ids
/// some relay answered stay in `tried`; the rest are taken back out, so a
/// later batch asks for them again.
async fn backfill_batch(
    ndb: &Ndb,
    relays: &mut [RelayReq],
    backoff: &RelayBackoff,
    tried: &mut HashSet<UnknownId>,
    keys: &[NoteKey],
) -> BatchOutcome {
    let mut requested = 0;
    // Kept in `tried` until the batch ends, so the second pass doesn't ask
    // again right away for what the first couldn't get.
    let mut unanswered = Vec::new();
    for _ in 0..FETCH_PASSES {
        let mut unknowns = match Transaction::new(ndb) {
            Ok(txn) => batch_unknowns(ndb, &txn, keys),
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

        let configured: Vec<&RelayUrl> = relays.iter().map(RelayReq::relay).collect();
        let hints = hint_relays(&configured, &unknowns);
        let chunks = unknowns.split(IDS_PER_FETCH);
        let answered = fetch_chunks(ndb, relays, hints, backoff, &chunks).await;
        for (chunk, answered) in chunks.iter().zip(answered) {
            if !answered {
                unanswered.extend(chunk.ids().cloned());
            }
        }
    }
    for id in &unanswered {
        tried.remove(id);
    }
    metrics::counter!(
        "notecrumbs_context_backfill_requested_total",
        requested as u64
    );
    debug!(
        notes = keys.len(),
        requested,
        unanswered = unanswered.len(),
        "context backfill: batch"
    );
    BatchOutcome {
        requested,
        unanswered: unanswered.len(),
    }
}

/// Every chunk's filters as wire JSON, flattened, with the chunk each came
/// from.
struct ChunkFilters {
    json: Vec<String>,
    /// Per filter in `json`: the index of its chunk.
    chunk: Vec<usize>,
}

/// Serialize `chunks`' filters. A separate sync fn so no `!Send`
/// `nostrdb::Filter` is alive across [`fetch_chunks`]' awaits.
fn chunk_filters(chunks: &[UnknownIds]) -> ChunkFilters {
    let mut out = ChunkFilters {
        json: Vec::new(),
        chunk: Vec::new(),
    };
    for (i, chunk) in chunks.iter().enumerate() {
        for filter in chunk.to_filters() {
            match filter.json() {
                Ok(json) => {
                    out.json.push(json);
                    out.chunk.push(i);
                }
                Err(err) => warn!("context backfill: can't serialize a filter: {err}"),
            }
        }
    }
    out
}

/// Request every chunk from the configured `relays` and the `hints`, one
/// connection per relay, all relays at once, skipping any relay the
/// backoff holds. Per chunk: whether some relay answered every one of its
/// filters with `EOSE`.
async fn fetch_chunks(
    ndb: &Ndb,
    relays: &mut [RelayReq],
    hints: Vec<RelayUrl>,
    backoff: &RelayBackoff,
    chunks: &[UnknownIds],
) -> Vec<bool> {
    let filters = chunk_filters(chunks);
    let mut hints: Vec<RelayReq> = hints
        .into_iter()
        .map(|relay| RelayReq::new(relay, backoff.clone()))
        .collect();
    let outcomes = join_all(
        relays
            .iter_mut()
            .chain(hints.iter_mut())
            .map(|relay| relay.fetch(ndb, &filters.json, 0)),
    )
    .await;
    let mut answered = vec![false; filters.json.len()];
    for outcome in outcomes {
        for (any, answered_here) in answered.iter_mut().zip(outcome.answered) {
            *any |= answered_here;
        }
    }
    let mut chunk_answered = vec![true; chunks.len()];
    for (&chunk, answered) in filters.chunk.iter().zip(answered) {
        chunk_answered[chunk] &= answered;
    }
    chunk_answered
}

/// Up to [`MAX_HINT_RELAYS`] of the relay hints `unknowns` carries that
/// aren't `configured`, in a stable order. Unlike
/// [`crate::render::fetch_unknowns`], hints add to the configured relays
/// rather than replace them: a batch mixes many notes, and one note's hint
/// says nothing about where the rest live.
fn hint_relays(configured: &[&RelayUrl], unknowns: &UnknownIds) -> Vec<RelayUrl> {
    let mut hints: Vec<RelayUrl> = unknowns
        .relay_hints()
        .into_iter()
        .filter(|hint| !configured.contains(&hint))
        .collect();
    hints.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    hints.truncate(MAX_HINT_RELAYS);
    hints
}

/// What the notes at `keys` need that ndb doesn't have: each note's
/// context ([`UnknownIds::collect_note_context`]: author, reply parents,
/// mentions, quotes).
pub fn batch_unknowns(ndb: &Ndb, txn: &Transaction, keys: &[NoteKey]) -> UnknownIds {
    let mut unknowns = UnknownIds::new();
    for &key in keys {
        let Ok(note) = ndb.get_note_by_key(txn, key) else {
            continue;
        };
        unknowns.collect_note_context(ndb, txn, &note);
    }
    unknowns
}

/// The notes the startup pass covers, deduped: per user, the newest
/// [`STARTUP_NOTES_PER_USER`] authored notes and the newest
/// [`STARTUP_NOTES_PER_USER`] notes tagging them.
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
    use crate::relay_req::fake_relay::{FakeRelay, Reply};
    use nostr::prelude::{EventBuilder, Keys, Metadata, Tag};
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
        let unknowns = batch_unknowns(&ndb, &txn, &keys[2..]);
        let mut expected = vec![
            format!("note:{}", hex::encode(missing_parent)),
            format!("note:{}", hex::encode(missing_quote)),
            format!("profile:{}", bob.public_key().to_hex()),
        ];
        expected.sort();
        assert_eq!(sorted(&unknowns), expected);
    }

    #[tokio::test]
    async fn next_work_gathers_until_sender_closes() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(vec![NoteKey::new(1)]).unwrap();
        tx.send(vec![NoteKey::new(2), NoteKey::new(3)]).unwrap();
        drop(tx);
        let mut retries = VecDeque::new();
        let batch = next_work(&mut rx, &mut retries).await.expect("a batch");
        assert_eq!(
            batch.keys,
            vec![NoteKey::new(1), NoteKey::new(2), NoteKey::new(3)]
        );
        assert!(next_work(&mut rx, &mut retries).await.is_none());
    }

    #[tokio::test]
    async fn next_work_cuts_at_max_notes() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let keys = |from: u64| (from..from + 60).map(NoteKey::new).collect::<Vec<_>>();
        tx.send(keys(0)).unwrap();
        tx.send(keys(60)).unwrap();
        tx.send(keys(120)).unwrap();
        drop(tx);
        let mut retries = VecDeque::new();
        let batch = next_work(&mut rx, &mut retries).await.expect("a batch");
        assert_eq!(batch.keys.len(), 120, "stops once it has {BATCH_MAX_NOTES}");
        let rest = next_work(&mut rx, &mut retries).await.expect("the rest");
        assert_eq!(rest.keys.len(), 60);
    }

    fn retry(key: u64, due: Instant) -> Batch {
        Batch {
            keys: vec![NoteKey::new(key)],
            retries: 1,
            due,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn next_work_takes_a_due_retry_first() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(vec![NoteKey::new(1)]).unwrap();
        let mut retries = VecDeque::from([retry(9, Instant::now())]);
        let batch = next_work(&mut rx, &mut retries).await.unwrap();
        assert_eq!(batch.keys, vec![NoteKey::new(9)], "due retry first");
        let batch = next_work(&mut rx, &mut retries).await.unwrap();
        assert_eq!(batch.keys, vec![NoteKey::new(1)]);
    }

    #[tokio::test(start_paused = true)]
    async fn next_work_waits_for_a_pending_retry() {
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<NoteKey>>();
        let start = Instant::now();
        let mut retries = VecDeque::from([retry(9, start + RETRY_DELAY)]);
        // New notes don't wait for the retry...
        tx.send(vec![NoteKey::new(1)]).unwrap();
        let batch = next_work(&mut rx, &mut retries).await.unwrap();
        assert_eq!(batch.keys, vec![NoteKey::new(1)]);
        assert!(start.elapsed() < RETRY_DELAY);
        // ...and with none coming, the retry runs when it is due.
        let batch = next_work(&mut rx, &mut retries).await.unwrap();
        assert_eq!(batch.keys, vec![NoteKey::new(9)]);
        assert_eq!(start.elapsed(), RETRY_DELAY);
        // Sender gone and nothing queued: done.
        drop(tx);
        assert!(next_work(&mut rx, &mut retries).await.is_none());
    }

    /// A reply to a missing parent, by an author with a profile: its only
    /// unknown is the parent.
    async fn reply_to_missing(ndb: &Ndb, parent: [u8; 32]) -> Vec<NoteKey> {
        let author = Keys::generate();
        let reply = EventBuilder::text_note("re: gone")
            .tags([tag(&["e", &hex::encode(parent), "", "root"])])
            .sign_with_keys(&author)
            .unwrap();
        let keys = ingest(ndb, &[&profile(&author), &reply]).await;
        keys[1..].to_vec()
    }

    #[tokio::test]
    async fn backfill_batch_requeues_ids_no_relay_answered() {
        let ndb = temp_ndb("backfill-requeue");
        let parent = [0x33u8; 32];
        let keys = reply_to_missing(&ndb, parent).await;
        let relay =
            FakeRelay::start(|_| Reply::Closed("rate-limited: busy (retry in 50ms)", None)).await;

        let mut tried = HashSet::new();
        let backoff = RelayBackoff::new();
        let mut relays = [RelayReq::new(relay.relay_url(), backoff.clone())];
        let outcome = backfill_batch(&ndb, &mut relays, &backoff, &mut tried, &keys).await;
        assert_eq!(
            outcome,
            BatchOutcome {
                requested: 1,
                unanswered: 1
            }
        );
        assert!(tried.is_empty(), "a rate-limited id stays untried");
        assert_eq!(relay.reqs().len(), 1, "no waiting, no second pass ask");
        assert!(backoff.not_before(relay.relay_url().as_str()).is_some());

        // While the hold lasts, batches skip the relay.
        let outcome = backfill_batch(&ndb, &mut relays, &backoff, &mut tried, &keys).await;
        assert_eq!(outcome.unanswered, 1);
        assert_eq!(relay.reqs().len(), 1, "held: not asked");
    }

    #[tokio::test]
    async fn backfill_batch_marks_answered_ids_tried_and_keeps_its_connection() {
        let ndb = temp_ndb("backfill-answered");
        let (first, second) = ([0x44u8; 32], [0x55u8; 32]);
        let first_keys = reply_to_missing(&ndb, first).await;
        let second_keys = reply_to_missing(&ndb, second).await;
        let relay = FakeRelay::start(|_| Reply::Eose).await;

        let mut tried = HashSet::new();
        let backoff = RelayBackoff::new();
        let mut relays = [RelayReq::new(relay.relay_url(), backoff.clone())];
        let outcome = backfill_batch(&ndb, &mut relays, &backoff, &mut tried, &first_keys).await;
        assert_eq!(outcome.unanswered, 0);
        assert_eq!(tried, HashSet::from([UnknownId::NoteId(first)]));

        // Answered (even if empty): not asked again.
        let outcome = backfill_batch(&ndb, &mut relays, &backoff, &mut tried, &first_keys).await;
        assert_eq!(outcome.requested, 0);

        let outcome = backfill_batch(&ndb, &mut relays, &backoff, &mut tried, &second_keys).await;
        assert_eq!(outcome.requested, 1);
        assert_eq!(relay.reqs().len(), 2);
        assert_eq!(relay.connections(), 1, "one connection across batches");
    }

    #[test]
    fn hint_relays_takes_a_few_unconfigured_hints() {
        let ndb = temp_ndb("backfill-targets");
        let txn = Transaction::new(&ndb).unwrap();
        let relay = |name: &str| RelayUrl::parse(&format!("wss://{name}.example.com")).unwrap();
        let configured = [relay("a"), relay("b")];
        let configured: Vec<&RelayUrl> = configured.iter().collect();
        assert!(hint_relays(&configured, &UnknownIds::new()).is_empty());

        let mut unknowns = UnknownIds::new();
        for (i, hint) in ["h5", "a", "h1", "h4", "h2", "h3", "h0"].iter().enumerate() {
            unknowns.add_note_if_missing(&ndb, &txn, &[i as u8; 32], [relay(hint)]);
        }
        let expected = ["h0", "h1", "h2", "h3"].map(relay).to_vec();
        assert_eq!(hint_relays(&configured, &unknowns), expected);
    }
}

//! Which posts an indexed user's index page lists.
//!
//! The index is a blog-style list of the user's top-level kind-1 notes and
//! the current version of each kind-30023 article, newest first. Replies get
//! permalinks but aren't listed, and superseded article versions (nostrdb
//! keeps every version of an addressable event) are skipped.

use nostrdb::{Filter, Ndb, Note, NoteReply, Transaction};

/// Posts per index page. A page runs past this only to finish the second its
/// last post was made in, so `?before=` never splits a second across pages.
pub const INDEX_PAGE_SIZE: usize = 20;

/// Notes fetched per nostrdb query while filling a page. Replies are dropped
/// after the query, so a page can take several batches.
const BATCH_SIZE: usize = 100;

const KIND_NOTE: u64 = 1;
const KIND_ARTICLE: u64 = 30023;

/// One page of an index: the posts to list, borrowed from the transaction,
/// and the `before` value of the next page if anything older is listable.
pub struct IndexPage<'a> {
    pub posts: Vec<Note<'a>>,
    pub older: Option<u64>,
}

/// The `before` query parameter: an exclusive upper bound on `created_at`.
/// Anything missing or unparseable is ignored rather than rejected.
pub fn parse_before(query: Option<&str>) -> Option<u64> {
    query?
        .split('&')
        .find_map(|pair| pair.strip_prefix("before="))
        .and_then(|value| value.parse().ok())
}

/// The page of `pubkey`'s index whose posts are all older than `before`
/// (or the newest page when `None`).
pub fn index_page<'a>(
    ndb: &Ndb,
    txn: &'a Transaction,
    pubkey: &[u8; 32],
    before: Option<u64>,
) -> IndexPage<'a> {
    let mut posts: Vec<Note<'a>> = Vec::new();
    // ndb's `until` is exclusive (its matcher keeps `created_at < until`),
    // the same as `before`.
    let mut until = before;

    loop {
        let mut filter = Filter::new()
            .authors([pubkey])
            .kinds([KIND_NOTE, KIND_ARTICLE])
            .limit(BATCH_SIZE as u64);
        if let Some(until) = until {
            filter = filter.until(until);
        }
        let mut batch = ndb
            .query(txn, &[filter.build()], BATCH_SIZE as i32)
            .unwrap_or_default();
        batch.sort_by_key(|r| std::cmp::Reverse(r.note.created_at()));

        let batch_was_full = batch.len() >= BATCH_SIZE;
        let next_until = if batch_was_full {
            // The limit may have cut the oldest second short. Leave that
            // second to the next batch, whose exclusive `until` is just past
            // it, unless the whole batch is one second (then move past it).
            let oldest = batch.last().map(|r| r.note.created_at()).unwrap_or(0);
            let newest = batch.first().map(|r| r.note.created_at()).unwrap_or(0);
            if newest != oldest {
                batch.retain(|r| r.note.created_at() != oldest);
                Some(oldest + 1)
            } else {
                Some(oldest)
            }
        } else {
            None
        };

        for result in batch {
            let note = result.note;
            if !is_listed(ndb, txn, &note) {
                continue;
            }
            if let Some(last) = posts.last() {
                if posts.len() >= INDEX_PAGE_SIZE && note.created_at() != last.created_at() {
                    let older = Some(last.created_at());
                    return IndexPage { posts, older };
                }
            }
            posts.push(note);
        }

        match next_until {
            Some(next) => until = Some(next),
            None => return IndexPage { posts, older: None },
        }
    }
}

/// Whether a note of the index's kinds belongs on the index: a kind-1 that
/// isn't a reply, or the newest version of an article with a `d` tag.
fn is_listed(ndb: &Ndb, txn: &Transaction, note: &Note) -> bool {
    match u64::from(note.kind()) {
        KIND_NOTE => !NoteReply::new(note.tags()).is_reply(),
        KIND_ARTICLE => match d_tag(note) {
            Some(d) => !has_newer_version(ndb, txn, note, d),
            None => false,
        },
        _ => false,
    }
}

fn d_tag<'a>(note: &Note<'a>) -> Option<&'a str> {
    note.tags().into_iter().find_map(|tag| {
        if tag.count() < 2 || tag.get_str(0) != Some("d") {
            return None;
        }
        tag.get_str(1)
    })
}

/// Whether nostrdb holds a later version of the article `note` (same author
/// and `d` tag, newer `created_at`).
fn has_newer_version(ndb: &Ndb, txn: &Transaction, note: &Note, d: &str) -> bool {
    let filter = Filter::new()
        .authors([note.pubkey()])
        .kinds([KIND_ARTICLE])
        .tags([d], 'd')
        .since(note.created_at() + 1)
        .limit(1)
        .build();
    ndb.query(txn, &[filter], 1)
        .map(|results| !results.is_empty())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostrdb::{Config as NdbConfig, NoteBuildOptions, NoteBuilder};
    use std::time::Duration;

    const SECKEY: [u8; 32] = [9u8; 32];

    fn temp_ndb(name: &str) -> Ndb {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::path::PathBuf::from("target/test-dbs").join(format!("{name}-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        Ndb::new(&dir.to_string_lossy(), &NdbConfig::new()).unwrap()
    }

    fn build(kind: u32, content: &str, created_at: u64, tags: &[&[&str]]) -> Note<'static> {
        let mut builder = NoteBuilder::new()
            .kind(kind)
            .content(content)
            .created_at(created_at)
            .options(NoteBuildOptions::default().created_at(false).sign(&SECKEY));
        for tag in tags {
            builder = builder.start_tag();
            for value in *tag {
                builder = builder.tag_str(value);
            }
        }
        builder.build().expect("build note")
    }

    /// Ingest `notes` and wait until ndb has stored them all; returns their
    /// author.
    async fn ingest(ndb: &Ndb, notes: &[Note<'static>]) -> [u8; 32] {
        let ids: Vec<[u8; 32]> = notes.iter().map(|n| *n.id()).collect();
        let sub = ndb
            .subscribe(&[Filter::new().ids(ids.iter()).build()])
            .unwrap();
        for note in notes {
            ndb.process_event(&note.json().expect("note json"))
                .expect("ingest");
        }
        let mut seen = 0;
        while seen < notes.len() {
            let keys = tokio::time::timeout(
                Duration::from_secs(5),
                ndb.wait_for_notes(sub, notes.len() as u32),
            )
            .await
            .expect("ingest timed out")
            .expect("wait_for_notes");
            seen += keys.len();
        }
        *notes[0].pubkey()
    }

    fn contents(page: &IndexPage) -> Vec<String> {
        page.posts.iter().map(|n| n.content().to_string()).collect()
    }

    const T: u64 = 1_704_110_400;
    const PARENT_ID: &str = "0101010101010101010101010101010101010101010101010101010101010101";

    #[tokio::test]
    async fn lists_top_level_notes_and_articles_newest_first() {
        let ndb = temp_ndb("index-page-list");
        let pk = ingest(
            &ndb,
            &[
                build(1, "top 1", T + 1, &[]),
                build(1, "top 2", T + 2, &[]),
                build(1, "top 3", T + 3, &[]),
                build(1, "reply a", T + 4, &[&["e", PARENT_ID, "", "root"]]),
                build(1, "reply b", T + 5, &[&["e", PARENT_ID]]),
                build(
                    1,
                    "mention only",
                    T + 6,
                    &[&["e", PARENT_ID, "", "mention"]],
                ),
                build(30023, "article v1", T + 7, &[&["d", "post"]]),
                build(30023, "article v2", T + 8, &[&["d", "post"]]),
                build(30023, "no d tag", T + 9, &[]),
            ],
        )
        .await;

        let txn = Transaction::new(&ndb).unwrap();
        let page = index_page(&ndb, &txn, &pk, None);
        assert_eq!(
            contents(&page),
            ["article v2", "mention only", "top 3", "top 2", "top 1"]
        );
        assert_eq!(page.older, None);

        let other = [3u8; 32];
        assert!(index_page(&ndb, &txn, &other, None).posts.is_empty());
    }

    #[tokio::test]
    async fn before_pages_without_splitting_a_second() {
        let ndb = temp_ndb("index-page-before");
        // 25 notes; the 20th and 21st newest share a second.
        let events: Vec<Note<'static>> = (0..25u64)
            .map(|i| {
                let ts = if i == 4 { T + 6 } else { T + i + 1 };
                build(1, &format!("n{i}"), ts, &[])
            })
            .collect();
        let pk = ingest(&ndb, &events).await;

        let txn = Transaction::new(&ndb).unwrap();
        let first = index_page(&ndb, &txn, &pk, None);
        assert_eq!(first.posts.len(), 21, "{:?}", contents(&first));
        assert_eq!(first.older, Some(T + 6));

        let second = index_page(&ndb, &txn, &pk, first.older);
        assert_eq!(contents(&second), ["n3", "n2", "n1", "n0"]);
        assert_eq!(second.older, None);

        assert!(index_page(&ndb, &txn, &pk, Some(0)).posts.is_empty());
    }

    /// Every listable post, walking the pages through `older`.
    fn all_pages(ndb: &Ndb, txn: &Transaction, pk: &[u8; 32]) -> Vec<String> {
        let mut all = Vec::new();
        let mut before = None;
        loop {
            let page = index_page(ndb, txn, pk, before);
            all.extend(contents(&page));
            match page.older {
                Some(older) => before = Some(older),
                None => return all,
            }
        }
    }

    #[tokio::test]
    async fn before_keeps_the_second_just_below_it() {
        let ndb = temp_ndb("index-page-before-edge");
        // One post per second: page two starts one second below page
        // one's last post.
        let events: Vec<Note<'static>> = (0..22u64)
            .map(|i| build(1, &format!("n{i}"), T + i, &[]))
            .collect();
        let pk = ingest(&ndb, &events).await;

        let txn = Transaction::new(&ndb).unwrap();
        let first = index_page(&ndb, &txn, &pk, None);
        assert_eq!(first.posts.len(), 20);
        assert_eq!(first.older, Some(T + 2));
        let second = index_page(&ndb, &txn, &pk, first.older);
        assert_eq!(contents(&second), ["n1", "n0"]);
    }

    #[tokio::test]
    async fn batches_lose_no_posts() {
        let ndb = temp_ndb("index-page-batches");
        // More than a batch, with replies mixed in so pages straddle batch
        // boundaries.
        let events: Vec<Note<'static>> = (0..(BATCH_SIZE as u64 + 30))
            .map(|i| match i % 7 {
                0 => build(1, &format!("r{i}"), T + i, &[&["e", PARENT_ID]]),
                _ => build(1, &format!("n{i}"), T + i, &[]),
            })
            .collect();
        // One at a time: `ingest` times out waiting on a large mixed batch.
        let mut pk = [0u8; 32];
        for event in events.chunks(1) {
            pk = ingest(&ndb, event).await;
        }

        let txn = Transaction::new(&ndb).unwrap();
        let expected: Vec<String> = (0..(BATCH_SIZE as u64 + 30))
            .rev()
            .filter(|i| i % 7 != 0)
            .map(|i| format!("n{i}"))
            .collect();
        assert_eq!(all_pages(&ndb, &txn, &pk), expected);
    }

    #[test]
    fn parse_before_ignores_junk() {
        assert_eq!(parse_before(None), None);
        assert_eq!(parse_before(Some("before=123")), Some(123));
        assert_eq!(parse_before(Some("x=1&before=42")), Some(42));
        assert_eq!(parse_before(Some("before=abc")), None);
        assert_eq!(parse_before(Some("before=-5")), None);
        assert_eq!(parse_before(Some("before=")), None);
    }
}

//! Gateway-scale timings for the nostrdb queries index mode runs per indexed
//! user or per request. Ignored by default because it builds a ~390k note db:
//!
//! ```sh
//! cargo test --release query_bench -- --ignored --nocapture
//! ```
//!
//! `QUERY_BENCH_USERS` (default 5000) sets the indexed user count. Plans
//! named below come from `ndb_filter_plan` in nostrdb.c; nostrdb doesn't
//! report the plan it picked, so the bench prints the plan the filter shape
//! maps to and checks it with timings and row counts.

use crate::config::IndexedUser;
use crate::permalink::{self, Resolved};
use crate::{index_sync, sitemap};
use nostrdb::{Filter, Ndb, NoteKey, Transaction};
use std::time::{Duration, Instant};

const NOTES_PER_USER: u64 = 40;
const ARTICLE_USERS_EVERY: usize = 10; // every 10th indexed user writes articles
const ARTICLES_PER_USER: u64 = 4;
const HEAVY_NOTES: u64 = 20_000;
const HEAVY_SAME_DAY: u64 = 400;
const HEAVY_ARTICLES: u64 = 450;
const NOISE_AUTHORS: u64 = 20_000;
const NOISE_NOTES: u64 = 50_000;
const NOISE_REACTIONS: u64 = 100_000;
const HEAVY_REACTIONS: u64 = 60_000;
const MAX_IN_FLIGHT: usize = 8192;
const YEAR: u64 = 365 * 86_400;

/// splitmix64, so the db is the same every run.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn id(&mut self) -> [u8; 32] {
        let mut out = [0u8; 32];
        for chunk in out.chunks_mut(8) {
            chunk.copy_from_slice(&self.next().to_le_bytes());
        }
        out
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Unsigned note JSON; the db skips validation so ids and sigs are random.
fn note_json(
    rng: &mut Rng,
    pubkey: &[u8; 32],
    kind: u32,
    created_at: u64,
    content: &str,
    tags: &str,
) -> ([u8; 32], String) {
    let id = rng.id();
    let json = format!(
        r#"{{"id":"{}","pubkey":"{}","created_at":{created_at},"kind":{kind},"tags":{tags},"content":"{content}","sig":"{}"}}"#,
        hex::encode(id),
        hex::encode(pubkey),
        "00".repeat(64),
    );
    (id, json)
}

struct Db {
    ndb: Ndb,
    dir: std::path::PathBuf,
    users: Vec<IndexedUser>,
    heavy_day: u64,
    notes: usize,
}

fn build_db(n_users: usize) -> Db {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::path::PathBuf::from("target/test-dbs").join(format!("query-bench-{nanos}"));
    std::fs::create_dir_all(&dir).unwrap();
    let ndb = Ndb::new(
        &dir.to_string_lossy(),
        &nostrdb::Config::new().skip_validation(true),
    )
    .expect("open ndb");

    let mut rng = Rng(0x5eed);
    let users: Vec<IndexedUser> = (0..n_users)
        .map(|i| IndexedUser {
            name: Some(format!("user{i}")),
            pubkey: rng.id(),
        })
        .collect();
    // A day ~100 days back where the heavy user posts HEAVY_SAME_DAY notes.
    let heavy_day = (now - 100 * 86_400) / 86_400 * 86_400;

    let mut events: Vec<([u8; 32], String)> = Vec::new();
    let relays = r#"[["r","wss://relay.damus.io"],["r","wss://nos.lol","write"],["r","wss://relay.example.com","read"]]"#;
    for (i, user) in users.iter().enumerate() {
        let pk = &user.pubkey;
        events.push(note_json(&mut rng, pk, 0, now - YEAR, "{}", "[]"));
        // One relay list each: nostrdb drops a replaceable note older than
        // the stored one, which would leave the ingest wait below guessing.
        let at = now - rng.below(YEAR);
        events.push(note_json(&mut rng, pk, 10002, at, "", relays));
        for n in 0..NOTES_PER_USER {
            let at = now - rng.below(YEAR);
            let content = format!("note {n} from user {i} about nostr");
            events.push(note_json(&mut rng, pk, 1, at, &content, "[]"));
        }
        if i % ARTICLE_USERS_EVERY == 0 {
            for a in 0..ARTICLES_PER_USER {
                let tags = format!(r#"[["d","article {a} by user {i}"]]"#);
                let at = now - rng.below(YEAR);
                events.push(note_json(&mut rng, pk, 30023, at, "body", &tags));
            }
        }
    }

    // users[0] is a heavy poster: many notes, a busy day, many articles.
    let heavy = users[0].pubkey;
    for n in 0..HEAVY_NOTES {
        let at = if n < HEAVY_SAME_DAY {
            heavy_day + rng.below(86_400)
        } else {
            now - rng.below(YEAR)
        };
        let content = format!("heavy note {n} about nostr");
        events.push(note_json(&mut rng, &heavy, 1, at, &content, "[]"));
    }
    for a in 0..HEAVY_ARTICLES {
        let tags = format!(r#"[["d","heavy article {a}"]]"#);
        let at = now - rng.below(YEAR);
        events.push(note_json(&mut rng, &heavy, 30023, at, "body", &tags));
    }

    // Everyone else the gateway has seen: replies and reactions to indexed
    // users. The heavy user is popular: HEAVY_REACTIONS reactions over three
    // years, two thirds of them older than the one-year interaction window.
    let noise: Vec<[u8; 32]> = (0..NOISE_AUTHORS).map(|_| rng.id()).collect();
    let p_tag = |pk: &[u8; 32]| format!(r#"[["p","{}"]]"#, hex::encode(pk));
    for n in 0..NOISE_NOTES {
        let pk = noise[rng.below(NOISE_AUTHORS) as usize];
        let to = p_tag(&users[rng.below(users.len() as u64) as usize].pubkey);
        let at = now - rng.below(YEAR);
        events.push(note_json(&mut rng, &pk, 1, at, &format!("reply {n}"), &to));
    }
    for _ in 0..NOISE_REACTIONS {
        let pk = noise[rng.below(NOISE_AUTHORS) as usize];
        let to = p_tag(&users[rng.below(users.len() as u64) as usize].pubkey);
        let at = now - rng.below(YEAR);
        events.push(note_json(&mut rng, &pk, 7, at, "+", &to));
    }
    let to_heavy = p_tag(&heavy);
    for _ in 0..HEAVY_REACTIONS {
        let pk = noise[rng.below(NOISE_AUTHORS) as usize];
        let at = now - rng.below(3 * YEAR);
        events.push(note_json(&mut rng, &pk, 7, at, "+", &to_heavy));
    }

    // The ingester hands notes to the writer with a non-blocking push and
    // drops them when its queue is full, so feed batches well under the
    // queue size and let each one land before sending the next.
    let start = Instant::now();
    let all = Filter::new().kinds([0, 1, 7, 10002, 30023]).build();
    let sub = ndb.subscribe(&[all]).expect("subscribe");
    let (mut sent, mut stored) = (0, 0);
    let mut idle = Instant::now();
    while stored < events.len() {
        // Keep at most MAX_IN_FLIGHT notes between process_event and the
        // writer so its queue never overflows.
        while sent < events.len() && sent - stored < MAX_IN_FLIGHT {
            if ndb.process_event(&events[sent].1).is_err() {
                break; // ingest queue full: drain first
            }
            sent += 1;
        }
        let landed = ndb.poll_for_notes(sub, 4096).len();
        if landed > 0 {
            stored += landed;
            idle = Instant::now();
        } else {
            assert!(idle.elapsed() < Duration::from_secs(30), "ingest stalled");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    let dropped = events.len() - stored;
    println!(
        "built db: {} notes sent, {} not stored, {} indexed users, ingest {:.1?}",
        events.len(),
        dropped,
        users.len(),
        start.elapsed()
    );

    Db {
        ndb,
        dir,
        users,
        heavy_day,
        notes: events.len(),
    }
}

/// Run `f` over `items`, print per-call stats and return the summed rows.
fn time_each<T>(label: &str, plan: &str, items: &[T], mut f: impl FnMut(&T) -> usize) -> usize {
    let mut times = Vec::with_capacity(items.len());
    let mut rows = 0;
    let start = Instant::now();
    for item in items {
        let t = Instant::now();
        rows += f(item);
        times.push(t.elapsed());
    }
    let total = start.elapsed();
    times.sort();
    let pct = |p: f64| times[((times.len() as f64 - 1.0) * p) as usize];
    println!(
        "{label:<46} plan={plan:<13} calls={:<6} rows={rows:<7} total={total:>9.2?} p50={:>8.2?} p99={:>8.2?} max={:>8.2?}",
        items.len(),
        pct(0.5),
        pct(0.99),
        times[times.len() - 1],
    );
    rows
}

/// How many notes `filter` matches, with no limit.
fn count(ndb: &Ndb, filter: &Filter) -> usize {
    let txn = Transaction::new(ndb).unwrap();
    ndb.fold(&txn, std::slice::from_ref(filter), 0, |n, _| n + 1)
        .unwrap()
}

fn found(r: &Resolved) -> usize {
    usize::from(!matches!(r, Resolved::NotFound))
}

/// Canonical permalink paths of up to `n` of `pubkey`'s notes of `kind`,
/// optionally only ones on `day`.
fn paths(db: &Db, pubkey: &[u8; 32], kind: u64, day: Option<u64>, n: usize) -> Vec<String> {
    let txn = Transaction::new(&db.ndb).unwrap();
    let mut f = Filter::new().authors([pubkey]).kinds([kind]);
    if let Some(day) = day {
        f = f.since(day).until(day + 86_399);
    }
    let results = db.ndb.query(&txn, &[f.limit(5000).build()], 5000).unwrap();
    results
        .iter()
        .filter_map(|r| permalink::permalink_path(&r.note, None))
        .take(n)
        .collect()
}

fn resolve(db: &Db, pubkey: &[u8; 32], path: &str) -> Resolved {
    let txn = Transaction::new(&db.ndb).unwrap();
    let link = permalink::parse_permalink(path).expect(path);
    permalink::resolve(&db.ndb, &txn, pubkey, &link)
}

#[test]
#[ignore = "builds a ~390k note db; run with --release -- --ignored --nocapture"]
fn query_bench() {
    let n_users: usize = std::env::var("QUERY_BENCH_USERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5000);
    let db = build_db(n_users);
    let ndb = &db.ndb;
    let users = &db.users;
    let heavy = users[0].pubkey;

    // --- index_sync::newest_relay_list: one query per indexed user --------
    // authors=[pk] kinds=[10002] limit 1 → author_kinds (one seek per call)
    for n in [1000, 2500, 5000].into_iter().filter(|&n| n <= users.len()) {
        let txn = Transaction::new(ndb).unwrap();
        let start = Instant::now();
        let found = users[..n]
            .iter()
            .filter_map(|u| index_sync::newest_relay_list(ndb, &txn, &u.pubkey))
            .map(|list| index_sync::sync_relay_urls(&list).count())
            .filter(|&relays| relays > 0)
            .count();
        let total = start.elapsed();
        println!(
            "{:<46} plan={:<13} calls={n:<6} rows={:<7} total={total:>9.2?} per-user={:>8.2?}",
            "newest_relay_list + sync_relay_urls (startup)",
            "author_kinds",
            found,
            total / n as u32,
        );
        assert_eq!(found, n, "every user has a relay list");
    }

    // --- index_sync::run relay-list watch: matched against every note ------
    // Subscriptions don't plan; the writer runs ndb_filter_matches per note:
    // authors is a bsearch over the sorted pubkeys, kinds a linear check.
    let sample: Vec<_> = {
        let txn = Transaction::new(ndb).unwrap();
        let f = Filter::new().kinds([1, 7, 10002]).limit(50_000).build();
        ndb.query(&txn, &[f], 50_000)
            .unwrap()
            .into_iter()
            .map(|r| r.note_key)
            .collect()
    };
    for n in [1000, 2500, 5000].into_iter().filter(|&n| n <= users.len()) {
        for kinds_first in [false, true] {
            let t = Instant::now();
            let pks = users[..n].iter().map(|u| &u.pubkey);
            let filter = if kinds_first {
                Filter::new().kinds([10002]).authors(pks).build()
            } else {
                Filter::new().authors(pks).kinds([10002]).build()
            };
            let build = t.elapsed();
            let txn = Transaction::new(ndb).unwrap();
            let notes: Vec<_> = sample
                .iter()
                .map(|k| ndb.get_note_by_key(&txn, *k).unwrap())
                .collect();
            let t = Instant::now();
            let matched = notes.iter().filter(|n| filter.matches(n)).count();
            let per = t.elapsed() / notes.len() as u32;
            println!(
                "{:<46} build={build:>8.2?} notes={:<6} matched={matched:<6} per-note={per:>8.2?}",
                format!(
                    "watch filter matches, {n} authors{}",
                    if kinds_first { ", kinds first" } else { "" }
                ),
                notes.len(),
            );
        }
    }
    {
        // Ceiling of one authors filter: Filter::new() reserves 256 pages,
        // 3/4 of which hold 32-byte ids.
        let cap = 256 * 4096 * 3 / 4 / 32;
        let mut rng = Rng(7);
        let pks: Vec<[u8; 32]> = (0..cap + 1).map(|_| rng.id()).collect();
        let fits = |n: usize| {
            let hook = std::panic::take_hook();
            std::panic::set_hook(Box::new(|_| {}));
            let ok = std::panic::catch_unwind(|| {
                Filter::new()
                    .authors(pks[..n].iter())
                    .kinds([10002])
                    .build();
            })
            .is_ok();
            std::panic::set_hook(hook);
            ok
        };
        println!(
            "watch filter author ceiling (Filter::new):     {cap} builds={} {} builds={}",
            fits(cap - 8),
            cap + 1,
            fits(cap + 1)
        );
    }

    // --- permalink::resolve ------------------------------------------------
    // kind 1: authors=[pk] kinds=[1] since/until (3 days) limit 1000
    //   → author_kinds, seeks to `until`, stops at `since`
    // kind 30023: authors=[pk] kinds=[30023] limit 500 → author_kinds,
    //   reads every article the author has (up to 500) and slugifies each
    let typical: Vec<(usize, String)> = (0..users.len())
        .step_by((users.len() / 500).max(1))
        .filter_map(|i| {
            let p = paths(&db, &users[i].pubkey, 1, None, 1).pop()?;
            Some((i, p))
        })
        .collect();
    time_each(
        "resolve kind1, typical user (40 notes)",
        "author_kinds",
        &typical,
        |(i, p)| found(&resolve(&db, &users[*i].pubkey, p)),
    );
    let busy = paths(&db, &heavy, 1, Some(db.heavy_day), 200);
    let rows = time_each(
        "resolve kind1, heavy user on a 400-note day",
        "author_kinds",
        &busy,
        |p| found(&resolve(&db, &heavy, p)),
    );
    assert_eq!(rows, busy.len());
    let heavy_any = paths(&db, &heavy, 1, None, 200);
    time_each(
        "resolve kind1, heavy user (20k notes) any day",
        "author_kinds",
        &heavy_any,
        |p| found(&resolve(&db, &heavy, p)),
    );
    let art_typical: Vec<(usize, String)> = (0..users.len())
        .step_by(ARTICLE_USERS_EVERY)
        .take(500)
        .filter_map(|i| Some((i, paths(&db, &users[i].pubkey, 30023, None, 1).pop()?)))
        .collect();
    time_each(
        "resolve article, typical author (4 articles)",
        "author_kinds",
        &art_typical,
        |(i, p)| found(&resolve(&db, &users[*i].pubkey, p)),
    );
    let art_heavy = paths(&db, &heavy, 30023, None, 200);
    let rows = time_each(
        "resolve article, heavy author (450 articles)",
        "author_kinds",
        &art_heavy,
        |p| found(&resolve(&db, &heavy, p)),
    );
    assert_eq!(rows, art_heavy.len());
    // A short-id slug that matches no note falls through to the article
    // scan too, so a 404 costs both queries.
    let misses: Vec<String> = (0..200)
        .map(|i| format!("/2025/01/01/no-such-note-{:06x}", i))
        .collect();
    time_each(
        "resolve 404, heavy author (both queries)",
        "author_kinds",
        &misses,
        |p| found(&resolve(&db, &heavy, p)),
    );

    // --- negentropy backfill: nostrdb_net's local_set folds each history
    //     filter with no limit, once per (relay, chunk) and on reconnect.
    //  authored: authors=<200> kinds=<9 AUTHORED_KINDS>, no since. 200*9
    //    scanners > NDB_MAX_AUTHOR_KIND_SCANNERS (64) → kinds: walks the
    //    kind index for all 9 kinds back to 0, keeping the chunk's authors.
    //  interactions: #p=<200> kinds=<6> since 1y → kinds, not tags: the
    //    tags plan needs exactly one tag value. Walks every interaction-kind
    //    note of the last year, keeping the chunk's #p.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let chunks = index_sync::history_filters(users, now);
    for (which, label, plan) in [
        (0, "local_set authored, per chunk of 200", "kinds"),
        (1, "local_set interactions, per chunk of 200", "kinds"),
    ] {
        let filters: Vec<(&Filter, usize)> = chunks
            .iter()
            .map(|c| (&c[which], count(ndb, &c[which])))
            .collect();
        time_each(label, plan, &filters, |(f, rows)| {
            nostrdb_net::relay::sync::local_set(ndb, f).unwrap();
            *rows
        });
    }
    // The same authored rows via filters small enough for author_kinds
    // (7 authors * 9 kinds = 63 scanners), to show what the scan costs.
    let small: Vec<(Filter, usize)> = users
        .chunks(7)
        .map(|c| {
            let f = Filter::new()
                .authors(c.iter().map(|u| &u.pubkey))
                .kinds(index_sync::AUTHORED_KINDS.map(u64::from))
                .build();
            let rows = count(ndb, &f);
            (f, rows)
        })
        .collect();
    time_each(
        "local_set authored, per chunk of 7 (compare)",
        "author_kinds",
        &small,
        |(f, rows)| {
            nostrdb_net::relay::sync::local_set(ndb, f).unwrap();
            *rows
        },
    );

    // Interactions one pubkey at a time do take the tags plan, which walks
    // the pubkey's whole #p history: `since` is a post-filter there, so the
    // heavy user's reactions older than the window are still read.
    let p_filter = |pk: &[u8; 32]| {
        Filter::new()
            .pubkeys([pk])
            .kinds(index_sync::INTERACTION_KINDS.map(u64::from))
            .since(now - index_sync::INTERACTION_HISTORY_SECS)
            .build()
    };
    for (label, pks) in [
        (
            "local_set interactions, one user (compare)",
            users
                .iter()
                .step_by(10)
                .map(|u| u.pubkey)
                .collect::<Vec<_>>(),
        ),
        ("local_set interactions, heavy user (60k #p)", vec![heavy]),
    ] {
        let filters: Vec<(Filter, usize)> = pks
            .iter()
            .map(|pk| {
                let f = p_filter(pk);
                let rows = count(ndb, &f);
                (f, rows)
            })
            .collect();
        time_each(label, "tags", &filters, |(f, rows)| {
            nostrdb_net::relay::sync::local_set(ndb, f).unwrap();
            *rows
        });
    }

    // --- main.rs has_cached_notes: authors=[pk] kinds=[1] limit 1 ----------
    let sample_users: Vec<&IndexedUser> = users.iter().step_by(5).collect();
    time_each(
        "has_cached_notes (main.rs)",
        "author_kinds",
        &sample_users,
        |u| {
            let txn = Transaction::new(ndb).unwrap();
            let f = Filter::new()
                .authors([&u.pubkey])
                .kinds([1])
                .limit(1)
                .build();
            ndb.query(&txn, &[f], 1).map(|r| r.len()).unwrap_or(0)
        },
    );

    // --- sitemap (gateway): one authors+kinds limit-1 query per indexed
    //     user, then kinds=[1] since 90d limit 10000, kinds=[30023] since
    //     365d limit 10000, kinds=[0] limit 10000 → kinds (kind index,
    //     bounded by limit), one canonical URL per row. Runs on every
    //     request.
    let gateway = crate::config::Config {
        mode: crate::config::Mode::Gateway,
        base_url: "https://example.com".to_string(),
        bind: "127.0.0.1:0".parse().unwrap(),
        db_dir: ".".into(),
        relays: vec![],
        users: users.to_vec(),
    };
    let runs: Vec<()> = vec![(); 10];
    time_each(
        "generate_sitemap (whole request)",
        "users + kinds x3",
        &runs,
        |_| {
            let xml = sitemap::generate_sitemap(ndb, &gateway).unwrap();
            xml.matches("<url>").count()
        },
    );
    for (label, f) in [
        (
            "  sitemap kind1 since 90d limit 10000",
            Filter::new()
                .kinds([1])
                .since(
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_secs()
                        - 90 * 86_400,
                )
                .limit(10_000)
                .build(),
        ),
        (
            "  sitemap kind0 limit 10000",
            Filter::new().kinds([0]).limit(10_000).build(),
        ),
    ] {
        time_each(label, "kinds", &runs, |_| {
            let txn = Transaction::new(ndb).unwrap();
            let r: Vec<NoteKey> = ndb
                .query(&txn, std::slice::from_ref(&f), 10_000)
                .unwrap()
                .iter()
                .map(|r| r.note_key)
                .collect();
            r.len()
        });
    }

    println!("db notes: {}", db.notes);
    let dir = db.dir.clone();
    drop(db);
    let _ = std::fs::remove_dir_all(dir);
}

//! Request-time relay fan-out in gateway mode, measured against local fake
//! relays: how many `REQ`s, to how many relays, a page hit costs, cold and
//! repeated, for notes, profiles and misses.

use crate::config::{Config, Mode};
use crate::relay_pool::RelayPool;
use crate::relay_req::fake_relay::{FakeRelay, Reply};
use crate::{serve_path, Notecrumbs};
use nostr_sdk::prelude::*;
use nostrdb::{Config as NdbConfig, Ndb};
use std::sync::Arc;
use std::time::Duration;

/// Default relays the gateway pool starts with.
const DEFAULTS: usize = 3;
/// Relays only hints point at: the follows in the contact list, and the
/// profile's own relay list (`hinted[0]` write, `hinted[1]` read).
const HINTED: usize = 5;
/// Follows in the profile's contact list, spread over the hinted relays.
const FOLLOWS: usize = 30;

struct Net {
    defaults: Vec<FakeRelay>,
    hinted: Vec<FakeRelay>,
}

impl Net {
    async fn start() -> Self {
        let mut defaults = Vec::new();
        for _ in 0..DEFAULTS {
            defaults.push(FakeRelay::start(|_| Reply::Eose).await);
        }
        let mut hinted = Vec::new();
        for _ in 0..HINTED {
            hinted.push(FakeRelay::start(|_| Reply::Eose).await);
        }
        Net { defaults, hinted }
    }

    fn all(&self) -> impl Iterator<Item = &FakeRelay> {
        self.defaults.iter().chain(self.hinted.iter())
    }

    /// Every relay holds `event`, as the big public relays mostly do.
    fn serve_everywhere(&self, event: &Event) {
        for relay in self.all() {
            relay.serve(&event.as_json());
        }
    }

    fn reqs(&self) -> usize {
        self.all().map(|r| r.reqs().len()).sum()
    }

    fn relays_hit(&self, since: &[usize]) -> usize {
        self.all()
            .zip(since)
            .filter(|(r, before)| r.reqs().len() > **before)
            .count()
    }

    fn snapshot(&self) -> Vec<usize> {
        self.all().map(|r| r.reqs().len()).collect()
    }

    /// Wait until no relay has seen a new `REQ` for a while, so background
    /// fetches a request spawned are counted too.
    async fn settle(&self) {
        let mut last = self.reqs();
        let mut quiet = 0;
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let now = self.reqs();
            if now == last {
                quiet += 1;
                if quiet >= 15 {
                    return;
                }
            } else {
                quiet = 0;
                last = now;
            }
        }
    }
}

async fn gateway_app(prefix: &str, net: &Net) -> Notecrumbs {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let db_dir = std::path::PathBuf::from("target/test-dbs").join(format!("{prefix}-{nanos}"));
    std::fs::create_dir_all(&db_dir).unwrap();
    let ndb = Ndb::new(&db_dir.to_string_lossy(), &NdbConfig::new()).unwrap();
    let urls: Vec<String> = net.defaults.iter().map(|r| r.url.clone()).collect();
    let config = Arc::new(Config {
        mode: Mode::Gateway,
        base_url: "https://example.com".to_string(),
        bind: "127.0.0.1:0".parse().unwrap(),
        db_dir,
        relays: urls.clone(),
        users: vec![],
    });
    let keys = Keys::generate();
    let url_refs: Vec<&str> = urls.iter().map(String::as_str).collect();
    let relay_pool = Arc::new(RelayPool::new(keys.clone(), &url_refs).await.unwrap());
    let prometheus = metrics_exporter_prometheus::PrometheusBuilder::new()
        .build_recorder()
        .handle();
    Notecrumbs::new(
        ndb,
        config,
        keys,
        relay_pool,
        Duration::from_millis(500),
        prometheus,
    )
}

fn tag(parts: &[&str]) -> Tag {
    Tag::parse(parts.iter().copied()).unwrap()
}

fn profile(keys: &Keys, name: &str) -> Event {
    EventBuilder::new(Kind::Metadata, format!(r#"{{"name":"{name}"}}"#))
        .sign_with_keys(keys)
        .unwrap()
}

/// A thread worth of events: `note` by `author` replies to `parent`, quotes
/// `quote`, mentions `mentioned`, and has reactions and a reply.
struct World {
    author: Keys,
    note: Event,
    other_author: Keys,
    replier: Keys,
}

fn build_world(net: &Net) -> World {
    let author = Keys::generate();
    let other = Keys::generate();
    let replier = Keys::generate();

    let parent = EventBuilder::text_note("the parent")
        .sign_with_keys(&other)
        .unwrap();
    let quote = EventBuilder::text_note("the quoted note")
        .sign_with_keys(&other)
        .unwrap();
    let quote_ref = nostr::nips::nip19::Nip19Event::new(quote.id)
        .to_bech32()
        .unwrap();
    let mention = other.public_key().to_bech32().unwrap();
    let note = EventBuilder::text_note(format!(
        "replying, cc nostr:{mention} and quoting nostr:{quote_ref}"
    ))
    .tags([tag(&["e", &parent.id.to_hex(), "", "root"])])
    .sign_with_keys(&author)
    .unwrap();
    let reply = EventBuilder::text_note("a reply")
        .tags([
            tag(&["e", &note.id.to_hex(), "", "root"]),
            tag(&["p", &author.public_key().to_hex()]),
        ])
        .sign_with_keys(&replier)
        .unwrap();

    let mut follows = Vec::new();
    for i in 0..FOLLOWS {
        let hint = &net.hinted[i % HINTED].url;
        follows.push(tag(&["p", &Keys::generate().public_key().to_hex(), hint]));
    }
    let contacts = EventBuilder::new(Kind::ContactList, "")
        .tags(follows)
        .sign_with_keys(&author)
        .unwrap();
    let relay_list = EventBuilder::new(Kind::RelayList, "")
        .tags([
            tag(&["r", &net.hinted[0].url, "write"]),
            tag(&["r", &net.hinted[1].url, "read"]),
        ])
        .sign_with_keys(&author)
        .unwrap();

    for ev in [
        &parent,
        &quote,
        &note,
        &reply,
        &contacts,
        &relay_list,
        &profile(&author, "author"),
        &profile(&other, "other"),
        &profile(&replier, "replier"),
    ] {
        net.serve_everywhere(ev);
    }
    for _ in 0..5 {
        let reaction = EventBuilder::new(Kind::Reaction, "+")
            .tags([
                tag(&["e", &note.id.to_hex()]),
                tag(&["p", &author.public_key().to_hex()]),
            ])
            .sign_with_keys(&Keys::generate())
            .unwrap();
        net.serve_everywhere(&reaction);
    }

    World {
        author,
        note,
        other_author: other,
        replier,
    }
}

/// One measured step: the `REQ`s it sent and how many relays they reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Cost {
    reqs: usize,
    relays: usize,
    /// The slowest response among the step's requests.
    slowest: Duration,
}

async fn measure(app: &Notecrumbs, net: &Net, paths: &[String]) -> Cost {
    let before = net.snapshot();
    let total = net.reqs();
    let mut slowest = Duration::ZERO;
    for path in paths {
        let started = std::time::Instant::now();
        let _ = tokio::time::timeout(Duration::from_secs(30), serve_path(app, path))
            .await
            .expect("request finished");
        slowest = slowest.max(started.elapsed());
    }
    net.settle().await;
    if std::env::var("FANOUT_DUMP").is_ok() {
        for (i, (relay, from)) in net.all().zip(&before).enumerate() {
            for req in relay.reqs().iter().skip(*from) {
                eprintln!("  {paths:?} relay{i}: {req}");
            }
        }
    }
    Cost {
        reqs: net.reqs() - total,
        relays: net.relays_hit(&before),
        slowest,
    }
}

struct Report {
    note_cold: Cost,
    note_png_after_html: Cost,
    note_repeat_10: Cost,
    miss_first: Cost,
    miss_repeat_2: Cost,
    empty_profile_first: Cost,
    empty_profile_repeat_2: Cost,
    profile_cold: Cost,
    profile_other: Cost,
    pool_relays: usize,
    /// Whether the cold note's fetch brought in its reply author's profile.
    reply_author_fetched: bool,
}

async fn run(prefix: &str) -> Report {
    let net = Net::start().await;
    let world = build_world(&net);
    let app = gateway_app(prefix, &net).await;

    let nevent = nostr::nips::nip19::Nip19Event::new(world.note.id)
        .to_bech32()
        .unwrap();
    let note_cold = measure(&app, &net, &[format!("/{nevent}")]).await;
    let reply_author_fetched = {
        let txn = nostrdb::Transaction::new(&app.ndb).unwrap();
        app.ndb
            .get_profile_by_pubkey(&txn, &world.replier.public_key().to_bytes())
            .is_ok()
    };
    let note_png_after_html = measure(&app, &net, &[format!("/{nevent}.png")]).await;
    let repeat: Vec<String> = (0..10).map(|_| format!("/{nevent}")).collect();
    let note_repeat_10 = measure(&app, &net, &repeat).await;

    let missing = nostr::nips::nip19::Nip19Event::new(EventId::from_slice(&[9u8; 32]).unwrap())
        .to_bech32()
        .unwrap();
    let miss_first = measure(&app, &net, &[format!("/{missing}")]).await;
    let misses: Vec<String> = (0..2).map(|_| format!("/{missing}")).collect();
    let miss_repeat_2 = measure(&app, &net, &misses).await;

    let nobody = Keys::generate().public_key().to_bech32().unwrap();
    let empty_profile_first = measure(&app, &net, &[format!("/{nobody}")]).await;
    let empties: Vec<String> = (0..2).map(|_| format!("/{nobody}")).collect();
    let empty_profile_repeat_2 = measure(&app, &net, &empties).await;

    let npub = world.author.public_key().to_bech32().unwrap();
    let profile_cold = measure(&app, &net, &[format!("/{npub}")]).await;
    let other = world.other_author.public_key().to_bech32().unwrap();
    let profile_other = measure(&app, &net, &[format!("/{other}")]).await;

    let pool_relays = app.relay_pool.relay_stats().await.1;
    Report {
        note_cold,
        note_png_after_html,
        note_repeat_10,
        miss_first,
        miss_repeat_2,
        empty_profile_first,
        empty_profile_repeat_2,
        profile_cold,
        profile_other,
        pool_relays,
        reply_author_fetched,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn gateway_request_fanout() {
    let r = run("gateway-fanout").await;
    eprintln!(
        "fanout: note cold {:?}, png after html {:?}, note x10 {:?}, miss {:?} then x2 {:?}, \
         empty profile {:?} then x2 {:?}, profile cold {:?}, second profile {:?}, \
         pool relays {}",
        r.note_cold,
        r.note_png_after_html,
        r.note_repeat_10,
        r.miss_first,
        r.miss_repeat_2,
        r.empty_profile_first,
        r.empty_profile_repeat_2,
        r.profile_cold,
        r.profile_other,
        r.pool_relays
    );
    // A note already in nostrdb costs nothing more until its secondary
    // refresh is due.
    assert_eq!(r.note_png_after_html.reqs, 0);
    assert_eq!(r.note_repeat_10.reqs, 0);
    // A cold note: the note from each default relay, its stats in one REQ
    // to the relay it came from, then one pass for every unknown its page
    // shows (ids, then profiles), reply authors included.
    assert_eq!(r.note_cold.reqs, DEFAULTS + 1 + 2 * DEFAULTS);
    assert!(r.reply_author_fetched);
    // A miss is fetched once, then remembered: a dead link crawled over and
    // over, or a profile with nothing posted, doesn't go back to the relays.
    assert_eq!(r.miss_first.reqs, DEFAULTS);
    // ...and answered as soon as the relays have, not after waiting out
    // every timeout.
    assert!(
        r.miss_first.slowest < Duration::from_secs(2),
        "{:?}",
        r.miss_first
    );
    assert!(
        r.note_cold.slowest < Duration::from_secs(2),
        "{:?}",
        r.note_cold
    );
    assert_eq!(r.miss_repeat_2.reqs, 0);
    assert!(r.empty_profile_first.reqs > 0);
    assert_eq!(r.empty_profile_repeat_2.reqs, 0);
    // A profile is fetched from the default relays and its own write relay,
    // not its read relay or the relays its follows write to...
    assert_eq!(r.profile_cold.relays, DEFAULTS + 1);
    // ...and those don't stay in the way of the next profile.
    assert_eq!(r.profile_other.relays, DEFAULTS);
    assert_eq!(r.pool_relays, DEFAULTS + 1);
}

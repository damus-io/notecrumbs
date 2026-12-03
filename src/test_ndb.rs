//! Test helpers: a throwaway nostrdb, signed notes built in place, and an
//! ingest that waits until ndb has stored them.

use nostrdb::{Config as NdbConfig, Filter, Ndb, Note, NoteBuildOptions, NoteBuilder};
use std::time::Duration;

/// A fresh nostrdb under `target/test-dbs/{name}-{nanos}`.
pub fn temp_ndb(name: &str) -> Ndb {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::path::PathBuf::from("target/test-dbs").join(format!("{name}-{nanos}"));
    std::fs::create_dir_all(&dir).unwrap();
    Ndb::new(&dir.to_string_lossy(), &NdbConfig::new()).unwrap()
}

/// A note signed with `seckey`, with exactly this `created_at` and tags.
pub fn build_note(
    seckey: &[u8; 32],
    kind: u32,
    content: &str,
    created_at: u64,
    tags: &[&[&str]],
) -> Note<'static> {
    let mut builder = NoteBuilder::new()
        .kind(kind)
        .content(content)
        .created_at(created_at)
        .options(NoteBuildOptions::default().created_at(false).sign(seckey));
    for tag in tags {
        builder = builder.start_tag();
        for value in *tag {
            builder = builder.tag_str(value);
        }
    }
    builder.build().expect("build note")
}

/// Ingest `notes` and wait until ndb has stored them all.
pub async fn ingest(ndb: &Ndb, notes: &[Note<'static>]) {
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
}

//! Atom feeds for indexed users: `/feed.xml` for the personal-mode owner,
//! `/{username}/feed.xml` for a gateway user.
//!
//! A feed lists the same posts as the user's index page (`index_page`), the
//! newest [`FEED_SIZE`] of them, each entry identified by and linking to its
//! permalink.

use crate::{
    abbrev::abbreviate, config::IndexedUser, html, index_page, permalink, sitemap::xml_escape,
    Error, Notecrumbs,
};
use http_body_util::Full;
use hyper::{body::Bytes, header, Response, StatusCode};
use nostrdb::{Ndb, Note, Transaction};
use std::fmt::Write;

/// Entries per feed.
pub const FEED_SIZE: usize = 50;

/// A kind-1 note's entry title is its first ~this many bytes of text.
const NOTE_TITLE_LEN: usize = 80;

const KIND_ARTICLE: u32 = 30023;

/// The feed's own fields, as raw text; [`write_feed`] escapes them.
struct FeedHead<'a> {
    /// `{base}/`, the `xml:base` that resolves the site-relative mention
    /// links in note bodies.
    base: &'a str,
    feed_url: &'a str,
    index_url: &'a str,
    author: &'a str,
    subtitle: &'a str,
    updated: u64,
}

/// One entry, as raw text; [`write_feed`] escapes it.
struct Entry {
    /// The permalink: the entry's `id` and its `link`.
    url: String,
    title: String,
    published: u64,
    updated: u64,
    summary: Option<String>,
    /// HTML, sent as `<content type="html">`.
    content_html: String,
}

/// The newest [`FEED_SIZE`] posts of `pubkey`'s index, newest first.
pub fn feed_posts<'a>(ndb: &Ndb, txn: &'a Transaction, pubkey: &[u8; 32]) -> Vec<Note<'a>> {
    let mut posts = Vec::new();
    let mut before = None;
    loop {
        let page = index_page::index_page(ndb, txn, pubkey, before);
        posts.extend(page.posts);
        match page.older {
            Some(older) if posts.len() < FEED_SIZE => before = Some(older),
            _ => break,
        }
    }
    posts.truncate(FEED_SIZE);
    posts
}

/// Serve `user`'s Atom feed.
pub fn serve_feed(app: &Notecrumbs, user: &IndexedUser) -> Result<Response<Full<Bytes>>, Error> {
    let xml = atom_feed(app, user)?;
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/atom+xml; charset=utf-8")
        .header(header::CACHE_CONTROL, "public, max-age=300")
        .body(Full::new(Bytes::from(xml)))?)
}

/// `user`'s Atom feed document.
fn atom_feed(app: &Notecrumbs, user: &IndexedUser) -> Result<String, Error> {
    let txn = Transaction::new(&app.ndb)?;
    let profile_rec = app.ndb.get_profile_by_pubkey(&txn, &user.pubkey).ok();
    let text = html::ProfileText::new(profile_rec.as_ref().and_then(|r| r.record().profile()));

    let entries: Vec<Entry> = feed_posts(&app.ndb, &txn, &user.pubkey)
        .iter()
        .map(|note| entry(app, &txn, note))
        .collect();

    let base = format!("{}/", app.config.base_url);
    let feed_url = app.config.feed_url(user);
    let index_url = app.config.index_url(user);
    let head = FeedHead {
        base: &base,
        feed_url: &feed_url,
        index_url: &index_url,
        author: text.display_name,
        subtitle: text.about,
        updated: entries.iter().map(|e| e.updated).max().unwrap_or(0),
    };
    let mut xml = String::new();
    write_feed(&mut xml, &head, &entries);
    Ok(xml)
}

/// The entry for one listed post: an article's title, summary and rendered
/// markdown, or a note's leading text and rendered body.
fn entry(app: &Notecrumbs, txn: &Transaction, note: &Note) -> Entry {
    let url = html::canonical_url(app, note);
    if note.kind() == KIND_ARTICLE {
        let meta = html::extract_article_metadata(note);
        let published = meta.published_at.unwrap_or_else(|| note.created_at());
        let nonblank =
            |s: Option<String>| s.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        Entry {
            url,
            title: nonblank(meta.title).unwrap_or_else(|| note_title(note.content())),
            published,
            updated: note.created_at().max(published),
            summary: nonblank(meta.summary),
            content_html: html::render_markdown(note.content()),
        }
    } else {
        Entry {
            url,
            title: note_title(note.content()),
            published: note.created_at(),
            updated: note.created_at(),
            summary: None,
            content_html: html::note_body_html(&app.ndb, txn, note),
        }
    }
}

/// A note's entry title: its text with whitespace collapsed, cut at a word
/// boundary near [`NOTE_TITLE_LEN`] bytes with an ellipsis.
fn note_title(content: &str) -> String {
    let flat = html::collapse_whitespace(content);
    if flat.is_empty() {
        return "Note".to_string();
    }
    if flat.len() <= NOTE_TITLE_LEN {
        return flat;
    }
    let cut = abbreviate(&flat, NOTE_TITLE_LEN);
    let cut = match cut.rsplit_once(' ') {
        Some((words, _)) if !words.is_empty() => words,
        _ => cut,
    };
    format!("{cut}…")
}

/// An RFC 3339 UTC timestamp, as Atom's dates want.
fn rfc3339(timestamp: u64) -> String {
    let (y, m, d) = permalink::utc_date(timestamp);
    let secs = timestamp % 86_400;
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
}

fn write_feed(xml: &mut String, head: &FeedHead, entries: &[Entry]) {
    let _ = write!(
        xml,
        r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom" xml:base="{base}">
  <id>{feed_url}</id>
  <title>{author}</title>
"#,
        base = xml_escape(head.base),
        feed_url = xml_escape(head.feed_url),
        author = xml_escape(head.author),
    );
    if !head.subtitle.is_empty() {
        let _ = writeln!(xml, "  <subtitle>{}</subtitle>", xml_escape(head.subtitle));
    }
    let _ = write!(
        xml,
        r#"  <link rel="self" type="application/atom+xml" href="{feed_url}"/>
  <link rel="alternate" type="text/html" href="{index_url}"/>
  <updated>{updated}</updated>
  <author><name>{author}</name><uri>{index_url}</uri></author>
  <generator uri="https://github.com/damus-io/notecrumbs">notecrumbs</generator>
"#,
        feed_url = xml_escape(head.feed_url),
        index_url = xml_escape(head.index_url),
        updated = rfc3339(head.updated),
        author = xml_escape(head.author),
    );
    for entry in entries {
        let url = xml_escape(&entry.url);
        let _ = write!(
            xml,
            r#"  <entry>
    <id>{url}</id>
    <link rel="alternate" type="text/html" href="{url}"/>
    <title>{title}</title>
    <published>{published}</published>
    <updated>{updated}</updated>
"#,
            title = xml_escape(&entry.title),
            published = rfc3339(entry.published),
            updated = rfc3339(entry.updated),
        );
        if let Some(summary) = &entry.summary {
            let _ = writeln!(xml, "    <summary>{}</summary>", xml_escape(summary));
        }
        let _ = write!(
            xml,
            "    <content type=\"html\">{}</content>\n  </entry>\n",
            xml_escape(&entry.content_html)
        );
    }
    xml.push_str("</feed>\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339_formats_utc() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_704_110_400), "2024-01-01T12:00:00Z");
        assert_eq!(rfc3339(1_709_251_199), "2024-02-29T23:59:59Z");
        assert_eq!(rfc3339(1_709_251_200 + 3661), "2024-03-01T01:01:01Z");
    }

    #[test]
    fn note_title_cuts_at_a_word() {
        assert_eq!(note_title("  hello\n\nworld  "), "hello world");
        assert_eq!(note_title(""), "Note");
        assert_eq!(note_title(" \n "), "Note");
        let long = "word ".repeat(30);
        let title = note_title(&long);
        assert!(title.ends_with("word…"), "{title}");
        assert!(title.len() <= NOTE_TITLE_LEN + "…".len(), "{title}");
        // One unbroken run is cut on a char boundary.
        let title = note_title(&"é".repeat(60));
        assert!(title.ends_with('…') && title.len() <= NOTE_TITLE_LEN + "…".len());
    }

    fn sample_feed(entries: &[Entry]) -> String {
        let mut xml = String::new();
        write_feed(
            &mut xml,
            &FeedHead {
                base: "https://example.com/",
                feed_url: "https://example.com/jb55/feed.xml",
                index_url: "https://example.com/jb55",
                author: "Will & <friends>",
                subtitle: "",
                updated: 1_704_110_400,
            },
            entries,
        );
        xml
    }

    fn child<'a, 'input>(
        node: roxmltree::Node<'a, 'input>,
        name: &str,
    ) -> roxmltree::Node<'a, 'input> {
        node.children()
            .find(|n| n.has_tag_name(name))
            .unwrap_or_else(|| panic!("<{name}>"))
    }

    #[test]
    fn feed_escapes_markup_and_cdata_ends() {
        let xml = sample_feed(&[Entry {
            url: "https://example.com/jb55/2024/01/01/a-b-0123456789ab?x=1&y=2".to_string(),
            title: "<script> & ]]>".to_string(),
            published: 1_704_110_400,
            updated: 1_704_110_400,
            summary: Some("sum & mary".to_string()),
            content_html: "<p>a &amp; b ]]> \u{1}</p>".to_string(),
        }]);
        assert!(!xml.contains("]]>"), "{xml}");
        assert!(!xml.contains("<script>") && !xml.contains("<p>"), "{xml}");

        let doc = roxmltree::Document::parse(&xml).expect("feed parses as XML");
        let feed = doc.root_element();
        assert_eq!(feed.tag_name().name(), "feed");
        assert_eq!(
            feed.tag_name().namespace(),
            Some("http://www.w3.org/2005/Atom")
        );
        assert_eq!(child(feed, "title").text(), Some("Will & <friends>"));
        assert!(feed.children().all(|n| !n.has_tag_name("subtitle")));
        assert_eq!(child(feed, "updated").text(), Some("2024-01-01T12:00:00Z"));
        let entry = child(feed, "entry");
        assert_eq!(child(entry, "title").text(), Some("<script> & ]]>"));
        assert_eq!(
            child(entry, "id").text(),
            Some("https://example.com/jb55/2024/01/01/a-b-0123456789ab?x=1&y=2")
        );
        assert_eq!(child(entry, "summary").text(), Some("sum & mary"));
        let content = child(entry, "content");
        assert_eq!(content.attribute("type"), Some("html"));
        // The control char is dropped; the HTML survives as text.
        assert_eq!(content.text(), Some("<p>a &amp; b ]]> </p>"));
    }

    #[test]
    fn empty_feed_is_valid() {
        let xml = sample_feed(&[]);
        let doc = roxmltree::Document::parse(&xml).expect("feed parses as XML");
        assert_eq!(
            doc.root_element()
                .children()
                .filter(|n| n.has_tag_name("entry"))
                .count(),
            0
        );
    }
}

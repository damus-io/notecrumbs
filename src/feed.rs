//! Feeds for indexed users, as Atom (`feed.xml`) and JSON Feed 1.1
//! (`feed.json`): `/feed.{xml,json}` for the personal-mode owner,
//! `/{username}/feed.{xml,json}` for a gateway user.
//!
//! A feed lists the same posts as the user's index page (`index_page`), the
//! newest [`FEED_SIZE`] of them, each entry identified by and linking to its
//! permalink. Both formats render one set of [`Entry`]s; the JSON Feed's
//! items also carry the signed event and its parsed blocks under `_nostr`,
//! so a client off-site can render them. Feeds are public and sent with
//! `Access-Control-Allow-Origin: *`.

use crate::{
    abbrev::abbreviate, config::IndexedUser, html, index_page, permalink, sitemap::xml_escape,
    Error, Notecrumbs,
};
use http_body_util::Full;
use hyper::{body::Bytes, header, Response, StatusCode};
use nostrdb::{Note, Transaction};
use std::fmt::Write as _;
use std::io::Write as _;

/// Entries per feed.
pub const FEED_SIZE: usize = 50;

/// A kind-1 note's entry title is its first ~this many bytes of text.
const NOTE_TITLE_LEN: usize = 80;

const KIND_ARTICLE: u32 = 30023;

/// A feed's format, named by its file: `feed.xml` or `feed.json`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeedFormat {
    Atom,
    Json,
}

impl FeedFormat {
    /// The format a feed path's last segment names, if it is a feed.
    pub fn from_file_name(file: &str) -> Option<Self> {
        match file {
            "feed.xml" => Some(FeedFormat::Atom),
            "feed.json" => Some(FeedFormat::Json),
            _ => None,
        }
    }

    fn content_type(self) -> &'static str {
        match self {
            FeedFormat::Atom => "application/atom+xml; charset=utf-8",
            FeedFormat::Json => "application/feed+json; charset=utf-8",
        }
    }
}

/// The feed's own fields, as raw text; each writer escapes them.
struct FeedHead<'a> {
    /// `{base}/`, Atom's `xml:base`.
    base: &'a str,
    /// This feed's own URL, in its format.
    feed_url: &'a str,
    index_url: &'a str,
    /// The feed's `<title>`: the author's name, or in personal mode the
    /// site's title (see [`html::site_title`]).
    title: &'a str,
    author: &'a str,
    subtitle: &'a str,
    /// The author's profile picture, the JSON Feed's icon and avatar.
    picture: Option<&'a str>,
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
    /// HTML, sent as `<content type="html">`. Mention links are absolute.
    content_html: String,
    /// An article's header image.
    image: Option<String>,
}

/// Serve `user`'s feed in `format`.
pub fn serve_feed(
    app: &Notecrumbs,
    user: &IndexedUser,
    format: FeedFormat,
) -> Result<Response<Full<Bytes>>, Error> {
    let body = feed_document(app, user, format)?;
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, format.content_type())
        .header(header::CACHE_CONTROL, "public, max-age=300")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .body(Full::new(Bytes::from(body)))?)
}

/// `user`'s feed document in `format`.
fn feed_document(
    app: &Notecrumbs,
    user: &IndexedUser,
    format: FeedFormat,
) -> Result<Vec<u8>, Error> {
    let txn = Transaction::new(&app.ndb)?;
    let profile_rec = app.ndb.get_profile_by_pubkey(&txn, &user.pubkey).ok();
    let text = html::ProfileText::new(profile_rec.as_ref().and_then(|r| r.record().profile()));

    let posts = index_page::newest_posts(&app.ndb, &txn, &user.pubkey, FEED_SIZE);
    let entries: Vec<Entry> = posts.iter().map(|note| entry(app, &txn, note)).collect();

    let base = format!("{}/", app.config.base_url);
    let feed_url = match format {
        FeedFormat::Atom => app.config.feed_url(user),
        FeedFormat::Json => app.config.json_feed_url(user),
    };
    let index_url = app.config.index_url(user);
    let title = html::feed_title(&app.config, user, text.display_name);
    let head = FeedHead {
        base: &base,
        feed_url: &feed_url,
        index_url: &index_url,
        title: &title,
        author: text.display_name,
        subtitle: text.about,
        picture: text.picture,
        updated: entries.iter().map(|e| e.updated).max().unwrap_or(0),
    };
    match format {
        FeedFormat::Atom => {
            let mut xml = String::new();
            write_feed(&mut xml, &head, &entries);
            Ok(xml.into_bytes())
        }
        FeedFormat::Json => {
            let mut json = Vec::new();
            write_json_feed(&mut json, app, &txn, &head, &posts, &entries)?;
            Ok(json)
        }
    }
}

/// The entry for one listed post: an article's title, summary and rendered
/// markdown, or a note's leading text and rendered body.
fn entry(app: &Notecrumbs, txn: &Transaction, note: &Note) -> Entry {
    let url = html::canonical_url(&app.config, note);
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
            image: nonblank(meta.image),
        }
    } else {
        Entry {
            url,
            title: note_title(note.content()),
            published: note.created_at(),
            updated: note.created_at(),
            summary: None,
            content_html: html::note_body_html(&app.ndb, txn, note, &app.config.base_url),
            image: None,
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
  <title>{title}</title>
"#,
        base = xml_escape(head.base),
        feed_url = xml_escape(head.feed_url),
        title = xml_escape(head.title),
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

/// Write a JSON Feed 1.1 document (<https://jsonfeed.org/version/1.1>):
/// one item per post, `entries[i]` being `posts[i]`'s entry. Notes have no
/// `title` (JSON Feed's microblog convention); articles do. Each item's
/// `_nostr` extension has the signed `event` and its `blocks`, the shape
/// [`html::write_note_blocks`] documents.
fn write_json_feed(
    out: &mut Vec<u8>,
    app: &Notecrumbs,
    txn: &Transaction,
    head: &FeedHead,
    posts: &[Note],
    entries: &[Entry],
) -> Result<(), Error> {
    debug_assert_eq!(posts.len(), entries.len());
    out.extend_from_slice(br#"{"version":"https://jsonfeed.org/version/1.1""#);
    json_field(out, "title", head.title)?;
    json_field(out, "home_page_url", head.index_url)?;
    json_field(out, "feed_url", head.feed_url)?;
    if !head.subtitle.is_empty() {
        json_field(out, "description", head.subtitle)?;
    }
    if let Some(picture) = head.picture {
        json_field(out, "icon", picture)?;
        json_field(out, "favicon", picture)?;
    }
    out.extend_from_slice(br#","authors":[{"name":"#);
    serde_json::to_writer(&mut *out, head.author)?;
    json_field(out, "url", head.index_url)?;
    if let Some(picture) = head.picture {
        json_field(out, "avatar", picture)?;
    }
    out.extend_from_slice(br#"}],"items":["#);
    for (i, (note, entry)) in posts.iter().zip(entries).enumerate() {
        if i != 0 {
            out.push(b',');
        }
        out.extend_from_slice(br#"{"id":"#);
        serde_json::to_writer(&mut *out, &entry.url)?;
        json_field(out, "url", &entry.url)?;
        if note.kind() == KIND_ARTICLE {
            json_field(out, "title", &entry.title)?;
        }
        if let Some(summary) = &entry.summary {
            json_field(out, "summary", summary)?;
        }
        json_field(out, "content_html", &entry.content_html)?;
        json_field(out, "content_text", note.content())?;
        if let Some(image) = &entry.image {
            json_field(out, "image", image)?;
        }
        json_field(out, "date_published", &rfc3339(entry.published))?;
        if entry.updated != entry.published {
            json_field(out, "date_modified", &rfc3339(entry.updated))?;
        }
        write!(out, r#","_nostr":{{"event":{},"blocks":"#, note.json()?)?;
        html::write_note_blocks(out, app, txn, note)?;
        out.extend_from_slice(b"}}");
    }
    out.extend_from_slice(b"]}\n");
    Ok(())
}

/// Append `,"key":"value"` to a JSON object being written.
fn json_field(out: &mut Vec<u8>, key: &str, value: &str) -> Result<(), Error> {
    out.push(b',');
    serde_json::to_writer(&mut *out, key)?;
    out.push(b':');
    serde_json::to_writer(&mut *out, value)?;
    Ok(())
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
                title: "Will & <friends>",
                author: "Will & <friends>",
                subtitle: "",
                picture: None,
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
            image: None,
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

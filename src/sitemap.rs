//! Sitemap generation for SEO
//!
//! Generates XML sitemaps from cached events in nostrdb to help search engines
//! discover and index Nostr content rendered by notecrumbs.

use crate::{
    config::{Config, IndexedUser},
    html, index_page,
};

use nostr_sdk::ToBech32;
use nostrdb::{Filter, Ndb, Note, Transaction};
use std::collections::HashSet;
use std::fmt::Write;
use std::time::Instant;

const KIND_NOTE: u64 = 1;
const KIND_ARTICLE: u64 = 30023;

/// Maximum URLs per sitemap (XML sitemap standard limit is 50,000)
const MAX_SITEMAP_URLS: u64 = 10000;

/// Lookback period for notes (90 days) - shorter for timely content
const NOTES_LOOKBACK_DAYS: u64 = 90;

/// Lookback period for articles (365 days) - longer for evergreen content
const ARTICLES_LOOKBACK_DAYS: u64 = 365;

/// Calculate Unix timestamp for N days ago
fn days_ago(days: u64) -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .saturating_sub(days * 24 * 60 * 60)
}

/// Escape special XML characters in a string, dropping the control
/// characters XML 1.0 forbids outright (a note may contain them, and one
/// would make the whole document unparseable).
pub(crate) fn xml_escape(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\t' | '\n' | '\r' => result.push(c),
            c if (c as u32) < 0x20 => {}
            '\u{FFFE}' | '\u{FFFF}' => {}
            '&' => result.push_str("&amp;"),
            '<' => result.push_str("&lt;"),
            '>' => result.push_str("&gt;"),
            '"' => result.push_str("&quot;"),
            '\'' => result.push_str("&apos;"),
            _ => result.push(c),
        }
    }
    result
}

/// Format a Unix timestamp as an ISO 8601 date (YYYY-MM-DD)
fn format_lastmod(timestamp: u64) -> String {
    use std::time::{Duration, UNIX_EPOCH};

    let datetime = UNIX_EPOCH + Duration::from_secs(timestamp);
    let secs_since_epoch = datetime
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    // Simple date formatting without external dependencies
    let days_since_epoch = secs_since_epoch / 86400;
    let mut year = 1970i32;
    let mut remaining_days = days_since_epoch as i32;

    loop {
        let days_in_year = if is_leap_year(year) { 366 } else { 365 };
        if remaining_days < days_in_year {
            break;
        }
        remaining_days -= days_in_year;
        year += 1;
    }

    let is_leap = is_leap_year(year);
    let days_in_months: [i32; 12] = if is_leap {
        [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    } else {
        [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    };

    let mut month = 1u32;
    for days in days_in_months {
        if remaining_days < days {
            break;
        }
        remaining_days -= days;
        month += 1;
    }

    let day = remaining_days + 1;

    format!("{:04}-{:02}-{:02}", year, month, day)
}

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

/// Entry in the sitemap. `loc` is the raw URL; [`Sitemap::to_xml`]
/// escapes it.
struct SitemapEntry {
    loc: String,
    lastmod: Option<u64>,
    priority: &'static str,
    changefreq: &'static str,
}

/// The entries collected so far, each URL once, plus per-type counts for
/// the metrics.
#[derive(Default)]
struct Sitemap {
    entries: Vec<SitemapEntry>,
    seen: HashSet<String>,
    notes: u64,
    articles: u64,
    profiles: u64,
}

impl Sitemap {
    /// Add `entry` unless its URL is already listed (every version of an
    /// article shares one canonical URL). Returns whether it was added.
    fn push(&mut self, entry: SitemapEntry) -> bool {
        if !self.seen.insert(entry.loc.clone()) {
            return false;
        }
        self.entries.push(entry);
        true
    }

    /// Add a kind-1 note or kind-30023 article at its canonical URL.
    fn push_post(&mut self, config: &Config, note: &Note) {
        let is_article = u64::from(note.kind()) == KIND_ARTICLE;
        let added = self.push(SitemapEntry {
            loc: html::canonical_url(config, note),
            lastmod: Some(note.created_at()),
            priority: if is_article { "0.9" } else { "0.8" },
            changefreq: "weekly",
        });
        match (added, is_article) {
            (false, _) => {}
            (true, true) => self.articles += 1,
            (true, false) => self.notes += 1,
        }
    }

    fn to_xml(&self) -> String {
        let mut xml = String::with_capacity(self.entries.len() * 200);
        xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
        xml.push_str("<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n");
        for entry in &self.entries {
            let _ = write!(xml, "  <url>\n    <loc>{}</loc>\n", xml_escape(&entry.loc));
            if let Some(lastmod) = entry.lastmod {
                let _ = writeln!(xml, "    <lastmod>{}</lastmod>", format_lastmod(lastmod));
            }
            let _ = write!(
                xml,
                "    <changefreq>{}</changefreq>\n    <priority>{}</priority>\n  </url>\n",
                entry.changefreq, entry.priority
            );
        }
        xml.push_str("</urlset>\n");
        xml
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Generate sitemap XML from cached events in nostrdb.
///
/// Personal mode lists only the owner's blog: `/` and the permalinks of the
/// posts its index lists. Gateway mode lists recent cached notes, articles
/// and profiles by anyone, at their canonical URLs (permalinks for indexed
/// users, relay-less bech32 otherwise), plus each indexed user's index page.
pub fn generate_sitemap(ndb: &Ndb, config: &Config) -> Result<String, nostrdb::Error> {
    let start = Instant::now();
    let txn = Transaction::new(ndb)?;

    let mut sitemap = Sitemap::default();
    match config.owner() {
        Some(owner) => personal_entries(ndb, &txn, config, owner, &mut sitemap),
        None => gateway_entries(ndb, &txn, config, &mut sitemap),
    }
    let xml = sitemap.to_xml();

    // Record metrics (aggregate stats, not user-tracking)
    let duration = start.elapsed();
    metrics::counter!("sitemap_generations_total", 1);
    metrics::gauge!(
        "sitemap_generation_duration_seconds",
        duration.as_secs_f64()
    );
    metrics::gauge!("sitemap_urls_total", sitemap.entries.len() as f64);
    metrics::gauge!("sitemap_notes_count", sitemap.notes as f64);
    metrics::gauge!("sitemap_articles_count", sitemap.articles as f64);
    metrics::gauge!("sitemap_profiles_count", sitemap.profiles as f64);

    Ok(xml)
}

/// The owner's index (`/`) and every post it lists, newest first. Replies
/// and other authors' notes are left out: they render, but carry noindex
/// (see `Config::noindex`).
fn personal_entries(
    ndb: &Ndb,
    txn: &Transaction,
    config: &Config,
    owner: &IndexedUser,
    sitemap: &mut Sitemap,
) {
    let posts = index_page::newest_posts(ndb, txn, &owner.pubkey, MAX_SITEMAP_URLS as usize);
    sitemap.push(SitemapEntry {
        loc: config.index_url(owner),
        lastmod: Some(posts.first().map(|n| n.created_at()).unwrap_or_else(now)),
        priority: "1.0",
        changefreq: "daily",
    });
    for note in &posts {
        sitemap.push_post(config, note);
    }
}

fn gateway_entries(ndb: &Ndb, txn: &Transaction, config: &Config, sitemap: &mut Sitemap) {
    sitemap.push(SitemapEntry {
        loc: config.base_url.clone(),
        lastmod: Some(now()),
        priority: "1.0",
        changefreq: "daily",
    });

    // Indexed users' index pages, dated by their newest post.
    for user in &config.users {
        let newest = Filter::new()
            .authors([&user.pubkey])
            .kinds([KIND_NOTE, KIND_ARTICLE])
            .limit(1)
            .build();
        let lastmod = ndb
            .query(txn, &[newest], 1)
            .unwrap_or_default()
            .first()
            .map(|r| r.note.created_at());
        if sitemap.push(SitemapEntry {
            loc: config.index_url(user),
            lastmod,
            priority: "0.9",
            changefreq: "daily",
        }) {
            sitemap.profiles += 1;
        }
    }

    // Recent notes (kind:1); the since filter favours fresh content.
    let notes_filter = Filter::new()
        .kinds([KIND_NOTE])
        .since(days_ago(NOTES_LOOKBACK_DAYS))
        .limit(MAX_SITEMAP_URLS)
        .build();
    for result in ndb
        .query(txn, &[notes_filter], MAX_SITEMAP_URLS as i32)
        .unwrap_or_default()
    {
        sitemap.push_post(config, &result.note);
    }

    // Long-form articles (kind:30023), with a longer lookback for
    // evergreen content. Articles without a d tag are skipped: their
    // address would be ambiguous.
    let articles_filter = Filter::new()
        .kinds([KIND_ARTICLE])
        .since(days_ago(ARTICLES_LOOKBACK_DAYS))
        .limit(MAX_SITEMAP_URLS)
        .build();
    for result in ndb
        .query(txn, &[articles_filter], MAX_SITEMAP_URLS as i32)
        .unwrap_or_default()
    {
        let has_d = result.note.tags().iter().any(|tag| {
            tag.count() >= 2
                && tag.get_str(0) == Some("d")
                && tag.get_str(1).is_some_and(|d| !d.is_empty())
        });
        if has_d {
            sitemap.push_post(config, &result.note);
        }
    }

    // Profiles (kind:0), no since filter: they update less often. Indexed
    // users are already listed by their index page.
    let profiles_filter = Filter::new().kinds([0]).limit(MAX_SITEMAP_URLS).build();
    for result in ndb
        .query(txn, &[profiles_filter], MAX_SITEMAP_URLS as i32)
        .unwrap_or_default()
    {
        let note = &result.note;
        if config.user_by_pubkey(note.pubkey()).is_some() {
            continue;
        }
        let Ok(pk) = nostr_sdk::PublicKey::from_slice(note.pubkey()) else {
            continue;
        };
        // to_bech32() returns Result<String, Infallible>, so unwrap is safe
        let npub = pk.to_bech32().unwrap();
        if sitemap.push(SitemapEntry {
            loc: format!("{}/{npub}", config.base_url),
            lastmod: Some(note.created_at()),
            priority: "0.7",
            changefreq: "weekly",
        }) {
            sitemap.profiles += 1;
        }
    }
}

/// Generate robots.txt content
pub fn generate_robots_txt(base_url: &str) -> String {
    format!(
        "User-agent: *\n\
         Allow: /\n\
         Allow: /.well-known/nostr.json\n\
         Disallow: /metrics\n\
         Disallow: /*.json\n\
         \n\
         Sitemap: {}/sitemap.xml\n",
        base_url
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Mode;
    use crate::permalink;
    use crate::test_ndb::{build_note, ingest, temp_ndb};

    const OWNER_SK: [u8; 32] = [9u8; 32];
    const STRANGER_SK: [u8; 32] = [8u8; 32];

    fn config(mode: Mode, users: Vec<IndexedUser>) -> Config {
        Config {
            mode,
            base_url: "https://example.com".to_string(),
            bind: "127.0.0.1:0".parse().unwrap(),
            db_dir: "target/test-dbs".into(),
            relays: vec![],
            users,
        }
    }

    /// The `<loc>` of every `<url>`, in document order.
    fn locs(xml: &str) -> Vec<String> {
        let doc = roxmltree::Document::parse(xml).expect("sitemap parses as XML");
        doc.descendants()
            .filter(|n| n.has_tag_name("loc"))
            .map(|n| n.text().unwrap_or_default().to_string())
            .collect()
    }

    fn note1(note: &Note) -> String {
        let id = nostr_sdk::EventId::from_slice(note.id()).unwrap();
        format!("https://example.com/{}", id.to_bech32().unwrap())
    }

    /// Owner posts, an owner reply, and a stranger's reply to the owner.
    fn sample_notes(t: u64) -> Vec<Note<'static>> {
        let parent = "0101010101010101010101010101010101010101010101010101010101010101";
        vec![
            build_note(&OWNER_SK, 1, "hello world from me", t, &[]),
            build_note(&OWNER_SK, 30023, "body", t + 1, &[&["d", "My Post"]]),
            build_note(&OWNER_SK, 30023, "body v2", t + 2, &[&["d", "My Post"]]),
            build_note(
                &OWNER_SK,
                1,
                "my reply",
                t + 3,
                &[&["e", parent, "", "root"]],
            ),
            build_note(
                &STRANGER_SK,
                1,
                "nice post",
                t + 4,
                &[&["e", parent, "", "root"]],
            ),
        ]
    }

    #[tokio::test]
    async fn personal_sitemap_lists_only_the_owners_index() {
        let ndb = temp_ndb("sitemap-personal");
        // Older than the gateway lookback: personal mode lists everything.
        let t = 1_704_110_400;
        let notes = sample_notes(t);
        ingest(&ndb, &notes).await;
        let owner = IndexedUser {
            name: None,
            pubkey: *notes[0].pubkey(),
        };
        let xml = generate_sitemap(&ndb, &config(Mode::Personal, vec![owner])).unwrap();
        assert_eq!(
            locs(&xml),
            vec![
                "https://example.com/".to_string(),
                "https://example.com/2024/01/01/my-post".to_string(),
                "https://example.com/2024/01/01/hello-world-from-me-".to_string()
                    + &permalink::short_id(notes[0].id()),
            ]
        );
        // `/` is dated by the newest listed post.
        assert!(xml.contains("<lastmod>2024-01-01</lastmod>"), "{xml}");
    }

    #[tokio::test]
    async fn gateway_sitemap_uses_permalinks_for_indexed_users() {
        let ndb = temp_ndb("sitemap-gateway");
        let t = days_ago(1);
        let notes = sample_notes(t);
        ingest(&ndb, &notes).await;
        let jb55 = IndexedUser {
            name: Some("jb55".to_string()),
            pubkey: *notes[0].pubkey(),
        };
        let config = config(Mode::Gateway, vec![jb55]);
        let canonical = |i: usize| html::canonical_url(&config, &notes[i]);
        // Sanity: indexed users' URLs are permalinks under their name.
        assert!(canonical(0).starts_with("https://example.com/jb55/"));

        let got = locs(&generate_sitemap(&ndb, &config).unwrap());
        let expected = [
            "https://example.com".to_string(),
            "https://example.com/jb55".to_string(),
            canonical(0),
            canonical(1),
            canonical(3),
            note1(&notes[4]),
        ];
        for url in &expected {
            assert!(got.contains(url), "missing {url} in {got:?}");
        }
        // Both article versions share one URL and are listed once.
        assert_eq!(got.len(), expected.len(), "{got:?}");
    }

    #[test]
    fn test_xml_escape() {
        assert_eq!(xml_escape("hello"), "hello");
        assert_eq!(xml_escape("a&b"), "a&amp;b");
        assert_eq!(xml_escape("<tag>"), "&lt;tag&gt;");
        assert_eq!(xml_escape("\"quoted\""), "&quot;quoted&quot;");
        assert_eq!(xml_escape("a\u{0}b\u{1b}c\td\n"), "abc\td\n");
    }

    #[test]
    fn test_format_lastmod() {
        // 2024-01-01 00:00:00 UTC = 1704067200
        assert_eq!(format_lastmod(1704067200), "2024-01-01");
        // 2023-06-15 12:00:00 UTC = 1686830400
        assert_eq!(format_lastmod(1686830400), "2023-06-15");
    }

    #[test]
    fn test_is_leap_year() {
        assert!(is_leap_year(2000));
        assert!(is_leap_year(2024));
        assert!(!is_leap_year(1900));
        assert!(!is_leap_year(2023));
    }

    #[test]
    fn test_days_ago_range() {
        let start = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let cutoff = days_ago(1);
        let end = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let start_cutoff = start.saturating_sub(86400);
        let end_cutoff = end.saturating_sub(86400);
        assert!(cutoff >= start_cutoff);
        assert!(cutoff <= end_cutoff);
    }

    #[test]
    fn test_robots_txt_format() {
        let robots = generate_robots_txt("https://example.com");
        assert!(robots.contains("User-agent: *"));
        assert!(robots.contains("Allow: /"));
        assert!(robots.contains("Disallow: /metrics"));
        assert!(robots.contains("Sitemap: https://example.com/sitemap.xml\n"));
    }
}

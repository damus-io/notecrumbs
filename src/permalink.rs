//! Human-friendly permalinks for indexed users' notes.
//!
//! The URL scheme is `/{prefix?}/{yyyy}/{mm}/{dd}/{slug}`:
//!
//! - **kind 1**: the date is the UTC date of `created_at`; the slug is the
//!   first few words of the content ([`note_slug_words`]) plus `-` and the
//!   first 6 hex chars of the note id ([`short_id`]), e.g.
//!   `/jb55/2024/01/01/a-short-note-abc12f`.
//! - **kind 30023**: the date is the `published_at` tag, falling back to
//!   `created_at`; the slug is the slugified `d` tag with no id suffix, so it
//!   stays stable across edits.
//!
//! `prefix` is the indexed user's username in gateway mode and absent in
//! personal mode.
//!
//! Building and parsing are pure. [`resolve`] maps a parsed [`Permalink`]
//! back to a note with bounded nostrdb queries: the author's notes on that
//! UTC day ([`utc_day_bounds`]) matched by id prefix and, when several share
//! it, by slug words ([`split_short_id`]), or the author's articles matched
//! by slug.
//!
//! **Encoding.** Slugs keep Unicode letters and digits, so paths built here
//! may contain non-ASCII characters. They are returned *unencoded*:
//! percent-encoding happens at the HTML/header boundary, and
//! [`parse_permalink`] takes the already **decoded** request path.

use nostrdb::{Filter, Ndb, Note, NoteKey, Transaction};
use percent_encoding::{utf8_percent_encode, AsciiSet, CONTROLS};

/// Longest slug we emit, in bytes (cut at a char boundary).
pub const MAX_SLUG_LEN: usize = 60;

/// How many content words a kind-1 slug takes.
const SLUG_WORDS: usize = 6;

/// Hex chars of the note id appended to kind-1 slugs.
const SHORT_ID_HEX_LEN: usize = 6;

const KIND_NOTE: u32 = 1;
const KIND_ARTICLE: u32 = 30023;

const SECS_PER_DAY: u64 = 86_400;

/// Most kind-1 notes one author is expected to post in a 3-day window.
const DAY_QUERY_LIMIT: u64 = 1000;

/// Most article versions scanned per author when matching a slug.
const ARTICLE_QUERY_LIMIT: u64 = 500;

/// Bytes percent-encoded in a path: controls, space and the characters that
/// would end or change the meaning of a path or attribute. Non-ASCII is
/// always encoded; `/` is kept.
const PATH_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}');

/// A parsed permalink path. Borrows from the path it was parsed from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Permalink<'a> {
    /// The username segment; `None` for prefix-less (personal mode) paths.
    pub prefix: Option<&'a str>,
    /// `(year, month, day)` in UTC, already checked to be a real date.
    pub date: (i32, u32, u32),
    /// The whole last segment, minus any `.png`: for kind 1 this is
    /// `words-abc12f` (see [`split_short_id`]), for kind 30023 the
    /// slugified `d` tag.
    pub slug: &'a str,
    /// The path ended in `.png`: serve the OG image instead of the page.
    pub png: bool,
}

impl Permalink<'_> {
    /// The path this permalink was parsed from, without any `.png`. Compare
    /// it with [`permalink_path`] to decide whether a request needs a 301.
    pub fn path(&self) -> String {
        let (y, m, d) = self.date;
        match self.prefix {
            Some(prefix) => format!("/{prefix}/{y:04}/{m:02}/{d:02}/{}", self.slug),
            None => format!("/{y:04}/{m:02}/{d:02}/{}", self.slug),
        }
    }
}

/// Percent-encode an unencoded path from [`permalink_path`] for use in an
/// `href`, `Location` header or `og:url`. Leaves `/` alone.
pub fn encode_path(path: &str) -> String {
    utf8_percent_encode(path, PATH_ENCODE_SET).to_string()
}

/// Slugify `s`: lowercase, keep Unicode alphanumerics, collapse every run of
/// anything else into one `-`, trim `-` from both ends, and cut to at most
/// `max_len` bytes at a char boundary without leaving a trailing `-`.
///
/// May return an empty string (e.g. for emoji-only input); callers pick
/// their own fallback.
pub fn slugify(s: &str, max_len: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max_len));
    let mut pending_dash = false;

    'outer: for c in s.chars() {
        if !c.is_alphanumeric() {
            pending_dash = true;
            continue;
        }

        for lc in c.to_lowercase() {
            let dash_len = usize::from(pending_dash && !out.is_empty());
            if out.len() + dash_len + lc.len_utf8() > max_len {
                break 'outer;
            }
            if dash_len == 1 {
                out.push('-');
            }
            pending_dash = false;
            out.push(lc);
        }
    }

    out
}

/// Whether a whitespace-separated content token is a link or a nostr
/// reference rather than prose, and so has no place in a slug.
fn is_reference_token(token: &str) -> bool {
    const BECH32_PREFIXES: [&str; 7] = [
        "npub1",
        "nsec1",
        "note1",
        "nevent1",
        "naddr1",
        "nprofile1",
        "nrelay1",
    ];

    let lower = token
        .trim_start_matches(|c: char| !c.is_alphanumeric())
        .to_lowercase();

    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("www.")
        || lower.starts_with("nostr:")
        || BECH32_PREFIXES.iter().any(|p| lower.starts_with(p))
}

/// The word part of a kind-1 slug: the first 6 words of `content` that
/// aren't URLs, `nostr:` URIs or bare bech32, slugified to at most
/// [`MAX_SLUG_LEN`] bytes. Falls back to `"note"` when nothing is left.
pub fn note_slug_words(content: &str) -> String {
    let words: Vec<String> = content
        .split_whitespace()
        .filter(|t| !is_reference_token(t))
        .map(|t| slugify(t, MAX_SLUG_LEN))
        .filter(|w| !w.is_empty())
        .take(SLUG_WORDS)
        .collect();

    let slug = slugify(&words.join("-"), MAX_SLUG_LEN);
    if slug.is_empty() {
        "note".to_owned()
    } else {
        slug
    }
}

/// The first 6 hex chars of a note id.
pub fn short_id(id: &[u8; 32]) -> String {
    hex::encode(&id[..SHORT_ID_HEX_LEN / 2])
}

/// Split a kind-1 slug into its words and its 6-hex id prefix:
/// `"a-short-note-abc12f"` → `("a-short-note", "abc12f")`. `None` when the
/// slug doesn't end in `-` plus 6 lowercase hex chars.
pub fn split_short_id(slug: &str) -> Option<(&str, &str)> {
    let (words, id) = slug.rsplit_once('-')?;
    let is_short_id =
        id.len() == SHORT_ID_HEX_LEN && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if words.is_empty() || !is_short_id {
        return None;
    }
    Some((words, id))
}

/// Build the permalink path for `note`, or `None` for kinds that don't get
/// one (only 1 and 30023 do). `prefix` is the indexed user's username;
/// `None` or `Some("")` builds a prefix-less path.
///
/// The returned path is not percent-encoded (see the module docs).
pub fn permalink_path(note: &Note, prefix: Option<&str>) -> Option<String> {
    let (timestamp, slug) = match note.kind() {
        KIND_NOTE => {
            let slug = format!(
                "{}-{}",
                note_slug_words(note.content()),
                short_id(note.id())
            );
            (note.created_at(), slug)
        }
        KIND_ARTICLE => {
            let timestamp = tag_value(note, "published_at")
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or_else(|| note.created_at());
            let slug = tag_value(note, "d")
                .map(|d| slugify(d, MAX_SLUG_LEN))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("article-{}", short_id(note.id())));
            (timestamp, slug)
        }
        _ => return None,
    };

    let (y, m, d) = utc_date(timestamp);
    let path = match prefix.filter(|p| !p.is_empty()) {
        Some(prefix) => format!("/{prefix}/{y:04}/{m:02}/{d:02}/{slug}"),
        None => format!("/{y:04}/{m:02}/{d:02}/{slug}"),
    };
    Some(path)
}

/// The value (index 1) of the first `name` tag on `note`.
fn tag_value<'a>(note: &Note<'a>, name: &str) -> Option<&'a str> {
    note.tags().iter().find_map(|tag| {
        if tag.count() < 2 || tag.get_str(0) != Some(name) {
            return None;
        }
        tag.get_str(1)
    })
}

/// Parse a **decoded** request path as a permalink.
///
/// Accepts `/yyyy/mm/dd/slug` and `/prefix/yyyy/mm/dd/slug` (leading slash
/// optional), with a 4-digit year, 2-digit month and day forming a real
/// calendar date, and an optional `.png` suffix on the slug. Everything else
/// is rejected, so this never shadows bech32 paths or other routes. The
/// prefix is not checked against the indexed users; that's the router's job.
pub fn parse_permalink(path: &str) -> Option<Permalink<'_>> {
    let path = path.strip_prefix('/').unwrap_or(path);
    let segments: Vec<&str> = path.split('/').collect();

    let (prefix, rest) = match segments.as_slice() {
        [y, m, d, slug] => (None, [*y, *m, *d, *slug]),
        [prefix, y, m, d, slug] => (Some(*prefix), [*y, *m, *d, *slug]),
        _ => return None,
    };
    let [y, m, d, slug] = rest;

    if prefix.is_some_and(str::is_empty) {
        return None;
    }

    let year = parse_digits(y, 4)? as i32;
    let month = parse_digits(m, 2)?;
    let day = parse_digits(d, 2)?;
    if !is_valid_date(year, month, day) {
        return None;
    }

    let (slug, png) = match slug.strip_suffix(".png") {
        Some(stem) => (stem, true),
        None => (slug, false),
    };
    if slug.is_empty() {
        return None;
    }

    Some(Permalink {
        prefix,
        date: (year, month, day),
        slug,
        png,
    })
}

/// Parse exactly `len` ASCII digits.
fn parse_digits(s: &str, len: usize) -> Option<u32> {
    if s.len() != len || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

fn is_leap_year(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(y) => 29,
        2 => 28,
        _ => 0,
    }
}

fn is_valid_date(y: i32, m: u32, d: u32) -> bool {
    (1..=12).contains(&m) && d >= 1 && d <= days_in_month(y, m)
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's
/// `days_from_civil`). Assumes the date is valid.
fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = i64::from(y) - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The inverse of [`days_from_civil`] for non-negative day counts.
fn civil_from_days(days: u64) -> (i32, u32, u32) {
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y as i32, m, d)
}

/// The UTC `(year, month, day)` of a unix timestamp.
pub fn utc_date(timestamp: u64) -> (i32, u32, u32) {
    civil_from_days(timestamp / SECS_PER_DAY)
}

/// `[start, end)` unix seconds of a UTC day, for an ndb `since`/`until`
/// query. `None` for invalid dates and days before the unix epoch.
pub fn utc_day_bounds(y: i32, m: u32, d: u32) -> Option<(u64, u64)> {
    if !is_valid_date(y, m, d) {
        return None;
    }
    let days = u64::try_from(days_from_civil(y, m, d)).ok()?;
    let start = days * SECS_PER_DAY;
    Some((start, start + SECS_PER_DAY))
}

/// What a permalink request resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved {
    /// The permalink is this note's canonical path.
    Found(NoteKey),
    /// The note exists but its canonical path differs (wrong slug words,
    /// wrong date): 301 to this unencoded path (no `.png`).
    Redirect(String),
    NotFound,
}

/// Resolve `link` against `pubkey`'s notes in nostrdb.
///
/// A slug ending in a short id is tried as a kind-1 note first: the author's
/// notes on that UTC day, then on the days either side (a timezone mistake
/// gets a redirect), told apart by the slug's words when several share the
/// short id. Anything not found that way is tried as a kind-30023 slug,
/// newest version first. Redirect paths keep `link.prefix`.
pub fn resolve(ndb: &Ndb, txn: &Transaction, pubkey: &[u8; 32], link: &Permalink) -> Resolved {
    let found = split_short_id(link.slug)
        .and_then(|(words, short)| find_note_by_short_id(ndb, txn, pubkey, link.date, words, short))
        .or_else(|| find_article_by_slug(ndb, txn, pubkey, link));

    let Some((key, note)) = found else {
        return Resolved::NotFound;
    };
    let Some(canonical) = permalink_path(&note, link.prefix) else {
        return Resolved::NotFound;
    };
    if canonical == link.path() {
        Resolved::Found(key)
    } else {
        Resolved::Redirect(canonical)
    }
}

/// The author's kind-1 note whose id starts with `short`, posted on `date`
/// or a day either side.
///
/// A short id doesn't always name one note: proof-of-work ids all start with
/// the same zeros, so every such note of an author shares one. Among several
/// matches, one whose slug words are `words` wins, then one posted on `date`
/// itself. Notes that share a day, their words and a short id can't be told
/// apart by a permalink; one of them answers for all.
fn find_note_by_short_id<'a>(
    ndb: &Ndb,
    txn: &'a Transaction,
    pubkey: &[u8; 32],
    date: (i32, u32, u32),
    words: &str,
    short: &str,
) -> Option<(NoteKey, Note<'a>)> {
    let (start, end) = utc_day_bounds(date.0, date.1, date.2)?;
    let filter = Filter::new()
        .authors([pubkey])
        .kinds([u64::from(KIND_NOTE)])
        .since(start.saturating_sub(SECS_PER_DAY))
        .until(end + SECS_PER_DAY - 1) // ndb's `until` is inclusive
        .limit(DAY_QUERY_LIMIT)
        .build();
    ndb.query(txn, &[filter], DAY_QUERY_LIMIT as i32)
        .unwrap_or_default()
        .into_iter()
        .filter(|r| short_id(r.note.id()) == short)
        .min_by_key(|r| {
            (
                note_slug_words(r.note.content()) != words,
                !(start..end).contains(&r.note.created_at()),
            )
        })
        .map(|r| (r.note_key, r.note))
}

/// The newest of the author's kind-30023 notes whose permalink slug is
/// `link.slug`. Several `d` tags can slugify the same ("My Post" and
/// "my_post"), and old versions of an edited article linger, so the newest
/// `created_at` wins.
fn find_article_by_slug<'a>(
    ndb: &Ndb,
    txn: &'a Transaction,
    pubkey: &[u8; 32],
    link: &Permalink,
) -> Option<(NoteKey, Note<'a>)> {
    let filter = Filter::new()
        .authors([pubkey])
        .kinds([u64::from(KIND_ARTICLE)])
        .limit(ARTICLE_QUERY_LIMIT)
        .build();
    ndb.query(txn, &[filter], ARTICLE_QUERY_LIMIT as i32)
        .unwrap_or_default()
        .into_iter()
        .filter(|r| {
            permalink_path(&r.note, None)
                .and_then(|path| path.rsplit('/').next().map(|s| s == link.slug))
                .unwrap_or(false)
        })
        .max_by_key(|r| r.note.created_at())
        .map(|r| (r.note_key, r.note))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostrdb::{NoteBuildOptions, NoteBuilder};

    const SECKEY: [u8; 32] = [7u8; 32];

    /// 2024-01-01T00:00:00Z
    const JAN_1_2024: u64 = 1_704_067_200;

    fn build_note(kind: u32, content: &str, created_at: u64, tags: &[&[&str]]) -> Note<'static> {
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

    // --- slugify ---------------------------------------------------------

    #[test]
    fn slugify_ascii_sentence() {
        assert_eq!(
            slugify("Hello World, this is Nostr!", 60),
            "hello-world-this-is-nostr"
        );
    }

    #[test]
    fn slugify_collapses_punctuation_runs() {
        assert_eq!(slugify("--wow!!! ... such   slug?!--", 60), "wow-such-slug");
        assert_eq!(slugify("a_b__c", 60), "a-b-c");
    }

    #[test]
    fn slugify_keeps_unicode_alphanumerics() {
        assert_eq!(slugify("日本語のノート", 60), "日本語のノート");
        assert_eq!(slugify("Ünïcödé Text", 60), "ünïcödé-text");
    }

    #[test]
    fn slugify_emoji_only_is_empty() {
        assert_eq!(slugify("🎉🔥 💯", 60), "");
    }

    #[test]
    fn slugify_truncates_long_word_at_char_boundary() {
        let long = "a".repeat(100);
        assert_eq!(slugify(&long, 60), "a".repeat(60));

        // 3-byte chars: 60 bytes fit exactly 20 of them, 61 still 20.
        let cjk = "語".repeat(30);
        assert_eq!(slugify(&cjk, 60), "語".repeat(20));
        assert_eq!(slugify(&cjk, 61), "語".repeat(20));
    }

    #[test]
    fn slugify_truncation_leaves_no_trailing_dash() {
        // "aaaa-bbbb": cutting at 5 must not leave "aaaa-".
        assert_eq!(slugify("aaaa bbbb", 5), "aaaa");
        assert_eq!(slugify("aaaa bbbb", 6), "aaaa-b");
    }

    #[test]
    fn slugify_d_tags() {
        assert_eq!(slugify("My First Post", 60), "my-first-post");
        assert_eq!(slugify("my_first_post", 60), "my-first-post");
        assert_eq!(slugify("  Already-Slugged  ", 60), "already-slugged");
        assert_eq!(slugify("1700000000123", 60), "1700000000123");
    }

    // --- note_slug_words -------------------------------------------------

    #[test]
    fn note_slug_words_takes_first_six_words() {
        assert_eq!(
            note_slug_words("one two three four five six seven eight"),
            "one-two-three-four-five-six"
        );
    }

    #[test]
    fn note_slug_words_drops_links_and_nostr_refs() {
        let content = "Check https://example.com/x?y=1 and nostr:npub1abcdef \
                       npub1xyz note1qqq www.foo.com (nevent1zzz) out now";
        assert_eq!(note_slug_words(content), "check-and-out-now");
    }

    #[test]
    fn note_slug_words_skips_emoji_tokens() {
        assert_eq!(note_slug_words("🎉 gm 🔥 nostr"), "gm-nostr");
    }

    #[test]
    fn note_slug_words_fallbacks() {
        assert_eq!(note_slug_words("🎉🔥💯"), "note");
        assert_eq!(note_slug_words("https://example.com/image.png"), "note");
        assert_eq!(note_slug_words("nostr:npub1qqqqqq"), "note");
        assert_eq!(note_slug_words(""), "note");
    }

    #[test]
    fn note_slug_words_unicode() {
        assert_eq!(
            note_slug_words("日本語のノート です"),
            "日本語のノート-です"
        );
    }

    #[test]
    fn note_slug_words_caps_length() {
        let word = "x".repeat(50);
        let content = format!("{word} {word} {word}");
        let slug = note_slug_words(&content);
        assert!(slug.len() <= MAX_SLUG_LEN);
        assert!(!slug.ends_with('-'));
    }

    // --- short ids -------------------------------------------------------

    #[test]
    fn short_id_is_first_six_hex() {
        let mut id = [0u8; 32];
        id[0] = 0xab;
        id[1] = 0xc1;
        id[2] = 0x2f;
        id[3] = 0xff;
        assert_eq!(short_id(&id), "abc12f");
    }

    #[test]
    fn split_short_id_cases() {
        assert_eq!(
            split_short_id("a-short-note-abc12f"),
            Some(("a-short-note", "abc12f"))
        );
        assert_eq!(split_short_id("note-000000"), Some(("note", "000000")));
        assert_eq!(split_short_id("abc12f"), None);
        assert_eq!(split_short_id("-abc12f"), None);
        assert_eq!(split_short_id("words-ABC12F"), None);
        assert_eq!(split_short_id("words-abc12"), None);
        assert_eq!(split_short_id("words-abc12fa"), None);
        assert_eq!(split_short_id("words-xyz12f"), None);
    }

    // --- dates -----------------------------------------------------------

    #[test]
    fn utc_date_day_boundaries() {
        assert_eq!(utc_date(0), (1970, 1, 1));
        assert_eq!(utc_date(JAN_1_2024), (2024, 1, 1));
        assert_eq!(utc_date(JAN_1_2024 - 1), (2023, 12, 31));
        assert_eq!(utc_date(JAN_1_2024 + SECS_PER_DAY - 1), (2024, 1, 1));
        // leap day
        assert_eq!(utc_date(1_709_164_800), (2024, 2, 29));
        assert_eq!(utc_date(1_709_251_199), (2024, 2, 29));
        assert_eq!(utc_date(1_709_251_200), (2024, 3, 1));
    }

    #[test]
    fn utc_day_bounds_cases() {
        assert_eq!(
            utc_day_bounds(2024, 1, 1),
            Some((JAN_1_2024, JAN_1_2024 + SECS_PER_DAY))
        );
        assert_eq!(utc_day_bounds(1970, 1, 1), Some((0, SECS_PER_DAY)));
        assert_eq!(utc_day_bounds(1969, 12, 31), None);
        assert_eq!(utc_day_bounds(2024, 2, 30), None);
        assert_eq!(utc_day_bounds(2023, 2, 29), None);
        assert_eq!(utc_day_bounds(2024, 13, 1), None);
    }

    #[test]
    fn day_bounds_roundtrip_utc_date() {
        // Every day across a few leap cycles maps back to itself.
        for days in (19_000..21_000u64).step_by(7) {
            let start = days * SECS_PER_DAY;
            let (y, m, d) = utc_date(start);
            assert_eq!(utc_day_bounds(y, m, d), Some((start, start + SECS_PER_DAY)));
        }
    }

    // --- permalink_path --------------------------------------------------

    #[test]
    fn permalink_path_kind1() {
        let note = build_note(1, "A short note about nostr!", JAN_1_2024 + 3600, &[]);
        let sid = short_id(note.id());

        assert_eq!(
            permalink_path(&note, None).unwrap(),
            format!("/2024/01/01/a-short-note-about-nostr-{sid}")
        );
        assert_eq!(
            permalink_path(&note, Some("jb55")).unwrap(),
            format!("/jb55/2024/01/01/a-short-note-about-nostr-{sid}")
        );
        assert_eq!(
            permalink_path(&note, Some("")).unwrap(),
            permalink_path(&note, None).unwrap()
        );
    }

    #[test]
    fn permalink_path_kind1_utc_day_edges() {
        let last_sec = build_note(1, "late", JAN_1_2024 - 1, &[]);
        assert!(permalink_path(&last_sec, None)
            .unwrap()
            .starts_with("/2023/12/31/late-"));

        let first_sec = build_note(1, "early", JAN_1_2024, &[]);
        assert!(permalink_path(&first_sec, None)
            .unwrap()
            .starts_with("/2024/01/01/early-"));
    }

    #[test]
    fn permalink_path_kind1_fallback_words() {
        let note = build_note(1, "https://example.com/cat.jpg", JAN_1_2024, &[]);
        let sid = short_id(note.id());
        assert_eq!(
            permalink_path(&note, None).unwrap(),
            format!("/2024/01/01/note-{sid}")
        );
    }

    #[test]
    fn permalink_path_kind30023_uses_published_at_and_d_tag() {
        let published = "1704153600"; // 2024-01-02
        let note = build_note(
            30023,
            "# Long form",
            JAN_1_2024 + 40 * SECS_PER_DAY, // edited later
            &[&["d", "My First_Post"], &["published_at", published]],
        );
        assert_eq!(
            permalink_path(&note, None).unwrap(),
            "/2024/01/02/my-first-post"
        );
        assert_eq!(
            permalink_path(&note, Some("jb55")).unwrap(),
            "/jb55/2024/01/02/my-first-post"
        );
    }

    #[test]
    fn permalink_path_kind30023_falls_back_to_created_at() {
        let note = build_note(30023, "body", JAN_1_2024, &[&["d", "slug"]]);
        assert_eq!(permalink_path(&note, None).unwrap(), "/2024/01/01/slug");

        let bad = build_note(
            30023,
            "body",
            JAN_1_2024,
            &[&["d", "slug"], &["published_at", "not-a-number"]],
        );
        assert_eq!(permalink_path(&bad, None).unwrap(), "/2024/01/01/slug");
    }

    #[test]
    fn permalink_path_kind30023_empty_d_falls_back() {
        let emoji_d = build_note(30023, "body", JAN_1_2024, &[&["d", "🎉"]]);
        let sid = short_id(emoji_d.id());
        assert_eq!(
            permalink_path(&emoji_d, None).unwrap(),
            format!("/2024/01/01/article-{sid}")
        );

        let no_d = build_note(30023, "body", JAN_1_2024, &[]);
        let sid = short_id(no_d.id());
        assert_eq!(
            permalink_path(&no_d, None).unwrap(),
            format!("/2024/01/01/article-{sid}")
        );
    }

    #[test]
    fn permalink_path_other_kinds_none() {
        for kind in [0, 3, 6, 7, 1111, 9735, 30024] {
            let note = build_note(kind, "x", JAN_1_2024, &[]);
            assert_eq!(permalink_path(&note, None), None, "kind {kind}");
        }
    }

    // --- parse_permalink -------------------------------------------------

    #[test]
    fn parse_permalink_roundtrips_permalink_path() {
        let notes = [
            build_note(1, "A short note about nostr!", JAN_1_2024 + 3600, &[]),
            build_note(1, "日本語のノート", JAN_1_2024 - 1, &[]),
            build_note(30023, "body", JAN_1_2024, &[&["d", "My Post"]]),
        ];
        for note in &notes {
            for prefix in [None, Some("jb55")] {
                let path = permalink_path(note, prefix).unwrap();
                let parsed = parse_permalink(&path).expect(&path);
                assert_eq!(parsed.prefix, prefix);
                assert_eq!(parsed.date, utc_date(note.created_at()));
                assert!(path.ends_with(parsed.slug));
                assert!(!parsed.png);

                let png_path = format!("{path}.png");
                let png = parse_permalink(&png_path).expect(&png_path);
                assert!(png.png);
                assert_eq!(png.slug, parsed.slug);
            }
        }
    }

    #[test]
    fn parse_permalink_fields() {
        assert_eq!(
            parse_permalink("/jb55/2024/02/29/a-short-note-abc12f.png"),
            Some(Permalink {
                prefix: Some("jb55"),
                date: (2024, 2, 29),
                slug: "a-short-note-abc12f",
                png: true,
            })
        );
        assert_eq!(
            parse_permalink("2024/01/01/x"),
            Some(Permalink {
                prefix: None,
                date: (2024, 1, 1),
                slug: "x",
                png: false,
            })
        );
    }

    #[test]
    fn parse_permalink_rejects() {
        for path in [
            "/2024/13/01/x",
            "/2024/00/01/x",
            "/2024/02/30/x",
            "/2023/02/29/x",
            "/2024/01/00/x",
            "/2024/1/01/x",
            "/2024/01/1/x",
            "/24/01/01/x",
            "/+024/01/01/x",
            "/npub1sg6plzptd64u62a878hep2kev88swjh3tw00gjsfl8f237lmu63q0uf63m",
            "/sitemap.xml",
            "/jb55",
            "/jb55/2024/01/01",
            "/jb55/2024/01/01/",
            "/2024/01/01/.png",
            "//2024/01/01/x",
            "/a/jb55/2024/01/01/x",
            "/jb55/2024/01/01/x/y",
            "/",
            "",
        ] {
            assert_eq!(parse_permalink(path), None, "{path:?} should be rejected");
        }
    }

    // --- encode_path / Permalink::path ------------------------------------

    #[test]
    fn encode_path_keeps_slashes_and_encodes_non_ascii() {
        assert_eq!(
            encode_path("/jb55/2024/01/01/a-note-abc12f"),
            "/jb55/2024/01/01/a-note-abc12f"
        );
        assert_eq!(
            encode_path("/2024/01/01/ünï-abc12f"),
            "/2024/01/01/%C3%BCn%C3%AF-abc12f"
        );
        let decoded = percent_encoding::percent_decode_str(&encode_path("/2024/01/01/日本-abc12f"))
            .decode_utf8()
            .unwrap()
            .into_owned();
        assert_eq!(decoded, "/2024/01/01/日本-abc12f");
    }

    #[test]
    fn permalink_path_method_drops_png() {
        let link = parse_permalink("/jb55/2024/02/29/x-abc12f.png").unwrap();
        assert_eq!(link.path(), "/jb55/2024/02/29/x-abc12f");
        let link = parse_permalink("/2024/02/29/x").unwrap();
        assert_eq!(link.path(), "/2024/02/29/x");
    }

    // --- resolve -----------------------------------------------------------

    fn temp_ndb(prefix: &str) -> Ndb {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time went backwards")
            .as_nanos();
        let dir = std::path::PathBuf::from("target/test-dbs").join(format!("{prefix}-{nanos}"));
        std::fs::create_dir_all(&dir).expect("create test db dir");
        Ndb::new(&dir.to_string_lossy(), &nostrdb::Config::new()).expect("open ndb")
    }

    /// Ingest `notes` and wait until nostrdb has stored all of them.
    async fn ingest(ndb: &Ndb, notes: &[&Note<'_>]) {
        let ids: Vec<[u8; 32]> = notes.iter().map(|n| *n.id()).collect();
        let sub = ndb
            .subscribe(&[Filter::new().ids(ids.iter()).build()])
            .expect("subscribe");
        for note in notes {
            ndb.process_event(&note.json().expect("note json"))
                .expect("ingest");
        }
        let mut seen = 0;
        while seen < notes.len() {
            let keys = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                ndb.wait_for_notes(sub, notes.len() as u32),
            )
            .await
            .expect("notes ingested before timeout")
            .expect("wait_for_notes");
            seen += keys.len();
        }
    }

    fn owner_pubkey(note: &Note) -> [u8; 32] {
        *note.pubkey()
    }

    fn resolve_path(ndb: &Ndb, pk: &[u8; 32], path: &str) -> Resolved {
        let txn = Transaction::new(ndb).expect("txn");
        let link = parse_permalink(path).expect(path);
        resolve(ndb, &txn, pk, &link)
    }

    #[tokio::test]
    async fn resolve_kind1_found_redirect_and_not_found() {
        let ndb = temp_ndb("permalink-kind1");
        // Last second of the day: checks the inclusive `until` bound too.
        let note = build_note(
            1,
            "A short note about nostr!",
            JAN_1_2024 + SECS_PER_DAY - 1,
            &[],
        );
        ingest(&ndb, &[&note]).await;
        let pk = owner_pubkey(&note);
        let key = {
            let txn = Transaction::new(&ndb).unwrap();
            let key = ndb.get_note_by_id(&txn, note.id()).unwrap().key().unwrap();
            key
        };
        let sid = short_id(note.id());
        let canonical = permalink_path(&note, None).unwrap();

        assert_eq!(resolve_path(&ndb, &pk, &canonical), Resolved::Found(key));
        // .png resolves the same note
        assert_eq!(
            resolve_path(&ndb, &pk, &format!("{canonical}.png")),
            Resolved::Found(key)
        );
        // wrong slug words
        assert_eq!(
            resolve_path(&ndb, &pk, &format!("/2024/01/01/whatever-{sid}")),
            Resolved::Redirect(canonical.clone())
        );
        // right id, neighbouring day (timezone slip)
        assert_eq!(
            resolve_path(
                &ndb,
                &pk,
                &format!("/2024/01/02/a-short-note-about-nostr-{sid}")
            ),
            Resolved::Redirect(canonical.clone())
        );
        // two days off is out of range
        assert_eq!(
            resolve_path(
                &ndb,
                &pk,
                &format!("/2024/01/03/a-short-note-about-nostr-{sid}")
            ),
            Resolved::NotFound
        );
        // wrong short id
        let wrong = if sid == "000000" { "111111" } else { "000000" };
        assert_eq!(
            resolve_path(
                &ndb,
                &pk,
                &format!("/2024/01/01/a-short-note-about-nostr-{wrong}")
            ),
            Resolved::NotFound
        );
        // someone else's pubkey
        assert_eq!(
            resolve_path(&ndb, &[9u8; 32], &canonical),
            Resolved::NotFound
        );
        // a prefixed request redirects to the prefixed canonical
        assert_eq!(
            resolve_path(&ndb, &pk, &format!("/jb55/2024/01/01/x-{sid}")),
            Resolved::Redirect(permalink_path(&note, Some("jb55")).unwrap())
        );
    }

    /// Proof-of-work ids all start with the same zeros, so an author's notes
    /// can share a short id on one day. Their slug words tell them apart.
    #[tokio::test]
    async fn resolve_kind1_same_day_notes_sharing_a_short_id() {
        let ndb = temp_ndb("permalink-shared-short-id");
        // Nonces mined so that both ids start with the same six hex chars.
        let first = build_note(
            1,
            "the first note",
            JAN_1_2024 + 3600,
            &[&["nonce", "3910"]],
        );
        let second = build_note(
            1,
            "the second note",
            JAN_1_2024 + 7200,
            &[&["nonce", "2842"]],
        );
        let sid = short_id(first.id());
        assert_eq!(sid, short_id(second.id()));
        for note in [&first, &second] {
            ingest(&ndb, &[note]).await;
        }
        let pk = owner_pubkey(&first);

        for note in [&first, &second] {
            let key = {
                let txn = Transaction::new(&ndb).unwrap();
                let key = ndb.get_note_by_id(&txn, note.id()).unwrap().key().unwrap();
                key
            };
            let canonical = permalink_path(note, None).unwrap();
            assert_eq!(
                resolve_path(&ndb, &pk, &canonical),
                Resolved::Found(key),
                "{canonical}"
            );
        }
        // Words that name neither still lead to one of them.
        assert!(matches!(
            resolve_path(&ndb, &pk, &format!("/2024/01/01/whatever-{sid}")),
            Resolved::Redirect(_)
        ));
    }

    /// The words outrank the day: a link one day off reaches the note it
    /// names, not a note of that day that only shares its short id.
    #[tokio::test]
    async fn resolve_kind1_words_outrank_the_day() {
        let ndb = temp_ndb("permalink-words-over-day");
        // Nonces mined so that both ids start with the same six hex chars.
        let day_before = build_note(
            1,
            "posted the day before",
            JAN_1_2024 + 3600,
            &[&["nonce", "302"]],
        );
        let after_midnight = build_note(
            1,
            "posted after midnight",
            JAN_1_2024 + SECS_PER_DAY + 1800,
            &[&["nonce", "9591"]],
        );
        let sid = short_id(day_before.id());
        assert_eq!(sid, short_id(after_midnight.id()));
        for note in [&day_before, &after_midnight] {
            ingest(&ndb, &[note]).await;
        }

        assert_eq!(
            resolve_path(
                &ndb,
                &owner_pubkey(&day_before),
                &format!("/2024/01/01/posted-after-midnight-{sid}")
            ),
            Resolved::Redirect(format!("/2024/01/02/posted-after-midnight-{sid}"))
        );
    }

    #[tokio::test]
    async fn resolve_kind30023_by_d_tag_newest_version_wins() {
        let ndb = temp_ndb("permalink-article");
        let published = "1704153600"; // 2024-01-02
        let original = build_note(
            30023,
            "first draft",
            JAN_1_2024 + 2 * SECS_PER_DAY,
            &[&["d", "My Post"], &["published_at", published]],
        );
        let edited = build_note(
            30023,
            "edited",
            JAN_1_2024 + 10 * SECS_PER_DAY,
            &[&["d", "My Post"], &["published_at", published]],
        );
        ingest(&ndb, &[&original, &edited]).await;
        let pk = owner_pubkey(&edited);

        let txn = Transaction::new(&ndb).unwrap();
        let link = parse_permalink("/2024/01/02/my-post").unwrap();
        let Resolved::Found(key) = resolve(&ndb, &txn, &pk, &link) else {
            panic!("article should resolve");
        };
        let found = ndb.get_note_by_key(&txn, key).unwrap();
        assert_eq!(found.content(), "edited");

        // wrong date: redirect to the published_at date
        let link = parse_permalink("/2024/03/01/my-post").unwrap();
        assert_eq!(
            resolve(&ndb, &txn, &pk, &link),
            Resolved::Redirect("/2024/01/02/my-post".to_owned())
        );
        // unknown slug
        let link = parse_permalink("/2024/01/02/other-post").unwrap();
        assert_eq!(resolve(&ndb, &txn, &pk, &link), Resolved::NotFound);
    }

    #[tokio::test]
    async fn resolve_article_slug_that_looks_like_a_short_id() {
        // "decade" is six hex chars, so the kind-1 lookup runs first and
        // must fall through to the article.
        let ndb = temp_ndb("permalink-hexy-article");
        let article = build_note(30023, "body", JAN_1_2024, &[&["d", "best of the decade"]]);
        ingest(&ndb, &[&article]).await;
        assert!(matches!(
            resolve_path(
                &ndb,
                &owner_pubkey(&article),
                "/2024/01/01/best-of-the-decade"
            ),
            Resolved::Found(_)
        ));
    }
}

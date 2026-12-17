use crate::Error;
use crate::{
    abbrev::{abbrev_str, abbreviate},
    config::{Config, IndexedUser},
    index_page, permalink,
    render::{
        NoteAndProfileRenderData, ProfileRenderData, HOME_FEED_LIMIT, PROFILE_FEED_RECENT_LIMIT,
    },
    Notecrumbs,
};
use ammonia::Builder as HtmlSanitizer;
use http_body_util::Full;
use hyper::{body::Bytes, header, Response, StatusCode};
use nostr::nips::nip19::Nip19Event;
use nostr_sdk::prelude::{EventId, FromBech32, Nip19, PublicKey, RelayUrl, ToBech32};
use nostrdb::NoteMetadataEntryVariant;
use nostrdb::{
    BlockType, Blocks, Filter, Mention, Ndb, NdbProfile, Note, NoteKey, ProfileRecord, Transaction,
};
use pulldown_cmark::{html, Options, Parser};
use std::fmt::Write as _;
use std::io::Write;
use std::str::FromStr;
use tracing::warn;

struct QuoteProfileInfo {
    display_name: Option<String>,
    username: Option<String>,
    pfp_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RelayEntry {
    url: String,
    read: bool,
    write: bool,
}

fn merge_relay_entry(relays: &mut Vec<RelayEntry>, url: &str, marker: Option<&str>) {
    let cleaned_url = url.trim();
    if cleaned_url.is_empty() {
        return;
    }

    let (read, write) = marker
        .map(|value| value.trim().to_ascii_lowercase())
        .map(|value| match value.as_str() {
            "read" => (true, false),
            "write" => (false, true),
            _ => (true, true),
        })
        .unwrap_or((true, true));

    if let Some(existing) = relays.iter_mut().find(|entry| entry.url == cleaned_url) {
        existing.read |= read;
        existing.write |= write;
        return;
    }

    relays.push(RelayEntry {
        url: cleaned_url.to_string(),
        read,
        write,
    });
}

const ICON_KEY_CIRCLE: &str = r#"<svg viewBox="0 0 18 18" fill="none" xmlns="http://www.w3.org/2000/svg"><path d="M11.3058 6.37751C11.4643 7.01298 11.0775 7.65657 10.4421 7.81501C9.80661 7.97345 9.16302 7.58674 9.00458 6.95127C8.84614 6.3158 9.23285 5.67221 9.86831 5.51377C10.5038 5.35533 11.1474 5.74204 11.3058 6.37751Z" fill="currentColor"/><path fill-rule="evenodd" clip-rule="evenodd" d="M9 18C13.9706 18 18 13.9706 18 9C18 4.02944 13.9706 0 9 0C4.02944 0 0 4.02944 0 9C0 13.9706 4.02944 18 9 18ZM10.98 10.0541C12.8102 9.59778 13.9381 7.80131 13.4994 6.04155C13.0606 4.28178 11.2213 3.22513 9.39116 3.68144C7.56101 4.13774 6.43306 5.93422 6.87182 7.69398C6.97647 8.11372 7.1608 8.49345 7.40569 8.8222L5.3739 12.0582C5.30459 12.1686 5.28324 12.3025 5.31477 12.4289L5.73708 14.1228C5.7691 14.2511 5.89912 14.3293 6.02751 14.2973L7.81697 13.8511C7.93712 13.8211 8.04101 13.7458 8.10686 13.641L10.295 10.1559C10.5216 10.1446 10.7509 10.1112 10.98 10.0541Z" fill="currentColor"/></svg>"#;
const ICON_CONTACT_CIRCLE: &str = r#"<svg viewBox="0 0 18 18" fill="none" xmlns="http://www.w3.org/2000/svg"><path fill-rule="evenodd" clip-rule="evenodd" d="M9 18C13.9706 18 18 13.9706 18 9C18 4.02944 13.9706 0 9 0C4.02944 0 0 4.02944 0 9C0 13.9706 4.02944 18 9 18ZM11.6667 6.66667C11.6667 8.13943 10.4728 9.33333 9.00004 9.33333C7.52728 9.33333 6.33337 8.13943 6.33337 6.66667C6.33337 5.19391 7.52728 4 9.00004 4C10.4728 4 11.6667 5.19391 11.6667 6.66667ZM13.6667 12.3333C13.6667 13.2538 11.5774 14 9.00004 14C6.42271 14 4.33337 13.2538 4.33337 12.3333C4.33337 11.4129 6.42271 10.6667 9.00004 10.6667C11.5774 10.6667 13.6667 11.4129 13.6667 12.3333Z" fill="currentColor"/></svg>"#;
const ICON_LINK_CIRCLE: &str = r#"<svg viewBox="0 0 18 18" fill="none" xmlns="http://www.w3.org/2000/svg"><path fill-rule="evenodd" clip-rule="evenodd" d="M9 18C13.9706 18 18 13.9706 18 9C18 4.02944 13.9706 0 9 0C4.02944 0 0 4.02944 0 9C0 13.9706 4.02944 18 9 18ZM10.5074 5.12274C10.7369 4.89317 11.1091 4.89317 11.3387 5.12274L12.8772 6.6612C13.1067 6.89077 13.1067 7.26298 12.8772 7.49256L10.9541 9.41563C10.7588 9.6109 10.7588 9.92748 10.9541 10.1227C11.1494 10.318 11.4659 10.318 11.6612 10.1227L13.5843 8.19966C14.2044 7.57957 14.2044 6.57419 13.5843 5.95409L12.0458 4.41563C11.4257 3.79554 10.4203 3.79554 9.80025 4.41563L7.87718 6.33871C7.68191 6.53397 7.68191 6.85055 7.87718 7.04582C8.07244 7.24108 8.38902 7.24108 8.58428 7.04582L10.5074 5.12274ZM11.0843 7.62274C11.2795 7.42748 11.2795 7.1109 11.0843 6.91563C10.889 6.72037 10.5724 6.72037 10.3772 6.91563L7.10794 10.1849C6.91268 10.3801 6.91268 10.6967 7.10794 10.892C7.30321 11.0872 7.61979 11.0872 7.81505 10.892L11.0843 7.62274ZM7.04582 8.5843C7.24108 8.38904 7.24108 8.07246 7.04582 7.8772C6.85055 7.68194 6.53397 7.68194 6.33871 7.8772L4.41563 9.80027C3.79554 10.4204 3.79554 11.4257 4.41563 12.0458L5.9541 13.5843C6.57419 14.2044 7.57957 14.2044 8.19966 13.5843L10.1227 11.6612C10.318 11.466 10.318 11.1494 10.1227 10.9541C9.92748 10.7589 9.6109 10.7589 9.41563 10.9541L7.49256 12.8772C7.26299 13.1068 6.89077 13.1068 6.6612 12.8772L5.12274 11.3387C4.89317 11.1092 4.89317 10.737 5.12274 10.5074L7.04582 8.5843Z" fill="currentColor"/></svg>"#;
const ICON_BITCOIN: &str = r#"<svg viewBox="0 0 18 18" fill="none" xmlns="http://www.w3.org/2000/svg"><path d="M8.28295 7.96658L8.23361 7.95179L8.76146 5.8347C8.81784 5.84928 8.88987 5.86543 8.97324 5.88412C9.67913 6.04237 11.1984 6.38297 10.9233 7.49805C10.6279 8.67114 8.87435 8.14427 8.28295 7.96658Z" fill="currentColor"/><path d="M7.3698 11.4046L7.4555 11.43C8.18407 11.6467 10.2516 12.2615 10.532 11.0972C10.8209 9.97593 8.96224 9.53925 8.13013 9.34375C8.0389 9.32232 7.96002 9.30378 7.89765 9.28756L7.3698 11.4046Z" fill="currentColor"/><path fill-rule="evenodd" clip-rule="evenodd" d="M9 18C13.9706 18 18 13.9706 18 9C18 4.02944 13.9706 0 9 0C4.02944 0 0 4.02944 0 9C0 13.9706 4.02944 18 9 18ZM12.8732 7.61593C13.0794 6.31428 12.1803 5.63589 10.9322 5.17799L11.3709 3.40745L10.3814 3.16221L9.95392 4.88751C9.88913 4.87105 9.82482 4.85441 9.76074 4.83784C9.56538 4.78731 9.3721 4.73731 9.17436 4.69431L9.6018 2.96901L8.58479 2.71696L8.15735 4.44226L6.13863 3.94193L5.847 5.12223C5.847 5.12223 6.59551 5.285 6.56824 5.30098C6.96889 5.40897 7.03686 5.69278 7.01489 5.90971L6.50629 7.91664L5.80746 10.7404C5.75255 10.8744 5.61847 11.0659 5.34426 10.9993C5.35573 11.012 4.61643 10.8087 4.61643 10.8087L4.12964 12.0541L6.08834 12.5875L5.65196 14.3489L6.63523 14.5926L7.07161 12.8312C7.22991 12.8767 7.38989 12.9139 7.54471 12.95C7.66051 12.9769 7.77355 13.0032 7.8807 13.0318L7.44432 14.7931L8.42939 15.0373L8.86577 13.2759C10.5611 13.5993 11.841 13.448 12.4129 11.7791C12.8726 10.4484 12.4427 9.68975 11.5496 9.18998C12.2207 9.02654 12.7174 8.56346 12.8732 7.61593Z" fill="currentColor"/></svg>"#;
// Left-nav icons for the x.com-style app shell (24x24 stroke icons).
const ICON_HOME: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linejoin="round"><path d="M3 10.2 12 3l9 7.2V20a1 1 0 0 1-1 1h-5v-6h-6v6H4a1 1 0 0 1-1-1z"/></svg>"#;
const ICON_EXPLORE: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"><circle cx="11" cy="11" r="7"/><path d="m20.5 20.5-3.6-3.6"/></svg>"#;
const ICON_PLUS: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round"><path d="M12 5v14M5 12h14"/></svg>"#;

fn blocktype_name(blocktype: &BlockType) -> &'static str {
    match blocktype {
        BlockType::MentionBech32 => "mention",
        BlockType::Hashtag => "hashtag",
        BlockType::Url => "url",
        BlockType::Text => "text",
        BlockType::MentionIndex => "indexed_mention",
        BlockType::Invoice => "invoice",
    }
}

#[derive(Default)]
pub(crate) struct ArticleMetadata {
    pub(crate) title: Option<String>,
    pub(crate) image: Option<String>,
    pub(crate) summary: Option<String>,
    pub(crate) published_at: Option<u64>,
    pub(crate) topics: Vec<String>,
}

/// Metadata extracted from NIP-84 highlight events (kind:9802).
///
/// Highlights capture a passage from source content with optional context.
/// Sources can be: web URLs (r tag), nostr notes (e tag), or articles (a tag).
#[derive(Default)]
struct HighlightMetadata {
    /// Surrounding text providing context for the highlight (from "context" tag)
    context: Option<String>,
    /// User's comment/annotation on the highlight (from "comment" tag)
    comment: Option<String>,
    /// Web URL source - external article or page (from "r" tag)
    source_url: Option<String>,
    /// Nostr note ID - reference to a kind:1 shortform note (from "e" tag)
    source_event_id: Option<[u8; 32]>,
    /// Nostr article address - reference to kind:30023/30024 (from "a" tag)
    /// Format: "30023:{pubkey_hex}:{d-identifier}"
    source_article_addr: Option<String>,
}

/// Normalizes text for comparison by trimming whitespace and trailing punctuation.
/// Used to detect when context and content are essentially the same text.
fn normalize_for_comparison(s: &str) -> String {
    s.trim()
        .trim_end_matches(|c: char| c.is_ascii_punctuation())
        .to_lowercase()
}

pub(crate) fn collapse_whitespace<S: AsRef<str>>(input: S) -> String {
    let mut result = String::with_capacity(input.as_ref().len());
    let mut last_space = false;
    for ch in input.as_ref().chars() {
        if ch.is_whitespace() {
            if !last_space && !result.is_empty() {
                result.push(' ');
                last_space = true;
            }
        } else {
            result.push(ch);
            last_space = false;
        }
    }

    result.trim().to_string()
}

pub(crate) fn extract_article_metadata(note: &Note) -> ArticleMetadata {
    let mut meta = ArticleMetadata::default();

    for tag in note.tags() {
        let mut iter = tag.into_iter();
        let Some(tag_kind) = iter.next().and_then(|nstr| nstr.variant().str()) else {
            continue;
        };

        match tag_kind {
            "title" => {
                if let Some(value) = iter.next().and_then(|nstr| nstr.variant().str()) {
                    meta.title = Some(value.to_owned());
                }
            }
            "image" => {
                if let Some(value) = iter.next().and_then(|nstr| nstr.variant().str()) {
                    meta.image = Some(value.to_owned());
                }
            }
            "summary" => {
                if let Some(value) = iter.next().and_then(|nstr| nstr.variant().str()) {
                    meta.summary = Some(value.to_owned());
                }
            }
            "published_at" => {
                if let Some(value) = iter.next().and_then(|nstr| nstr.variant().str()) {
                    if let Ok(ts) = u64::from_str(value) {
                        meta.published_at = Some(ts);
                    }
                }
            }
            "t" => {
                for topic in iter {
                    if let Some(value) = topic.variant().str() {
                        if !value.is_empty()
                            && !meta
                                .topics
                                .iter()
                                .any(|existing| existing.eq_ignore_ascii_case(value))
                        {
                            meta.topics.push(value.to_owned());
                        }
                        if meta.topics.len() >= 10 {
                            break;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    meta
}

/// Extracts NIP-84 highlight metadata from a kind:9802 note.
///
/// Parses tags to identify the highlight source:
/// - "context" tag: surrounding text for context
/// - "comment" tag: user's annotation
/// - "r" tag: web URL source (external article/page)
/// - "e" tag: nostr note ID (kind:1 shortform note)
/// - "a" tag: nostr article address (kind:30023/30024 longform)
fn extract_highlight_metadata(note: &Note) -> HighlightMetadata {
    let mut meta = HighlightMetadata::default();

    for tag in note.tags() {
        let Some(tag_name) = tag.get_str(0) else {
            continue;
        };

        match tag_name {
            "context" => {
                if let Some(value) = tag.get_str(1) {
                    if !value.trim().is_empty() {
                        meta.context = Some(value.to_owned());
                    }
                }
            }

            "comment" => {
                if let Some(value) = tag.get_str(1) {
                    if !value.trim().is_empty() {
                        meta.comment = Some(value.to_owned());
                    }
                }
            }

            "r" => {
                if let Some(value) = tag.get_str(1) {
                    let trimmed = value.trim();
                    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                        meta.source_url = Some(trimmed.to_owned());
                    }
                }
            }

            "e" => {
                // The e tag value is guaranteed to be an ID
                if let Some(event_id) = tag.get_id(1) {
                    meta.source_event_id = Some(*event_id);
                }
            }

            "a" => {
                if let Some(value) = tag.get_str(1) {
                    let trimmed = value.trim();
                    if trimmed.starts_with("30023:") || trimmed.starts_with("30024:") {
                        meta.source_article_addr = Some(trimmed.to_owned());
                    }
                }
            }

            _ => {}
        }
    }

    meta
}

/// Formats a unix timestamp as a relative time string (e.g., "6h", "2d", "3w").
fn format_relative_time(timestamp: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    if timestamp > now {
        return "now".to_string();
    }

    let diff = now - timestamp;
    let minutes = diff / 60;
    let hours = diff / 3600;
    let days = diff / 86400;
    let weeks = diff / 604800;

    if minutes < 1 {
        "now".to_string()
    } else if minutes < 60 {
        format!("{}m", minutes)
    } else if hours < 24 {
        format!("{}h", hours)
    } else if days < 7 {
        format!("{}d", days)
    } else {
        format!("{}w", weeks)
    }
}

pub(crate) fn render_markdown(markdown: &str) -> String {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_FOOTNOTES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);

    let parser = Parser::new_ext(markdown, options);
    let mut html_buf = String::new();
    html::push_html(&mut html_buf, parser);

    HtmlSanitizer::default().clean(&html_buf).to_string()
}

pub fn serve_note_json(
    app: &Notecrumbs,
    note_rd: &NoteAndProfileRenderData,
) -> Result<Response<Full<Bytes>>, Error> {
    let ndb = &app.ndb;
    let mut body: Vec<u8> = vec![];

    let txn = Transaction::new(ndb)?;

    let note = match note_rd.note_rd.lookup(&txn, ndb) {
        Ok(note) => note,
        Err(_) => return Err(Error::NotFound),
    };

    write!(body, "{{\"note\":{},\"parsed_content\":", note.json()?)?;
    write_note_blocks(&mut body, app, &txn, &note)?;

    if let Ok(results) = ndb.query(
        &txn,
        &[Filter::new()
            .authors([note.pubkey()])
            .kinds([0])
            .limit(1)
            .build()],
        1,
    ) {
        if let Some(profile_note) = results.first() {
            write!(body, ",\"profile\":{}", profile_note.note.json()?)?;
        }
    }

    writeln!(body, "}}")?;

    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .status(StatusCode::OK)
        .body(Full::new(Bytes::from(body)))?)
}

/// Write `note`'s parsed body as a JSON array of blocks, in order, for the
/// per-note `.json` (`parsed_content`) and the JSON Feed (`_nostr.blocks`).
/// Each block is an object whose type is the one key of these it has:
///
/// - `{"text": "…"}`: plain text, newlines kept.
/// - `{"url": "https://…"}`: a link (or image/video URL).
/// - `{"hashtag": "nostr"}`: without the `#`.
/// - `{"invoice": "lnbc…"}`: a lightning invoice.
/// - `{"indexed_mention": "…"}`: an old-style `#[n]` tag reference.
/// - `{"mention": "<bech32>", "type": …}`: a `nostr:` mention, the bech32
///   without the scheme. `type` is `profile` (npub/nprofile), `note`
///   (note1/nevent1), `addr` (naddr), `relay` or `secret`. A profile also
///   has `pubkey` (hex) and, when nostrdb has their profile, `name` and
///   `picture`; a note has `id` (hex). `href` is the absolute URL this
///   notecrumbs serves the mention at (a profile's page, a note's permalink
///   or bech32 page), present only when it will serve it: personal mode
///   never fetches, so there it is omitted for what nostrdb doesn't have.
///
/// A note nostrdb has no blocks for is one text block of its content.
/// Everything comes from nostrdb; nothing is fetched.
pub(crate) fn write_note_blocks(
    out: &mut Vec<u8>,
    app: &Notecrumbs,
    txn: &Transaction,
    note: &Note,
) -> Result<(), Error> {
    let Some(blocks) = note
        .key()
        .and_then(|key| app.ndb.get_blocks_by_key(txn, key).ok())
    else {
        out.extend_from_slice(b"[{\"text\":");
        serde_json::to_writer(&mut *out, note.content())?;
        out.extend_from_slice(b"}]");
        return Ok(());
    };

    out.push(b'[');
    for (i, block) in blocks.iter(note).enumerate() {
        if i != 0 {
            out.push(b',');
        }
        write!(out, "{{\"{}\":", blocktype_name(&block.blocktype()))?;
        serde_json::to_writer(&mut *out, block.as_str())?;
        if let Some(mention) = block.as_mention() {
            write_mention_fields(out, app, txn, &mention, block.as_str())?;
        }
        out.push(b'}');
    }
    out.push(b']');
    Ok(())
}

/// The fields after `"mention"` in a mention block for `bech32`; see
/// [`write_note_blocks`].
fn write_mention_fields(
    out: &mut Vec<u8>,
    app: &Notecrumbs,
    txn: &Transaction,
    mention: &Mention,
    bech32: &str,
) -> Result<(), Error> {
    match mention {
        Mention::Pubkey(p) => write_profile_mention(out, app, txn, p.pubkey()),
        Mention::Profile(p) => write_profile_mention(out, app, txn, p.pubkey()),
        Mention::Note(n) => write_note_mention(out, app, txn, n.id(), bech32),
        Mention::Event(e) => write_note_mention(out, app, txn, e.id(), bech32),
        Mention::Addr(_) => {
            out.extend_from_slice(b",\"type\":\"addr\"");
            if app.config.fetch_on_demand() {
                write_href(out, &format!("{}/{bech32}", app.config.base_url))?;
            }
            Ok(())
        }
        Mention::Relay(_) => {
            out.extend_from_slice(b",\"type\":\"relay\"");
            Ok(())
        }
        Mention::Secret(_) => {
            out.extend_from_slice(b",\"type\":\"secret\"");
            Ok(())
        }
    }
}

/// A profile mention's fields: its pubkey, the name and picture nostrdb has
/// for it, and its page when this notecrumbs serves one.
fn write_profile_mention(
    out: &mut Vec<u8>,
    app: &Notecrumbs,
    txn: &Transaction,
    pubkey: &[u8; 32],
) -> Result<(), Error> {
    write!(
        out,
        ",\"type\":\"profile\",\"pubkey\":\"{}\"",
        hex::encode(pubkey)
    )?;
    let record = app.ndb.get_profile_by_pubkey(txn, pubkey).ok();
    if let Some(name) = get_profile_display_name(record.as_ref()) {
        out.extend_from_slice(b",\"name\":");
        serde_json::to_writer(&mut *out, name)?;
    }
    let picture = record
        .as_ref()
        .and_then(|r| r.record().profile())
        .and_then(|p| p.picture())
        .map(str::trim)
        .filter(|url| !url.is_empty());
    if let Some(picture) = picture {
        out.extend_from_slice(b",\"picture\":");
        serde_json::to_writer(&mut *out, picture)?;
    }
    let served = app.config.fetch_on_demand()
        || record.is_some()
        || app.config.user_by_pubkey(pubkey).is_some();
    if served {
        write_href(out, &profile_canonical_url(app, pubkey))?;
    }
    Ok(())
}

/// A note mention's fields: its id, and its URL here (the permalink of a
/// stored note by an indexed user, else its bech32 page) when this
/// notecrumbs serves it.
fn write_note_mention(
    out: &mut Vec<u8>,
    app: &Notecrumbs,
    txn: &Transaction,
    id: &[u8; 32],
    bech32: &str,
) -> Result<(), Error> {
    write!(out, ",\"type\":\"note\",\"id\":\"{}\"", hex::encode(id))?;
    match app.ndb.get_note_by_id(txn, id) {
        Ok(quoted) => write_href(out, &canonical_url(&app.config, &quoted)),
        Err(_) if app.config.fetch_on_demand() => {
            write_href(out, &format!("{}/{bech32}", app.config.base_url))
        }
        Err(_) => Ok(()),
    }
}

fn write_href(out: &mut Vec<u8>, href: &str) -> Result<(), Error> {
    out.extend_from_slice(b",\"href\":");
    serde_json::to_writer(&mut *out, href)?;
    Ok(())
}

fn ends_with(haystack: &str, needle: &str) -> bool {
    if haystack.len() < needle.len() {
        return false;
    }
    haystack
        .get(haystack.len() - needle.len()..)
        .is_some_and(|tail| tail.eq_ignore_ascii_case(needle))
}

fn strip_querystring(url: &str) -> &str {
    let end = url.find(['?', '#']).unwrap_or(url.len());

    &url[..end]
}

fn is_video(url: &str) -> bool {
    const VIDEOS: [&str; 2] = ["mp4", "mov"];

    VIDEOS
        .iter()
        .any(|ext| ends_with(strip_querystring(url), ext))
}

fn is_image(url: &str) -> bool {
    const IMAGES: [&str; 10] = [
        "jpg", "jpeg", "png", "gif", "webp", "svg", "avif", "bmp", "ico", "apng",
    ];

    IMAGES
        .iter()
        .any(|ext| ends_with(strip_querystring(url), ext))
}

/// Gets the display name for a profile, preferring display_name, falling back to name.
fn get_profile_display_name<'a>(record: Option<&ProfileRecord<'a>>) -> Option<&'a str> {
    let profile = record?.record().profile()?;
    let display_name = profile.display_name().filter(|n| !n.trim().is_empty());
    let username = profile.name().filter(|n| !n.trim().is_empty());
    display_name.or(username)
}

/// Render `note`'s blocks as HTML into `body`. Mention links are
/// `{link_base}/{bech32}`: site-relative with an empty `link_base`, absolute
/// with the site's base URL (for feeds read off-site).
pub fn render_note_content(
    body: &mut Vec<u8>,
    note: &Note,
    blocks: &Blocks,
    ndb: &Ndb,
    txn: &Transaction,
    link_base: &str,
) {
    for block in blocks.iter(note) {
        match block.blocktype() {
            BlockType::Url => {
                let url = html_escape::encode_text(block.as_str());
                if is_image(&url) {
                    let _ = write!(body, r#"<img src="{}">"#, url);
                } else if is_video(&url) {
                    let _ = write!(
                        body,
                        r#"<video src="{}" loop autoplay muted playsinline controls></video>"#,
                        url
                    );
                } else {
                    let _ = write!(body, r#"<a href="{}">{}</a>"#, url, url);
                }
            }

            BlockType::Hashtag => {
                let hashtag = html_escape::encode_text(block.as_str());
                let _ = write!(body, r#"<span class="hashtag">#{}</span>"#, hashtag);
            }

            BlockType::Text => {
                let text = html_escape::encode_text(block.as_str()).replace("\n", "<br/>");
                let _ = write!(body, r"{}", text);
            }

            BlockType::Invoice => {
                let _ = write!(body, r"{}", block.as_str());
            }

            BlockType::MentionIndex => {
                let _ = write!(body, r"@nostrich");
            }

            BlockType::MentionBech32 => {
                let mention = block.as_mention().unwrap();
                let pubkey = match mention {
                    Mention::Profile(p) => Some(p.pubkey()),
                    Mention::Pubkey(p) => Some(p.pubkey()),
                    _ => None,
                };

                if let Some(pk) = pubkey {
                    // Profile/pubkey mentions: a chip with their avatar and name
                    let chip = profile_chip_html(ndb, txn, pk, block.as_str(), link_base);
                    let _ = write!(body, "{chip}");
                } else {
                    match mention {
                        // Event/note mentions: skip inline rendering (shown as embedded quotes)
                        Mention::Event(_) | Mention::Note(_) => {}

                        // Other mentions: link with abbreviated bech32
                        _ => {
                            let _ = write!(
                                body,
                                r#"<a href="{link_base}/{bech32}">{abbrev}</a>"#,
                                bech32 = block.as_str(),
                                abbrev = abbrev_str(block.as_str())
                            );
                        }
                    }
                }
            }
        };
    }
}

/// Represents a quoted event reference from a q tag (NIP-18) or inline mention.
///
/// Not `PartialEq`: the same target is written with a different `bech32` and
/// `relays` in each form, so compare with [`QuoteRef::same_target`].
#[derive(Clone)]
pub enum QuoteRef {
    Event {
        id: [u8; 32],
        bech32: Option<String>,
        relays: Vec<RelayUrl>,
    },
    Article {
        addr: String,
        bech32: Option<String>,
        relays: Vec<RelayUrl>,
    },
}

impl QuoteRef {
    /// Whether both point at the same event or article, however each was
    /// written.
    fn same_target(&self, other: &QuoteRef) -> bool {
        match (self, other) {
            (QuoteRef::Event { id: a, .. }, QuoteRef::Event { id: b, .. }) => a == b,
            (QuoteRef::Article { addr: a, .. }, QuoteRef::Article { addr: b, .. }) => a == b,
            _ => false,
        }
    }

    fn relays_mut(&mut self) -> &mut Vec<RelayUrl> {
        match self {
            QuoteRef::Event { relays, .. } | QuoteRef::Article { relays, .. } => relays,
        }
    }
}

/// Extracts quote references from inline nevent/note mentions in content.
fn extract_quote_refs_from_content(note: &Note, blocks: &Blocks) -> Vec<QuoteRef> {
    use nostr_sdk::prelude::Nip19;

    let mut quotes = Vec::new();

    for block in blocks.iter(note) {
        if block.blocktype() != BlockType::MentionBech32 {
            continue;
        }

        let Some(mention) = block.as_mention() else {
            continue;
        };

        match mention {
            Mention::Event(_ev) => {
                let bech32_str = block.as_str();
                // Parse to get relay hints from nevent
                if let Ok(Nip19::Event(ev)) = Nip19::from_bech32(bech32_str) {
                    let relays: Vec<RelayUrl> = ev.relays.to_vec();
                    quotes.push(QuoteRef::Event {
                        id: *ev.event_id.as_bytes(),
                        bech32: Some(bech32_str.to_string()),
                        relays,
                    });
                } else if let Ok(Nip19::EventId(id)) = Nip19::from_bech32(bech32_str) {
                    // note1 format has no relay hints
                    quotes.push(QuoteRef::Event {
                        id: *id.as_bytes(),
                        bech32: Some(bech32_str.to_string()),
                        relays: vec![],
                    });
                }
            }
            Mention::Note(_note_ref) => {
                let bech32_str = block.as_str();
                // note1 format has no relay hints
                if let Ok(Nip19::EventId(id)) = Nip19::from_bech32(bech32_str) {
                    quotes.push(QuoteRef::Event {
                        id: *id.as_bytes(),
                        bech32: Some(bech32_str.to_string()),
                        relays: vec![],
                    });
                }
            }
            // naddr mentions - articles (30023/30024) and highlights (9802)
            Mention::Addr(_) => {
                let bech32_str = block.as_str();
                if let Ok(Nip19::Coordinate(coord)) = Nip19::from_bech32(bech32_str) {
                    let kind = coord.kind.as_u16();
                    if kind == 30023 || kind == 30024 || kind == 9802 {
                        let addr = format!(
                            "{}:{}:{}",
                            kind,
                            coord.public_key.to_hex(),
                            coord.identifier
                        );
                        quotes.push(QuoteRef::Article {
                            addr,
                            bech32: Some(bech32_str.to_string()),
                            relays: coord.relays,
                        });
                    }
                }
            }
            _ => {}
        }
    }

    quotes
}

/// Extracts quote references from q tags (NIP-18 quote reposts).
fn extract_quote_refs_from_tags(note: &Note) -> Vec<QuoteRef> {
    use nostr_sdk::prelude::Nip19;

    let mut quotes = Vec::new();

    for tag in note.tags() {
        if tag.get_str(0) != Some("q") {
            continue;
        }

        // Optional relay hint in third element of q tag
        let tag_relay_hint: Option<RelayUrl> = tag
            .get_str(2)
            .filter(|s| !s.is_empty())
            .and_then(|s| RelayUrl::parse(s).ok());

        // A hex event id (NIP-18's form): nostrdb stores 64-hex tag values
        // as packed ids, which `get_str` doesn't return.
        if let Some(id) = tag.get_id(1) {
            quotes.push(QuoteRef::Event {
                id: *id,
                bech32: None,
                relays: tag_relay_hint.into_iter().collect(),
            });
            continue;
        }

        let Some(value) = tag.get_str(1) else {
            continue;
        };
        let trimmed = value.trim();

        // Try nevent/note bech32
        if trimmed.starts_with("nevent1") || trimmed.starts_with("note1") {
            if let Ok(nip19) = Nip19::from_bech32(trimmed) {
                match nip19 {
                    Nip19::Event(ev) => {
                        // Combine relays from nevent with q tag relay hint
                        let mut relays: Vec<RelayUrl> = ev.relays.to_vec();
                        if let Some(hint) = &tag_relay_hint {
                            if !relays.contains(hint) {
                                relays.push(hint.clone());
                            }
                        }
                        quotes.push(QuoteRef::Event {
                            id: *ev.event_id.as_bytes(),
                            bech32: Some(trimmed.to_owned()),
                            relays,
                        });
                        continue;
                    }
                    Nip19::EventId(id) => {
                        quotes.push(QuoteRef::Event {
                            id: *id.as_bytes(),
                            bech32: Some(trimmed.to_owned()),
                            relays: tag_relay_hint.clone().into_iter().collect(),
                        });
                        continue;
                    }
                    _ => {}
                }
            }
        }

        // Try naddr bech32
        if trimmed.starts_with("naddr1") {
            if let Ok(Nip19::Coordinate(coord)) = Nip19::from_bech32(trimmed) {
                let addr = format!(
                    "{}:{}:{}",
                    coord.kind.as_u16(),
                    coord.public_key.to_hex(),
                    coord.identifier
                );
                // Combine relays from naddr with q tag relay hint
                let mut relays = coord.relays;
                if let Some(hint) = &tag_relay_hint {
                    if !relays.contains(hint) {
                        relays.push(hint.clone());
                    }
                }
                quotes.push(QuoteRef::Article {
                    addr,
                    bech32: Some(trimmed.to_owned()),
                    relays,
                });
                continue;
            }
        }

        // Try article address format
        if trimmed.starts_with("30023:") || trimmed.starts_with("30024:") {
            quotes.push(QuoteRef::Article {
                addr: trimmed.to_owned(),
                bech32: None,
                relays: tag_relay_hint.into_iter().collect(),
            });
            continue;
        }

        // Try hex event ID
        if let Ok(bytes) = hex::decode(trimmed) {
            if let Ok(id) = bytes.try_into() {
                quotes.push(QuoteRef::Event {
                    id,
                    bech32: None,
                    relays: tag_relay_hint.into_iter().collect(),
                });
            }
        }
    }

    quotes
}

/// Collects a note's quote refs: its `q` tags, then its inline mentions.
///
/// NIP-18 has every inline mention of an event repeated as a `q` tag, so a
/// quote usually arrives in both forms. Each target is returned once, in the
/// form it was first written, with the relay hints of all its forms.
pub fn collect_all_quote_refs(ndb: &Ndb, txn: &Transaction, note: &Note) -> Vec<QuoteRef> {
    let inline = note
        .key()
        .and_then(|k| ndb.get_blocks_by_key(txn, k).ok())
        .map(|blocks| extract_quote_refs_from_content(note, &blocks))
        .unwrap_or_default();

    let mut refs: Vec<QuoteRef> = Vec::new();
    for mut quote_ref in extract_quote_refs_from_tags(note).into_iter().chain(inline) {
        match refs.iter_mut().find(|seen| seen.same_target(&quote_ref)) {
            Some(seen) => {
                let relays = seen.relays_mut();
                for relay in quote_ref.relays_mut().drain(..) {
                    if !relays.contains(&relay) {
                        relays.push(relay);
                    }
                }
            }
            None => refs.push(quote_ref),
        }
    }

    refs
}

/// Looks up an article by address (kind:pubkey:d-tag) and returns the note key + optional title.
fn lookup_article_by_addr(
    ndb: &Ndb,
    txn: &Transaction,
    addr: &str,
) -> Option<(NoteKey, Option<String>)> {
    let parts: Vec<&str> = addr.splitn(3, ':').collect();
    if parts.len() < 3 {
        return None;
    }

    let kind: u64 = parts[0].parse().ok()?;
    let pubkey_bytes = hex::decode(parts[1]).ok()?;
    let pubkey: [u8; 32] = pubkey_bytes.try_into().ok()?;
    let d_identifier = parts[2];

    let filter = Filter::new().authors([&pubkey]).kinds([kind]).build();
    let results = ndb.query(txn, &[filter], 10).ok()?;

    for result in results {
        let mut found_d_match = false;
        let mut title = None;

        for tag in result.note.tags() {
            let tag_name = tag.get_str(0)?;
            match tag_name {
                "d" => {
                    if tag.get_str(1) == Some(d_identifier) {
                        found_d_match = true;
                    }
                }
                "title" => {
                    if let Some(t) = tag.get_str(1) {
                        if !t.trim().is_empty() {
                            title = Some(t.to_owned());
                        }
                    }
                }
                _ => {}
            }
        }

        if found_d_match {
            return Some((result.note_key, title));
        }
    }

    None
}

/// Builds a link URL for a quote reference.
fn build_quote_link(quote_ref: &QuoteRef) -> String {
    use nostr_sdk::prelude::{Coordinate, EventId, Kind};

    match quote_ref {
        QuoteRef::Event { id, bech32, .. } => {
            if let Some(b) = bech32 {
                return format!("/{}", b);
            }
            if let Ok(b) =
                EventId::from_slice(id).map(|eid| eid.to_bech32().expect("infallible apparently"))
            {
                return format!("/{}", b);
            }
        }
        QuoteRef::Article { addr, bech32, .. } => {
            if let Some(b) = bech32 {
                return format!("/{}", b);
            }
            let parts: Vec<&str> = addr.splitn(3, ':').collect();
            if parts.len() >= 3 {
                if let Ok(kind) = parts[0].parse::<u16>() {
                    if let Ok(pubkey) = PublicKey::from_hex(parts[1]) {
                        let coordinate =
                            Coordinate::new(Kind::from(kind), pubkey).identifier(parts[2]);
                        if let Ok(naddr) = coordinate.to_bech32() {
                            return format!("/{}", naddr);
                        }
                    }
                }
            }
        }
    }
    "#".to_string()
}

/// Builds embedded quote HTML for referenced events.
fn build_embedded_quotes_html(ndb: &Ndb, txn: &Transaction, quote_refs: &[QuoteRef]) -> String {
    use nostrdb::NoteReply;

    if quote_refs.is_empty() {
        return String::new();
    }

    let mut quotes_html = String::new();

    for quote_ref in quote_refs {
        let quoted_note = match quote_ref {
            QuoteRef::Event { id, .. } => match ndb.get_note_by_id(txn, id) {
                Ok(note) => note,
                Err(_) => continue,
            },
            QuoteRef::Article { addr, .. } => match lookup_article_by_addr(ndb, txn, addr) {
                Some((note_key, _title)) => match ndb.get_note_by_key(txn, note_key) {
                    Ok(note) => note,
                    Err(_) => continue,
                },
                None => continue,
            },
        };

        // Get author profile (filter empty strings for proper fallback)
        let profile_info = ndb
            .get_profile_by_pubkey(txn, quoted_note.pubkey())
            .ok()
            .and_then(|rec| {
                rec.record().profile().map(|p| {
                    let display_name = p
                        .display_name()
                        .filter(|s| !s.is_empty())
                        .or_else(|| p.name().filter(|s| !s.is_empty()))
                        .map(|n| n.to_owned());
                    let username = p
                        .name()
                        .filter(|s| !s.is_empty())
                        .map(|n| format!("@{}", n));
                    let pfp_url = p.picture().filter(|s| !s.is_empty()).map(|s| s.to_owned());
                    QuoteProfileInfo {
                        display_name,
                        username,
                        pfp_url,
                    }
                })
            })
            .unwrap_or(QuoteProfileInfo {
                display_name: None,
                username: None,
                pfp_url: None,
            });

        let display_name = profile_info
            .display_name
            .unwrap_or_else(|| "nostrich".to_string());
        let display_name_html = html_escape::encode_text(&display_name);
        let username_html = profile_info
            .username
            .map(|u| {
                format!(
                    r#" <span class="damus-embedded-quote-username">{}</span>"#,
                    html_escape::encode_text(&u)
                )
            })
            .unwrap_or_default();

        let pfp_html = profile_info
            .pfp_url
            .filter(|url| !url.trim().is_empty())
            .map(|url| {
                let pfp_attr = html_escape::encode_double_quoted_attribute(&url);
                format!(
                    r#"<img src="{}" class="damus-embedded-quote-avatar" alt="" />"#,
                    pfp_attr
                )
            })
            .unwrap_or_else(|| {
                r#"<img src="/img/no-profile.svg" class="damus-embedded-quote-avatar" alt="" />"#
                    .to_string()
            });

        let relative_time = format_relative_time(quoted_note.created_at());
        let time_html = html_escape::encode_text(&relative_time);

        // Detect reply using nostrdb's NoteReply
        let reply_html = NoteReply::new(quoted_note.tags())
            .reply()
            .and_then(|reply_ref| ndb.get_note_by_id(txn, reply_ref.id).ok())
            .and_then(|parent| {
                get_profile_display_name(
                    ndb.get_profile_by_pubkey(txn, parent.pubkey())
                        .ok()
                        .as_ref(),
                )
                .map(|name| format!("@{}", name))
            })
            .map(|name| {
                format!(
                    r#"<div class="damus-embedded-quote-reply">Replying to {}</div>"#,
                    html_escape::encode_text(&name)
                )
            })
            .unwrap_or_default();

        // For articles, we use a special card layout with image, title, summary, word count
        let (content_preview, is_truncated, type_indicator, content_class, article_card) =
            match quoted_note.kind() {
                // For articles, extract metadata and build card layout
                30023 | 30024 => {
                    let mut title: Option<&str> = None;
                    let mut image: Option<&str> = None;
                    let mut summary: Option<&str> = None;

                    for tag in quoted_note.tags() {
                        let mut iter = tag.into_iter();
                        let Some(tag_name) = iter.next().and_then(|n| n.variant().str()) else {
                            continue;
                        };
                        let tag_value = iter.next().and_then(|n| n.variant().str());
                        match tag_name {
                            "title" => title = tag_value,
                            "image" => image = tag_value.filter(|s| !s.is_empty()),
                            "summary" => summary = tag_value.filter(|s| !s.is_empty()),
                            _ => {}
                        }
                    }

                    // Calculate word count
                    let word_count = quoted_note.content().split_whitespace().count();
                    let word_count_text = format!("{} Words", word_count);

                    // Build article card HTML
                    let title_text = title.unwrap_or("Untitled article");
                    let title_html = html_escape::encode_text(title_text);

                    let image_html = image
                        .map(|url| {
                            let url_attr = html_escape::encode_double_quoted_attribute(url);
                            format!(
                                r#"<img src="{}" class="damus-embedded-article-image" alt="" />"#,
                                url_attr
                            )
                        })
                        .unwrap_or_default();

                    let summary_html = summary
                        .map(|s| {
                            let text = html_escape::encode_text(abbreviate(s, 150));
                            format!(
                                r#"<div class="damus-embedded-article-summary">{}</div>"#,
                                text
                            )
                        })
                        .unwrap_or_default();

                    let draft_class = if quoted_note.kind() == 30024 {
                        " damus-embedded-article-draft"
                    } else {
                        ""
                    };

                    let card_html = format!(
                        r#"{image}<div class="damus-embedded-article-title{draft}">{title}</div>{summary}<div class="damus-embedded-article-wordcount">{words}</div>"#,
                        image = image_html,
                        draft = draft_class,
                        title = title_html,
                        summary = summary_html,
                        words = word_count_text
                    );

                    (
                        String::new(),
                        false,
                        "",
                        " damus-embedded-quote-article",
                        Some(card_html),
                    )
                }
                // For highlights, use left border styling (no tag needed)
                9802 => {
                    let full_content = quoted_note.content();
                    let content = abbreviate(full_content, 200);
                    let truncated = content.len() < full_content.len();
                    (
                        content.to_string(),
                        truncated,
                        "",
                        " damus-embedded-quote-highlight",
                        None,
                    )
                }
                _ => {
                    let full_content = quoted_note.content();
                    let content = abbreviate(full_content, 280);
                    let truncated = content.len() < full_content.len();
                    (content.to_string(), truncated, "", "", None)
                }
            };
        let content_html = html_escape::encode_text(&content_preview).replace("\n", " ");

        // Build link to quoted note
        let link = build_quote_link(quote_ref);

        // For articles, use card layout; for other types, use regular content layout
        let body_html = if let Some(card) = article_card {
            card
        } else {
            let show_more = if is_truncated {
                r#" <span class="damus-embedded-quote-showmore">Show more</span>"#
            } else {
                ""
            };
            format!(
                r#"<div class="damus-embedded-quote-content{class}">{content}{showmore}</div>"#,
                class = content_class,
                content = content_html,
                showmore = show_more
            )
        };

        let _ = write!(
            quotes_html,
            r#"<a href="{link}" class="damus-embedded-quote{content_class}">
                <div class="damus-embedded-quote-header">
                    {pfp}
                    <span class="damus-embedded-quote-author">{name}</span>{username}
                    <span class="damus-embedded-quote-time">· {time}</span>
                    {type_indicator}
                </div>
                {reply}
                {body}
            </a>"#,
            link = link,
            content_class = content_class,
            pfp = pfp_html,
            name = display_name_html,
            username = username_html,
            time = time_html,
            type_indicator = type_indicator,
            reply = reply_html,
            body = body_html
        );
    }

    if quotes_html.is_empty() {
        return String::new();
    }

    format!(
        r#"<div class="damus-embedded-quotes">{}</div>"#,
        quotes_html
    )
}

struct Profile<'a> {
    pub key: PublicKey,
    pub record: Option<ProfileRecord<'a>>,
}

impl<'a> Profile<'a> {
    pub fn from_record(key: PublicKey, record: Option<ProfileRecord<'a>>) -> Self {
        Self { key, record }
    }
}

fn author_display_html(profile: Option<&ProfileRecord<'_>>) -> String {
    let profile_name_raw = get_profile_display_name(profile).unwrap_or("nostrich");
    html_escape::encode_text(profile_name_raw).into_owned()
}

/// Returns the @username handle markup if available, empty string otherwise.
/// Uses profile.name() (the NIP-01 "name" field) as the handle.
fn author_handle_html(profile: Option<&ProfileRecord<'_>>) -> String {
    profile
        .and_then(|p| p.record().profile())
        .and_then(|p| p.name())
        .filter(|name| !name.is_empty())
        .map(|name| {
            let escaped = html_escape::encode_text(name);
            format!(r#"<span class="damus-note-handle">@{}</span>"#, escaped)
        })
        .unwrap_or_default()
}

/// Extracts parent note info for thread layout.
/// Returns None if the note is not a reply.
struct ParentNoteInfo {
    link: String,
    pfp: String,
    name_html: String,
    time_html: String,
    content_html: String,
}

fn get_parent_note_info(
    ndb: &Ndb,
    txn: &Transaction,
    note: &Note,
    base_url: &str,
) -> Option<ParentNoteInfo> {
    use nostrdb::NoteReply;

    let reply_info = NoteReply::new(note.tags());
    let parent_ref = reply_info.reply().or_else(|| reply_info.root())?;

    let link = EventId::from_byte_array(*parent_ref.id)
        .to_bech32()
        .map(|b| format!("{}/{}", base_url, b))
        .unwrap_or_else(|_| "#".to_string());

    match ndb.get_note_by_id(txn, parent_ref.id) {
        Ok(parent_note) => {
            let parent_profile = ndb.get_profile_by_pubkey(txn, parent_note.pubkey()).ok();
            let name = get_profile_display_name(parent_profile.as_ref()).unwrap_or("nostrich");

            let content = abbreviate(parent_note.content(), 200);
            let ellipsis = if content.len() < parent_note.content().len() {
                "..."
            } else {
                ""
            };

            let pfp = pfp_url_attr(
                parent_profile.as_ref().and_then(|r| r.record().profile()),
                base_url,
            );

            Some(ParentNoteInfo {
                link,
                pfp,
                name_html: html_escape::encode_text(name).into_owned(),
                time_html: html_escape::encode_text(&format_relative_time(
                    parent_note.created_at(),
                ))
                .into_owned(),
                content_html: format!("{}{}", html_escape::encode_text(content), ellipsis),
            })
        }
        Err(_) => {
            let id_display = EventId::from_byte_array(*parent_ref.id)
                .to_bech32()
                .map(|b| abbrev_str(&b))
                .unwrap_or_else(|_| "a note".to_string());

            Some(ParentNoteInfo {
                link,
                pfp: format!("{}/img/no-profile.svg", base_url),
                name_html: html_escape::encode_text(&id_display).into_owned(),
                time_html: String::new(),
                content_html: String::new(),
            })
        }
    }
}

fn build_note_stats_html(ndb: &Ndb, txn: &Transaction, note: &Note, is_root: bool) -> String {
    let meta = match ndb.get_note_metadata(txn, note.id()) {
        Ok(m) => m,
        Err(_) => return String::new(),
    };

    let mut total_reactions: u32 = 0;
    let mut reply_count: u32 = 0;
    let mut repost_count: u16 = 0;
    let mut emojis: Vec<(String, u32)> = Vec::new();

    for entry in meta {
        match entry {
            NoteMetadataEntryVariant::Counts(counts) => {
                total_reactions = counts.reactions();
                reply_count = if is_root {
                    counts.thread_replies()
                } else {
                    counts.direct_replies() as u32
                };
                repost_count = counts.reposts();
            }
            NoteMetadataEntryVariant::Reaction(reaction) => {
                let mut buf = [0i8; 128];
                let s = reaction.as_str(&mut buf);
                let count = reaction.count();
                if count > 0 && s != "+" && !s.is_empty() {
                    emojis.push((s.to_string(), count));
                }
            }
            NoteMetadataEntryVariant::Unknown(_)
            | NoteMetadataEntryVariant::Zap(_)
            | NoteMetadataEntryVariant::ZapUnverified(_) => {}
        }
    }

    if total_reactions == 0 && reply_count == 0 && repost_count == 0 {
        return String::new();
    }

    let mut html = String::from(r#"<div class="damus-note-stats">"#);

    // Reply count
    if reply_count > 0 {
        html.push_str(&format!(
            r#"<span class="damus-stat"><svg class="damus-stat-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z"></path></svg><span class="damus-stat-count">{}</span></span>"#,
            reply_count
        ));
    }

    // Repost count
    if repost_count > 0 {
        html.push_str(&format!(
            r#"<span class="damus-stat"><svg class="damus-stat-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M17 1l4 4-4 4"></path><path d="M3 11V9a4 4 0 0 1 4-4h14"></path><path d="M7 23l-4-4 4-4"></path><path d="M21 13v2a4 4 0 0 1-4 4H3"></path></svg><span class="damus-stat-count">{}</span></span>"#,
            repost_count
        ));
    }

    // Reactions
    if total_reactions > 0 {
        emojis.sort_by_key(|emoji| std::cmp::Reverse(emoji.1));
        let custom_total: u32 = emojis.iter().map(|(_, c)| c).sum();
        let likes = total_reactions.saturating_sub(custom_total);

        if likes > 0 {
            html.push_str(&format!(
                r#"<span class="damus-stat"><span class="damus-reaction-emoji">❤️</span><span class="damus-stat-count">{}</span></span>"#,
                likes
            ));
        }

        for (emoji, count) in emojis.iter().take(5) {
            html.push_str(&format!(
                r#"<span class="damus-stat"><span class="damus-reaction-emoji">{}</span><span class="damus-stat-count">{}</span></span>"#,
                html_escape::encode_text(emoji),
                count
            ));
        }
    }

    html.push_str("</div>");
    html
}

/// Build HTML for direct replies to a note, shown below the note content.
fn build_replies_html(app: &Notecrumbs, txn: &Transaction, note: &Note, base_url: &str) -> String {
    use crate::render::DIRECT_REPLY_LIMIT;
    let filter = Filter::new()
        .kinds([1])
        .event(note.id())
        .limit(DIRECT_REPLY_LIMIT as u64)
        .build();
    let mut results = match app.ndb.query(txn, &[filter], DIRECT_REPLY_LIMIT) {
        Ok(r) => r,
        Err(_) => return String::new(),
    };

    if results.is_empty() {
        return String::new();
    }

    // Sort by created_at ascending (oldest first)
    results.sort_by_key(|r| r.note.created_at());

    // Only show direct replies, not deeper thread replies
    let note_id = note.id();
    let mut html = String::from(r#"<section class="damus-replies">"#);
    let mut count = 0;

    for result in &results {
        let reply = &result.note;

        // Filter to only direct replies (where the reply target is this note)
        use nostrdb::NoteReply;
        let reply_info = NoteReply::new(reply.tags());
        let is_direct = reply_info
            .reply()
            .map(|r| r.id == note_id)
            .unwrap_or_else(|| {
                // If no reply tag, check root
                reply_info.root().map(|r| r.id == note_id).unwrap_or(false)
            });
        if !is_direct {
            continue;
        }

        let profile_rec = app.ndb.get_profile_by_pubkey(txn, reply.pubkey()).ok();
        let display_name = get_profile_display_name(profile_rec.as_ref()).unwrap_or("nostrich");
        let display_name_html = html_escape::encode_text(display_name);

        let pfp_url = profile_rec
            .as_ref()
            .and_then(|r| r.record().profile())
            .and_then(|p| p.picture())
            .filter(|s| !s.is_empty())
            .unwrap_or("/img/no-profile.svg");
        let pfp_attr = html_escape::encode_double_quoted_attribute(pfp_url);

        let time_str = format_relative_time(reply.created_at());
        let time_html = html_escape::encode_text(&time_str);

        let content = abbreviate(reply.content(), 300);
        let ellipsis = if content.len() < reply.content().len() {
            "..."
        } else {
            ""
        };
        let content_html = format!("{}{}", html_escape::encode_text(content), ellipsis);

        let reply_nevent = Nip19Event::new(EventId::from_byte_array(reply.id().to_owned()));
        let reply_id = reply_nevent.to_bech32().unwrap_or_default();

        let _ = write!(
            html,
            r#"<a href="{base}/{reply_id}" class="damus-reply">
                <img src="{pfp}" class="damus-reply-avatar" alt="" />
                <div class="damus-reply-body">
                    <div class="damus-reply-header">
                        <span class="damus-reply-author">{author}</span>
                        <span class="damus-reply-time">&middot; {time}</span>
                    </div>
                    <div class="damus-reply-content">{content}</div>
                </div>
            </a>"#,
            base = base_url,
            reply_id = reply_id,
            pfp = pfp_attr,
            author = display_name_html,
            time = time_html,
            content = content_html,
        );
        count += 1;
    }

    if count == 0 {
        return String::new();
    }

    html.push_str("</section>");
    html
}

fn build_note_content_html(
    app: &Notecrumbs,
    note: &Note,
    txn: &Transaction,
    base_url: &str,
    profile: &Profile<'_>,
    relays: &[RelayUrl],
) -> String {
    let mut body_buf = Vec::new();
    let blocks = note
        .key()
        .and_then(|nk| app.ndb.get_blocks_by_key(txn, nk).ok());

    if let Some(ref blocks) = blocks {
        render_note_content(&mut body_buf, note, blocks, &app.ndb, txn, "");
    } else {
        let _ = write!(body_buf, "{}", html_escape::encode_text(note.content()));
    }

    let author_display = author_display_html(profile.record.as_ref());
    let author_handle = author_handle_html(profile.record.as_ref());
    let npub = profile.key.to_bech32().unwrap();
    let note_body = String::from_utf8(body_buf).unwrap_or_default();
    let pfp_attr = pfp_url_attr(
        profile.record.as_ref().and_then(|r| r.record().profile()),
        base_url,
    );
    let timestamp_attr = note.created_at().to_string();
    let nevent = Nip19Event::new(EventId::from_byte_array(note.id().to_owned()))
        .relays(relays.iter().cloned());
    let note_id = nevent.to_bech32().unwrap();

    let quote_refs = collect_all_quote_refs(&app.ndb, txn, note);
    let quotes_html = build_embedded_quotes_html(&app.ndb, txn, &quote_refs);
    let parent_info = get_parent_note_info(&app.ndb, txn, note, base_url);
    let is_root = parent_info.is_none();
    let stats_html = build_note_stats_html(&app.ndb, txn, note, is_root);
    let replies_html = build_replies_html(app, txn, note, base_url);

    match parent_info {
        Some(parent) => {
            // Thread layout: one avatar column spanning both notes with a line between
            let time_html = if parent.time_html.is_empty() {
                String::new()
            } else {
                format!(
                    r#"<span class="damus-thread-parent-time">&middot; {}</span>"#,
                    parent.time_html
                )
            };
            let content_html = if parent.content_html.is_empty() {
                String::new()
            } else {
                format!(
                    r#"<div class="damus-thread-parent-text">{}</div>"#,
                    parent.content_html
                )
            };

            format!(
                r#"<article class="damus-card damus-note damus-thread">
                    <div class="damus-thread-grid">
                        <div class="damus-thread-line"></div>
                        <a href="{parent_link}" class="damus-thread-pfp damus-thread-pfp-parent">
                            <img src="{parent_pfp}" class="damus-thread-avatar" alt="" />
                        </a>
                        <a href="{parent_link}" class="damus-thread-parent-content">
                            <div class="damus-thread-parent-meta">
                                <span class="damus-thread-parent-author">{parent_name}</span>
                                {time}
                            </div>
                            {content}
                        </a>
                        <a href="{base}/{npub}" class="damus-thread-pfp damus-thread-pfp-reply">
                            <img src="{pfp}" class="damus-thread-avatar" alt="{author} profile picture" />
                        </a>
                        <div class="damus-thread-reply-content">
                            <div class="damus-thread-reply-meta">
                                <a href="{base}/{npub}">
                                    <span class="damus-note-author">{author}</span>
                                    {handle}
                                </a>
                                <a href="{base}/{note_id}">
                                    <time class="damus-note-time" data-timestamp="{ts}" datetime="{ts}" title="{ts}">{ts}</time>
                                </a>
                            </div>
                            <div class="damus-note-body">{body}</div>
                            {quotes}
                            {stats}
                        </div>
                    </div>
                </article>
                {replies}"#,
                parent_link = parent.link,
                parent_pfp = parent.pfp,
                parent_name = parent.name_html,
                time = time_html,
                content = content_html,
                base = base_url,
                npub = npub,
                pfp = pfp_attr,
                author = author_display,
                handle = author_handle,
                note_id = note_id,
                ts = timestamp_attr,
                body = note_body,
                quotes = quotes_html,
                stats = stats_html,
                replies = replies_html,
            )
        }
        None => {
            // Standard layout: no thread context
            format!(
                r#"<article class="damus-card damus-note">
                    <header class="damus-note-header">
                       <a href="{base}/{npub}">
                         <img src="{pfp}" class="damus-note-avatar" alt="{author} profile picture" />
                       </a>
                       <div>
                         <a href="{base}/{npub}">
                           <div class="damus-note-author">{author}</div>
                           {handle}
                         </a>
                         <a href="{base}/{note_id}">
                           <time class="damus-note-time" data-timestamp="{ts}" datetime="{ts}" title="{ts}">{ts}</time>
                         </a>
                       </div>
                    </header>
                    <div class="damus-note-body">{body}</div>
                    {quotes}
                    {stats}
                </article>
                {replies}"#,
                base = base_url,
                pfp = pfp_attr,
                author = author_display,
                handle = author_handle,
                ts = timestamp_attr,
                body = note_body,
                quotes = quotes_html,
                stats = stats_html,
                replies = replies_html,
            )
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_article_content_html(
    profile: &Profile<'_>,
    timestamp_value: u64,
    article_title_html: &str,
    hero_image: Option<&str>,
    summary_html: Option<&str>,
    article_body_html: &str,
    topics: &[String],
    is_draft: bool,
    base_url: &str,
) -> String {
    let pfp_attr = pfp_url_attr(
        profile.record.as_ref().and_then(|r| r.record().profile()),
        base_url,
    );
    let timestamp_attr = timestamp_value.to_string();
    let author_display = author_display_html(profile.record.as_ref());
    let author_handle = author_handle_html(profile.record.as_ref());

    let hero_markup = hero_image
        .filter(|url| !url.is_empty())
        .map(|url| {
            let url_attr = html_escape::encode_double_quoted_attribute(url);
            format!(
                r#"<img src="{url}" class="damus-article-hero" alt="Article header image" />"#,
                url = url_attr
            )
        })
        .unwrap_or_default();

    let summary_markup = summary_html
        .map(|summary| format!(r#"<p class="damus-article-summary">{}</p>"#, summary))
        .unwrap_or_default();

    let mut topics_markup = String::new();
    if !topics.is_empty() {
        topics_markup.push_str(r#"<div class="damus-article-topics">"#);
        for topic in topics {
            if topic.is_empty() {
                continue;
            }
            let topic_text = html_escape::encode_text(topic);
            let _ = write!(
                topics_markup,
                r#"<span class="damus-article-topic">#{}</span>"#,
                topic_text
            );
        }
        topics_markup.push_str("</div>");
    }

    // Draft badge for unpublished articles (kind:30024)
    let draft_markup = if is_draft {
        r#"<span class="damus-article-draft">DRAFT</span>"#
    } else {
        ""
    };

    format!(
        r#"<article class="damus-card damus-note">
            <header class="damus-note-header">
               <img src="{pfp}" class="damus-note-avatar" alt="{author} profile picture" />
               <div>
                 <div class="damus-note-author">{author}</div>
                 {handle}
                 <time class="damus-note-time" data-timestamp="{ts}" datetime="{ts}" title="{ts}">{ts}</time>
               </div>
            </header>
            <h1 class="damus-article-title">{title}{draft}</h1>
            {hero}
            {summary}
            {topics}
            <div class="damus-note-body">{body}</div>
        </article>"#,
        pfp = pfp_attr,
        author = author_display,
        handle = author_handle,
        ts = timestamp_attr,
        title = article_title_html,
        draft = draft_markup,
        hero = hero_markup,
        summary = summary_markup,
        topics = topics_markup,
        body = article_body_html
    )
}

/// Builds HTML for a NIP-84 highlight (kind:9802).
fn build_highlight_content_html(
    profile: &Profile<'_>,
    base_url: &str,
    timestamp_value: u64,
    highlight_text_html: &str,
    context_html: Option<&str>,
    comment_html: Option<&str>,
    source_markup: &str,
) -> String {
    let author_display = author_display_html(profile.record.as_ref());
    let author_handle = author_handle_html(profile.record.as_ref());
    let pfp_attr = pfp_url_attr(
        profile.record.as_ref().and_then(|r| r.record().profile()),
        base_url,
    );
    let timestamp_attr = timestamp_value.to_string();

    let context_markup = context_html
        .filter(|ctx| !ctx.is_empty())
        .map(|ctx| format!(r#"<div class="damus-highlight-context">…{ctx}…</div>"#))
        .unwrap_or_default();

    let comment_markup = comment_html
        .filter(|c| !c.is_empty())
        .map(|c| format!(r#"<div class="damus-highlight-comment">{c}</div>"#))
        .unwrap_or_default();

    format!(
        r#"<article class="damus-card damus-highlight">
            <header class="damus-note-header">
               <img src="{pfp}" class="damus-note-avatar" alt="{author} profile picture" />
               <div>
                 <div class="damus-note-author">{author}</div>
                 {handle}
                 <time class="damus-note-time" data-timestamp="{ts}" datetime="{ts}" title="{ts}">{ts}</time>
               </div>
            </header>
            {comment}
            <blockquote class="damus-highlight-text">{highlight}</blockquote>
            {context}
            {source}
        </article>"#,
        pfp = pfp_attr,
        author = author_display,
        handle = author_handle,
        ts = timestamp_attr,
        comment = comment_markup,
        highlight = highlight_text_html,
        context = context_markup,
        source = source_markup
    )
}

/// Builds source attribution markup for a highlight.
fn build_highlight_source_markup(ndb: &Ndb, txn: &Transaction, meta: &HighlightMetadata) -> String {
    // Priority: article > note > URL

    // Case 1: Source is a nostr article (a tag)
    if let Some(addr) = &meta.source_article_addr {
        if let Some((note_key, title)) = lookup_article_by_addr(ndb, txn, addr) {
            let author_name = ndb.get_note_by_key(txn, note_key).ok().and_then(|note| {
                get_profile_display_name(
                    ndb.get_profile_by_pubkey(txn, note.pubkey()).ok().as_ref(),
                )
                .map(|s| s.to_owned())
            });

            return build_article_source_link(addr, title.as_deref(), author_name.as_deref());
        }
    }

    // Case 2: Source is a nostr note (e tag)
    if let Some(event_id) = &meta.source_event_id {
        return build_note_source_link(event_id);
    }

    // Case 3: Source is a web URL (r tag)
    if let Some(url) = &meta.source_url {
        return build_url_source_link(url);
    }

    String::new()
}

/// Builds source link for an article reference.
fn build_article_source_link(addr: &str, title: Option<&str>, author: Option<&str>) -> String {
    use nostr_sdk::prelude::{Coordinate, Kind};

    let parts: Vec<&str> = addr.splitn(3, ':').collect();
    if parts.len() < 3 {
        return String::new();
    }

    let Ok(kind) = parts[0].parse::<u16>() else {
        return String::new();
    };
    let Ok(pubkey) = PublicKey::from_hex(parts[1]) else {
        return String::new();
    };

    let coordinate = Coordinate::new(Kind::from(kind), pubkey).identifier(parts[2]);
    let Ok(naddr) = coordinate.to_bech32() else {
        return String::new();
    };

    let display_text = match (title, author) {
        (Some(t), Some(a)) => format!(
            "{} by {}",
            html_escape::encode_text(t),
            html_escape::encode_text(a)
        ),
        (Some(t), None) => html_escape::encode_text(t).into_owned(),
        (None, Some(a)) => format!("Article by {}", html_escape::encode_text(a)),
        (None, None) => abbrev_str(&naddr).to_string(),
    };

    let href_raw = format!("/{naddr}");
    let href = html_escape::encode_double_quoted_attribute(&href_raw);
    format!(
        r#"<div class="damus-highlight-source"><span class="damus-highlight-source-label">From article:</span> <a href="{href}">{display}</a></div>"#,
        href = href,
        display = display_text
    )
}

/// Builds source link for a note reference.
fn build_note_source_link(event_id: &[u8; 32]) -> String {
    use nostr_sdk::prelude::EventId;

    let Ok(id) = EventId::from_slice(event_id) else {
        return String::new();
    };
    let nevent = id.to_bech32().expect("infallible");

    let href_raw = format!("/{nevent}");
    let href = html_escape::encode_double_quoted_attribute(&href_raw);
    format!(
        r#"<div class="damus-highlight-source"><span class="damus-highlight-source-label">From note:</span> <a href="{href}">{abbrev}</a></div>"#,
        href = href,
        abbrev = abbrev_str(&nevent)
    )
}

/// Builds source link for a web URL.
fn build_url_source_link(url: &str) -> String {
    let domain = url
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split('/')
        .next()
        .unwrap_or(url);

    let href = html_escape::encode_double_quoted_attribute(url);
    let domain_html = html_escape::encode_text(domain);

    format!(
        r#"<div class="damus-highlight-source"><span class="damus-highlight-source-label">From:</span> <a href="{href}" target="_blank" rel="noopener noreferrer">{domain}</a></div>"#,
        href = href,
        domain = domain_html
    )
}

const LOCAL_TIME_SCRIPT: &str = r#"
        <script>
          (function() {
            'use strict';
            if (!('Intl' in window) || typeof Intl.DateTimeFormat !== 'function') {
              return;
            }
            var nodes = document.querySelectorAll('[data-timestamp]');
            var displayFormatter = new Intl.DateTimeFormat(undefined, {
              hour: 'numeric',
              minute: '2-digit',
              timeZoneName: 'short'
            });
            var titleFormatter = new Intl.DateTimeFormat(undefined, {
              year: 'numeric',
              month: 'short',
              day: 'numeric',
              hour: 'numeric',
              minute: '2-digit',
              second: '2-digit',
              timeZoneName: 'long'
            });
            var monthNames = [
              'Jan.',
              'Feb.',
              'Mar.',
              'Apr.',
              'May',
              'Jun.',
              'Jul.',
              'Aug.',
              'Sep.',
              'Oct.',
              'Nov.',
              'Dec.'
            ];
            Array.prototype.forEach.call(nodes, function(node) {
              var raw = node.getAttribute('data-timestamp');
              if (!raw) {
                return;
              }
              var timestamp = Number(raw);
              if (!isFinite(timestamp)) {
                return;
              }
              var date = new Date(timestamp * 1000);
              if (isNaN(date.getTime())) {
                return;
              }
              var shortText = displayFormatter.format(date);
              var month = monthNames[date.getMonth()] || '';
              var day = String(date.getDate());
              var formattedDate = month
                ? month + ' ' + day + ', ' + date.getFullYear()
                : day + ', ' + date.getFullYear();
              var combined = formattedDate + ' · ' + shortText;
              node.textContent = combined;
              node.setAttribute('title', titleFormatter.format(date));
              node.setAttribute('datetime', date.toISOString());
            });
          }());
        </script>
"#;

pub const DAMUS_PLATFORM_SCRIPT: &str = r#"
        <script>
          (function() {
            'use strict';
            var PLATFORM_MAP = {
              ios: {
                url: 'https://apps.apple.com/us/app/damus/id1628663131',
                target: '_blank',
                rel: 'noopener noreferrer'
              },
              android: {
                url: 'https://damus.io/android/',
                target: '_blank',
                rel: 'noopener noreferrer'
              },
              desktop: {
                url: 'https://damus.io/notedeck/',
                target: '_blank',
                rel: 'noopener noreferrer'
              }
            };

            var PLATFORM_LABELS = {
              ios: 'iOS',
              android: 'Android',
              desktop: 'Desktop'
            };

            function detectPlatform() {
              var ua = navigator.userAgent || '';
              var platform = navigator.platform || '';
              if (/android/i.test(ua)) {
                return 'android';
              }
              if (/iPad|iPhone|iPod/.test(ua) || (/Macintosh/.test(ua) && 'ontouchend' in document)) {
                return 'ios';
              }
              if (/Mac/.test(platform) || /Win/.test(platform) || /Linux/.test(platform)) {
                return 'desktop';
              }
              return null;
            }

            var platform = detectPlatform();
            var mapping = platform && PLATFORM_MAP[platform];
            var anchors = document.querySelectorAll('[data-damus-cta]');

            Array.prototype.forEach.call(anchors, function(anchor) {
              var fallbackUrl = anchor.getAttribute('data-default-url') || anchor.getAttribute('href') || '';
              var fallbackTarget = anchor.getAttribute('data-default-target') || anchor.getAttribute('target') || '';
              var selected = mapping || { url: fallbackUrl, target: fallbackTarget };

              if (selected.url) {
                anchor.setAttribute('href', selected.url);
              }

              if (selected.target) {
                anchor.setAttribute('target', selected.target);
              } else {
                anchor.removeAttribute('target');
              }

              if (mapping && mapping.rel) {
                anchor.setAttribute('rel', mapping.rel);
              } else if (!selected.target) {
                anchor.removeAttribute('rel');
              }

              if (platform && mapping) {
                anchor.setAttribute('data-damus-platform', platform);
                var label = PLATFORM_LABELS[platform] || platform;
                anchor.setAttribute('aria-label', 'Open in Damus (' + label + ')');
              }
            });
          }());
        </script>
"#;

fn pfp_url_attr(profile: Option<NdbProfile<'_>>, base_url: &str) -> String {
    let pfp_url_raw = profile
        .and_then(|profile| profile.picture())
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("{base_url}/img/no-profile.svg"));
    html_escape::encode_double_quoted_attribute(&pfp_url_raw).into_owned()
}

fn profile_not_found() -> Result<http::Response<http_body_util::Full<bytes::Bytes>>, http::Error> {
    let mut data = Vec::new();
    let _ = write!(data, "Profile not found :(");
    Response::builder()
        .header(header::CONTENT_TYPE, "text/html")
        .status(StatusCode::NOT_FOUND)
        .body(Full::new(Bytes::from(data)))
}

/// The text fields of a kind-0 profile, trimmed, with the fallbacks every
/// profile header uses when a field is missing or blank.
pub(crate) struct ProfileText<'a> {
    pub(crate) display_name: &'a str,
    pub(crate) username: &'a str,
    pub(crate) about: &'a str,
    pub(crate) picture: Option<&'a str>,
}

impl<'a> ProfileText<'a> {
    pub(crate) fn new(profile: Option<NdbProfile<'a>>) -> Self {
        let nonblank = |s: Option<&'a str>| s.map(str::trim).filter(|s| !s.is_empty());
        let username = nonblank(profile.and_then(|p| p.name())).unwrap_or("nostrich");
        ProfileText {
            display_name: nonblank(profile.and_then(|p| p.display_name())).unwrap_or(username),
            username,
            about: nonblank(profile.and_then(|p| p.about())).unwrap_or(""),
            picture: nonblank(profile.and_then(|p| p.picture())),
        }
    }
}

/// The relay entries of `pubkey`'s newest kind-10002 in nostrdb.
fn stored_relay_entries(ndb: &Ndb, txn: &Transaction, pubkey: &[u8; 32]) -> Vec<RelayEntry> {
    let mut relay_entries = Vec::new();
    let Ok(results) = ndb.query(
        txn,
        &[Filter::new()
            .authors([pubkey])
            .kinds([10002])
            .limit(10)
            .build()],
        10,
    ) else {
        return relay_entries;
    };
    let Some(relay_note) = results
        .iter()
        .map(|r| &r.note)
        .max_by_key(|n| n.created_at())
    else {
        return relay_entries;
    };
    for tag in relay_note.tags() {
        let mut iter = tag.into_iter();
        let Some(tag_kind) = iter.next().and_then(|item| item.variant().str()) else {
            continue;
        };
        if tag_kind != "r" {
            continue;
        }
        let Some(url) = iter.next().and_then(|item| item.variant().str()) else {
            continue;
        };
        let marker = iter.next().and_then(|item| item.variant().str());
        merge_relay_entry(&mut relay_entries, url, marker);
    }
    relay_entries
}

/// The profile header card shared by profile and index pages: picture,
/// names, about, npub/nip05/website/lud16 rows and the relay list.
/// A kind-0 `about` as HTML: escaped text with line breaks, and each
/// `nostr:` mention linked the way note content links it (profiles as
/// `@name`, anything else as its abbreviated bech32). nostrdb only parses
/// note content into blocks, so this scans for the `nostr:` prefix itself.
/// Text that merely looks like a mention but doesn't decode stays text.
fn about_html(ndb: &Ndb, txn: &Transaction, about: &str) -> String {
    fn push_text(out: &mut String, text: &str) {
        out.push_str(&html_escape::encode_text(text).replace('\n', "<br/>"));
    }

    const PREFIX: &str = "nostr:";
    let mut out = String::new();
    let mut rest = about;
    while let Some(at) = rest.find(PREFIX) {
        push_text(&mut out, &rest[..at]);
        let tail = &rest[at + PREFIX.len()..];
        let len = tail
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(tail.len());
        let bech32 = &tail[..len];
        match mention_link_html(ndb, txn, bech32) {
            Some(link) => {
                out.push_str(&link);
                rest = &tail[len..];
            }
            None => {
                push_text(&mut out, PREFIX);
                rest = tail;
            }
        }
    }
    push_text(&mut out, rest);
    out
}

/// A site-relative link for one bech32 mention, or `None` if it doesn't
/// decode. A profile is a chip: their avatar and display name from nostrdb
/// (else the bundled avatar and abbreviated bech32). Anything else is a
/// plain link with its abbreviated bech32.
fn mention_link_html(ndb: &Ndb, txn: &Transaction, bech32: &str) -> Option<String> {
    let pubkey = match Nip19::from_bech32(bech32).ok()? {
        Nip19::Pubkey(pk) => pk.to_bytes(),
        Nip19::Profile(profile) => profile.public_key.to_bytes(),
        Nip19::Secret(_) => return None,
        _ => {
            return Some(format!(
                r#"<a href="/{bech32}">{}</a>"#,
                html_escape::encode_text(&abbrev_str(bech32))
            ))
        }
    };
    Some(profile_chip_html(ndb, txn, &pubkey, bech32, ""))
}

/// A profile mention as a chip linking to `{link_base}/{bech32}`: the
/// person's avatar and display name from nostrdb, else the bundled avatar
/// and the abbreviated bech32. Used for mentions in notes and in bios.
fn profile_chip_html(
    ndb: &Ndb,
    txn: &Transaction,
    pubkey: &[u8; 32],
    bech32: &str,
    link_base: &str,
) -> String {
    let record = ndb.get_profile_by_pubkey(txn, pubkey).ok();
    let name = get_profile_display_name(record.as_ref())
        .map(str::to_string)
        .unwrap_or_else(|| abbrev_str(bech32));
    let default_picture = format!("{link_base}/assets/default_pfp.jpg");
    let picture = record
        .as_ref()
        .and_then(|r| r.record().profile())
        .and_then(|p| p.picture())
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .unwrap_or(&default_picture);
    format!(
        r#"<a class="damus-mention-chip" href="{href}"><img src="{picture}" alt="" width="20" height="20" /><span>{name}</span></a>"#,
        href = html_escape::encode_double_quoted_attribute(&format!("{link_base}/{bech32}")),
        picture = html_escape::encode_double_quoted_attribute(picture),
        name = html_escape::encode_text(&name),
    )
}

fn build_profile_card_html(
    ndb: &Ndb,
    txn: &Transaction,
    profile: Option<NdbProfile<'_>>,
    pubkey: &[u8; 32],
) -> String {
    let text = ProfileText::new(profile);
    let display_name_html = html_escape::encode_text(text.display_name).into_owned();
    let username_html = html_escape::encode_text(text.username).into_owned();
    let pfp_attr = html_escape::encode_double_quoted_attribute(
        text.picture
            .unwrap_or("https://damus.io/img/no-profile.svg"),
    )
    .into_owned();

    let mut meta_rows = String::new();

    let npub = PublicKey::from_slice(pubkey)
        .ok()
        .and_then(|pk| pk.to_bech32().ok())
        .unwrap_or_default();
    let npub_href = format!("nostr:{npub}");
    let npub_href_attr = html_escape::encode_double_quoted_attribute(&npub_href).into_owned();
    let _ = write!(
        meta_rows,
        r#"<div class="damus-profile-meta-row damus-profile-meta-row--npub"><span class="damus-meta-icon" aria-hidden="true">{icon}</span><a href="{href}">{value}</a><span class="damus-sr-only">npub</span></div>"#,
        icon = ICON_KEY_CIRCLE,
        href = npub_href_attr,
        value = npub
    );

    if let Some(nip05) = profile
        .and_then(|profile| profile.nip05())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let nip05_html = html_escape::encode_text(nip05).into_owned();
        let _ = write!(
            meta_rows,
            r#"<div class="damus-profile-meta-row damus-profile-meta-row--nip05"><span class="damus-meta-icon" aria-hidden="true">{icon}</span><span>{value}</span><span class="damus-sr-only">nip05</span></div>"#,
            icon = ICON_CONTACT_CIRCLE,
            value = nip05_html
        );
    }

    if let Some(website) = profile
        .and_then(|profile| profile.website())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let href = website_href(website);
        let href_attr = html_escape::encode_double_quoted_attribute(&href).into_owned();
        let text_html = html_escape::encode_text(website).into_owned();
        let _ = write!(
            meta_rows,
            r#"<div class="damus-profile-meta-row damus-profile-meta-row--website"><span class="damus-meta-icon" aria-hidden="true">{icon}</span><a href="{href}" target="_blank" rel="noopener noreferrer">{value}</a><span class="damus-sr-only">website</span></div>"#,
            icon = ICON_LINK_CIRCLE,
            href = href_attr,
            value = text_html
        );
    }

    if let Some(lud16) = profile
        .and_then(|profile| profile.lud16())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let lud16_html = html_escape::encode_text(lud16).into_owned();
        let _ = write!(
            meta_rows,
            r#"<div class="damus-profile-meta-row damus-profile-meta-row--lnurl"><span class="damus-meta-icon" aria-hidden="true">{icon}</span><span>{value}</span><span class="damus-sr-only">lnurl</span></div>"#,
            icon = ICON_BITCOIN,
            value = lud16_html
        );
    }

    let profile_meta_html = format!(r#"<div class="damus-profile-meta">{meta_rows}</div>"#);

    let relay_entries = stored_relay_entries(ndb, txn, pubkey);
    let relay_section_html = if relay_entries.is_empty() {
        String::from(r#"<div class="damus-relays muted">No relay list published yet.</div>"#)
    } else {
        let relay_count = relay_entries.len();
        let relay_count_label = format!("Relays ({relay_count})");
        let relay_count_html = html_escape::encode_text(&relay_count_label).into_owned();

        let mut list_markup = String::new();
        for entry in &relay_entries {
            let url_text = html_escape::encode_text(&entry.url).into_owned();
            let role_text = match (entry.read, entry.write) {
                (true, true) => "read & write",
                (true, false) => "read",
                (false, true) => "write",
                _ => "unspecified",
            };
            let role_html = html_escape::encode_text(role_text).into_owned();
            let _ = write!(
                list_markup,
                r#"<li>{url}<span class="damus-relay-role"> – {role}</span></li>"#,
                url = url_text,
                role = role_html
            );
        }

        format!(
            r#"<details class="damus-relays">
                <summary>{count}</summary>
                <ul class="damus-relay-list">
                    {items}
                </ul>
            </details>"#,
            count = relay_count_html,
            items = list_markup
        )
    };

    let about_html = if text.about.is_empty() {
        String::new()
    } else {
        let about_text = about_html(ndb, txn, text.about);
        format!(r#"<p class="damus-profile-about">{}</p>"#, about_text)
    };

    format!(
        r#"<article class="damus-card damus-profile-card">
              <header class="damus-profile-header">
                <img src="{pfp}" alt="{display} profile picture" class="damus-note-avatar" />
                <div class="damus-profile-names">
                  <div class="damus-note-author">{display}</div>
                  <div class="damus-profile-handle">@{username}</div>
                </div>
              </header>
              {about}
              {meta}
              {relays}
            </article>"#,
        pfp = pfp_attr,
        display = display_name_html,
        username = username_html,
        about = about_html,
        meta = profile_meta_html,
        relays = relay_section_html,
    )
}

/// The `<head>` tags shared by profile and index pages, from already
/// escaped values.
struct ProfileHead<'a> {
    page_title: &'a str,
    description: &'a str,
    canonical_url: &'a str,
    og_type: &'a str,
    og_image: &'a str,
    og_image_alt: &'a str,
    /// A ready-made `feed_link_tag`, or empty.
    feed_link: &'a str,
    /// Ask search engines not to index the page (see `Config::noindex`).
    noindex: bool,
    /// `og:site_name`: "Damus" on the gateway, the owner in personal mode.
    site_name: &'a str,
    /// The `theme-color` browsers tint their UI with.
    theme_color: &'a str,
}

/// The robots `<meta>` for a page that shouldn't be indexed, or empty.
fn robots_meta(noindex: bool) -> &'static str {
    if noindex {
        r#"<meta name="robots" content="noindex" />"#
    } else {
        ""
    }
}

/// A whole profile-style HTML page around `body`. Every field of `head` is
/// raw text; this escapes them.
fn profile_style_page(head: &ProfileHead<'_>, body: &str) -> String {
    let page_title = html_escape::encode_text(head.page_title);
    let title_attr = html_escape::encode_double_quoted_attribute(head.page_title);
    let description = html_escape::encode_double_quoted_attribute(head.description);
    let canonical_url = html_escape::encode_double_quoted_attribute(head.canonical_url);
    let og_type = html_escape::encode_double_quoted_attribute(head.og_type);
    let og_image = html_escape::encode_double_quoted_attribute(head.og_image);
    let og_image_alt = html_escape::encode_double_quoted_attribute(head.og_image_alt);
    let feed_link = head.feed_link;
    let robots = robots_meta(head.noindex);
    let site_name = html_escape::encode_double_quoted_attribute(head.site_name);
    let theme_color = html_escape::encode_double_quoted_attribute(head.theme_color);
    format!(
        "<!DOCTYPE html>\n\
<html lang=\"en\">\n  <head>\n    <meta charset=\"UTF-8\" />\n    <title>{page_title}</title>\n    <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\" />\n    <meta name=\"description\" content=\"{description}\" />\n    {robots}\n    <link rel=\"canonical\" href=\"{canonical_url}\" />\n    {feed_link}\n    <link rel=\"preload\" href=\"/fonts/PoetsenOne-Regular.ttf\" as=\"font\" type=\"font/ttf\" crossorigin />\n    <link rel=\"stylesheet\" href=\"/damus.css?v=23\" type=\"text/css\" />\n    <meta property=\"og:title\" content=\"{title_attr}\" />\n    <meta property=\"og:description\" content=\"{description}\" />\n    <meta property=\"og:type\" content=\"{og_type}\" />\n    <meta property=\"og:url\" content=\"{canonical_url}\" />\n    <meta property=\"og:image\" content=\"{og_image}\" />\n    <meta property=\"og:image:alt\" content=\"{og_image_alt}\" />\n    <meta property=\"og:image:height\" content=\"600\" />\n    <meta property=\"og:image:width\" content=\"1200\" />\n    <meta property=\"og:image:type\" content=\"image/png\" />\n    <meta property=\"og:site_name\" content=\"{site_name}\" />\n    <meta name=\"twitter:card\" content=\"summary_large_image\" />\n    <meta name=\"twitter:title\" content=\"{title_attr}\" />\n    <meta name=\"twitter:description\" content=\"{description}\" />\n    <meta name=\"twitter:image\" content=\"{og_image}\" />\n    <meta name=\"theme-color\" content=\"{theme_color}\" />\n  </head>\n  {body}\n</html>\n",
    )
}

/// The profile's canonical URL: the index page of an indexed user, else the
/// relay-less npub.
fn profile_canonical_url(app: &Notecrumbs, pubkey: &[u8; 32]) -> String {
    if let Some(user) = app.config.user_by_pubkey(pubkey) {
        return app.config.index_url(user);
    }
    let npub = PublicKey::from_slice(pubkey)
        .ok()
        .and_then(|pk| pk.to_bech32().ok())
        .unwrap_or_default();
    format!("{}/{npub}", app.config.base_url)
}

pub fn serve_profile_html(
    app: &Notecrumbs,
    nip: &Nip19,
    profile_rd: Option<&ProfileRenderData>,
) -> Result<Response<Full<Bytes>>, Error> {
    let profile_key = match profile_rd {
        None | Some(ProfileRenderData::Missing(_)) => {
            return Ok(profile_not_found()?);
        }

        Some(ProfileRenderData::Profile(profile_key)) => *profile_key,
    };

    let txn = Transaction::new(&app.ndb)?;

    let profile_rec = match app.ndb.get_profile_by_key(&txn, profile_key) {
        Ok(profile_rec) => profile_rec,
        Err(_) => {
            return Ok(profile_not_found()?);
        }
    };

    let profile_record = profile_rec.record();
    let profile_data = profile_record.profile();
    let profile_note_key = NoteKey::new(profile_record.note_key());

    let Ok(profile_note) = app.ndb.get_note_by_key(&txn, profile_note_key) else {
        return Ok(profile_not_found()?);
    };
    let pubkey = profile_note.pubkey();
    let base_url = app.config.base_url.clone();

    let card_html = build_profile_card_html(&app.ndb, &txn, profile_data, pubkey);

    let mut recent_notes_html = String::new();

    let notes_filter = Filter::new()
        .authors([pubkey])
        .kinds([1])
        .limit(PROFILE_FEED_RECENT_LIMIT as u64)
        .build();

    match app
        .ndb
        .query(&txn, &[notes_filter], PROFILE_FEED_RECENT_LIMIT as i32)
    {
        Ok(mut note_results) => {
            if note_results.is_empty() {
                recent_notes_html.push_str(
                    r#"<section class="damus-feed"><div class="damus-feed-empty">No recent notes yet.</div></section>"#,
                );
            } else {
                note_results.sort_by_key(|result| result.note.created_at());
                note_results.reverse();
                recent_notes_html.push_str(r#"<section class="damus-feed">"#);
                for result in note_results.into_iter().take(PROFILE_FEED_RECENT_LIMIT) {
                    let note_html = build_feed_item_html(app, &txn, &result.note, &base_url);
                    recent_notes_html.push_str(&note_html);
                }
                recent_notes_html.push_str("</section>");
            }
        }
        Err(err) => {
            warn!("failed to query recent notes: {err}");
        }
    }

    let text = ProfileText::new(profile_data);
    let bech32 = nip.to_bech32().unwrap_or_default();
    let canonical_url = profile_canonical_url(app, pubkey);
    let og_image = text
        .picture
        .map(str::to_string)
        .unwrap_or_else(|| format!("{base_url}/{bech32}.png"));
    let og_description = if text.about.is_empty() {
        format!("{} on nostr", text.display_name)
    } else {
        text.about.to_string()
    };
    let og_image_alt = format!("{}: {}", text.display_name, og_description);
    let feed_link = app
        .config
        .user_by_pubkey(pubkey)
        .map(|user| feed_link_tag(app, user, text.display_name))
        .unwrap_or_default();

    let main_content_html = format!("{card_html}\n            {recent_notes_html}");
    let owner = OwnerSite::lookup(app, &txn);
    let chrome = match &owner {
        Some(owner) => {
            // The router sends the owner's own npub to `/`; this is the
            // profile of someone else seen on the site.
            let label = if &owner.user.pubkey == pubkey {
                "Profile"
            } else {
                text.display_name
            };
            PageChrome {
                page_title: owner.page_title(Some(label)),
                site_name: owner.site_title(),
                theme_color: PERSONAL_THEME_COLOR,
                body: render_personal_body(
                    app,
                    owner,
                    "nc-profile",
                    &main_content_html,
                    LOCAL_TIME_SCRIPT,
                ),
            }
        }
        None => {
            let scripts = format!("{LOCAL_TIME_SCRIPT}{DAMUS_PLATFORM_SCRIPT}");
            let cta_url = format!("nostr:{bech32}");
            PageChrome {
                page_title: format!("{} on nostr", text.display_name),
                site_name: GATEWAY_SITE_NAME.to_string(),
                theme_color: GATEWAY_THEME_COLOR,
                body: render_shell_body(
                    &base_url,
                    false,
                    &cta_url,
                    false,
                    &main_content_html,
                    &scripts,
                ),
            }
        }
    };

    let page = profile_style_page(
        &ProfileHead {
            page_title: &chrome.page_title,
            description: &og_description,
            canonical_url: &canonical_url,
            og_type: "profile",
            og_image: &og_image,
            og_image_alt: &og_image_alt,
            feed_link: &feed_link,
            noindex: app.config.noindex(pubkey),
            site_name: &chrome.site_name,
            theme_color: chrome.theme_color,
        },
        &chrome.body,
    );

    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "text/html")
        .status(StatusCode::OK)
        .body(Full::new(Bytes::from(page)))?)
}

/// One kind-30023 article as an index row: title, summary and hero image,
/// linking to its canonical URL.
fn build_index_article_html(app: &Notecrumbs, note: &Note) -> String {
    let meta = extract_article_metadata(note);
    let href =
        html_escape::encode_double_quoted_attribute(&canonical_url(&app.config, note)).into_owned();
    let title = meta.title.as_deref().unwrap_or("Untitled article");
    let title_html = html_escape::encode_text(title);
    let published = meta.published_at.unwrap_or_else(|| note.created_at());
    let time_html = html_escape::encode_text(&format_relative_time(published)).into_owned();
    let image_html = meta
        .image
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(|url| {
            format!(
                r#"<a href="{href}"><img src="{src}" class="damus-article-hero" alt="" loading="lazy" /></a>"#,
                src = html_escape::encode_double_quoted_attribute(url),
            )
        })
        .unwrap_or_default();
    let summary_html = meta
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            format!(
                r#"<p class="damus-article-summary">{}</p>"#,
                html_escape::encode_text(s)
            )
        })
        .unwrap_or_default();

    format!(
        r#"<article class="damus-feed-item damus-index-article">
          <div class="damus-feed-main">
            <div class="damus-feed-meta">
              <span class="damus-feed-handle">Article</span>
              <span class="damus-feed-dot">·</span>
              <a href="{href}" class="damus-feed-time">{time}</a>
            </div>
            <h2 class="damus-index-article-title"><a href="{href}">{title}</a></h2>
            {summary}
            {image}
          </div>
        </article>"#,
        href = href,
        time = time_html,
        title = title_html,
        summary = summary_html,
        image = image_html,
    )
}

/// An indexed user's index page: their profile card, then one page of their
/// top-level notes and articles (see `index_page`), newest first, with an
/// "Older" link when more remain. `before` is the `?before=` bound, if any.
pub fn serve_index_html(
    app: &Notecrumbs,
    user: &IndexedUser,
    before: Option<u64>,
) -> Result<Response<Full<Bytes>>, Error> {
    let base_url = app.config.base_url.clone();
    let index_url = app.config.index_url(user);
    let txn = Transaction::new(&app.ndb)?;

    let profile_rec = app.ndb.get_profile_by_pubkey(&txn, &user.pubkey).ok();
    let profile = profile_rec.as_ref().and_then(|r| r.record().profile());
    let text = ProfileText::new(profile);

    // Personal mode's index is the owner's blog front page.
    let owner = OwnerSite::lookup(app, &txn).filter(|owner| owner.user.pubkey == user.pubkey);
    let header_html = match &owner {
        Some(owner) => build_owner_masthead_html(app, &txn, owner),
        None => build_profile_card_html(&app.ndb, &txn, profile, &user.pubkey),
    };

    let page = index_page::index_page(&app.ndb, &txn, &user.pubkey, before);
    let mut feed_html = String::new();
    if owner.is_some() {
        feed_html = build_journal_html(app, &txn, &page.posts, &base_url);
    } else {
        for note in &page.posts {
            feed_html.push_str(&build_index_row_html(app, &txn, note, &base_url));
        }
    }
    if feed_html.is_empty() {
        feed_html.push_str(r#"<div class="damus-feed-empty">No posts yet.</div>"#);
    }
    let older_html = page
        .older
        .map(|older| {
            format!(
                r#"<nav class="damus-index-pager"><a href="{href}" rel="next">Older posts</a></nav>"#,
                href = html_escape::encode_double_quoted_attribute(&format!(
                    "{index_url}?before={older}"
                )),
            )
        })
        .unwrap_or_default();

    // Older pages are their own canonical URL; page one is the bare index.
    let canonical_url = match before {
        Some(before) => format!("{index_url}?before={before}"),
        None => index_url.clone(),
    };
    let npub = PublicKey::from_slice(&user.pubkey)
        .ok()
        .and_then(|pk| pk.to_bech32().ok())
        .unwrap_or_default();
    let og_image = text
        .picture
        .map(str::to_string)
        .unwrap_or_else(|| format!("{base_url}/{npub}.png"));
    let description = if text.about.is_empty() {
        format!("{} on nostr", text.display_name)
    } else {
        text.about.to_string()
    };

    // The owner's journal sits under a `~/notes` label, like the sections
    // of a personal homepage.
    let center = if owner.is_some() {
        format!(
            r#"{header_html}
        <div class="nc-posts">
          <p class="nc-label">notes</p>
          <section class="damus-feed nc-journal">{feed_html}</section>
          {older_html}
        </div>"#
        )
    } else {
        format!(
            r#"{header_html}
        <section class="damus-feed">{feed_html}</section>
        {older_html}"#
        )
    };
    let chrome = match &owner {
        Some(owner) => PageChrome {
            page_title: owner.page_title(None),
            site_name: owner.site_title(),
            theme_color: PERSONAL_THEME_COLOR,
            body: render_personal_body(app, owner, "nc-index", &center, LOCAL_TIME_SCRIPT),
        },
        None => {
            let scripts = format!("{LOCAL_TIME_SCRIPT}{DAMUS_PLATFORM_SCRIPT}");
            let cta_url = format!("nostr:{npub}");
            let active_home = user.name.is_none();
            PageChrome {
                page_title: text.display_name.to_string(),
                site_name: GATEWAY_SITE_NAME.to_string(),
                theme_color: GATEWAY_THEME_COLOR,
                body: render_shell_body(&base_url, active_home, &cta_url, false, &center, &scripts),
            }
        }
    };

    let html = profile_style_page(
        &ProfileHead {
            page_title: &chrome.page_title,
            description: &description,
            canonical_url: &canonical_url,
            og_type: "profile",
            og_image: &og_image,
            og_image_alt: text.display_name,
            feed_link: &feed_link_tag(app, user, text.display_name),
            noindex: false,
            site_name: &chrome.site_name,
            theme_color: chrome.theme_color,
        },
        &chrome.body,
    );

    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "text/html")
        .status(StatusCode::OK)
        .body(Full::new(Bytes::from(html)))?)
}

/// `og:site_name` and `theme-color` of gateway pages.
const GATEWAY_SITE_NAME: &str = "Damus";
const GATEWAY_THEME_COLOR: &str = "#bd66ff";
/// `theme-color` of personal pages: the graphite page background.
const PERSONAL_THEME_COLOR: &str = "#101114";

const ICON_FEED: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"><path d="M5 11a8 8 0 0 1 8 8M5 4a15 15 0 0 1 15 15"/><circle cx="6" cy="18" r="1.5" fill="currentColor" stroke="none"/></svg>"#;
const ICON_GLOBE: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"><circle cx="12" cy="12" r="9"/><path d="M3 12h18M12 3a14 14 0 0 1 0 18M12 3a14 14 0 0 0 0 18"/></svg>"#;

/// The domain of a NIP-05 identifier (`name@domain`, `_@domain`, or a bare
/// `domain`), if it is a plain hostname: ASCII letters, digits, `-` and
/// `.`, with at least one dot and no empty label. Anything else (ports,
/// paths, userinfo, IDN) is `None`, so it never becomes a link.
fn nip05_domain(nip05: &str) -> Option<&str> {
    let nip05 = nip05.trim();
    let domain = nip05.rsplit_once('@').map_or(nip05, |(_, domain)| domain);
    let valid = domain.len() <= 253
        && domain.contains('.')
        && domain.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        });
    valid.then_some(domain)
}

/// The owner's own site, linked from the personal top bar and footer.
struct HomeLink {
    href: String,
    label: String,
}

/// The personal-mode owner as the site's identity: who the top bar, titles
/// and `og:site_name` speak for. Borrows the owner's kind 0 straight from
/// nostrdb for the life of the request's transaction.
struct OwnerSite<'a> {
    user: &'a IndexedUser,
    /// `None` until the owner's kind 0 has synced.
    profile: Option<NdbProfile<'a>>,
    text: ProfileText<'a>,
    npub: String,
}

impl<'a> OwnerSite<'a> {
    fn new(user: &'a IndexedUser, profile: Option<NdbProfile<'a>>) -> Self {
        let npub = PublicKey::from_slice(&user.pubkey)
            .ok()
            .and_then(|pk| pk.to_bech32().ok())
            .unwrap_or_default();
        OwnerSite {
            user,
            profile,
            text: ProfileText::new(profile),
            npub,
        }
    }

    /// The owner of a personal-mode site, with their profile if nostrdb has
    /// it. `None` in gateway mode.
    fn lookup(app: &'a Notecrumbs, txn: &'a Transaction) -> Option<Self> {
        let user = app.config.owner()?;
        let profile = app
            .ndb
            .get_profile_by_pubkey(txn, &user.pubkey)
            .ok()
            .and_then(|rec| rec.record().profile());
        Some(OwnerSite::new(user, profile))
    }

    /// Where the owner lives on the web, for the top bar's way back: their
    /// NIP-05 domain (`jb55@jb55.com` gives `https://jb55.com/`), else
    /// their kind-0 website. Both are the owner's own claim; personal mode
    /// never fetches, so neither is verified.
    fn home_link(&self) -> Option<HomeLink> {
        let profile = self.profile?;
        if let Some(domain) = profile.nip05().and_then(nip05_domain) {
            return Some(HomeLink {
                href: format!("https://{domain}/"),
                label: domain.to_string(),
            });
        }
        let website = profile.website().map(str::trim).filter(|w| !w.is_empty())?;
        let label = website
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .trim_end_matches('/');
        (!label.is_empty()).then(|| HomeLink {
            href: website_href(website),
            label: label.to_string(),
        })
    }

    /// The site's name: the owner's display name, or their abbreviated npub
    /// until their profile syncs (never the "nostrich" placeholder).
    fn site_name(&self) -> std::borrow::Cow<'a, str> {
        if self.profile.is_some() {
            return self.text.display_name.into();
        }
        // An npub is ASCII, so byte slicing is safe.
        let npub = &self.npub;
        if npub.len() > 14 {
            format!("{}…{}", &npub[..10], &npub[npub.len() - 4..]).into()
        } else {
            npub.clone().into()
        }
    }

    /// [`Self::site_name`] as HTML, closed with the theme's red full stop
    /// ("jb55.") unless it already ends in punctuation.
    fn site_name_html(&self) -> String {
        let name = self.site_name();
        let dot = if name.chars().last().is_some_and(char::is_alphanumeric) {
            r#"<span class="nc-dot">.</span>"#
        } else {
            ""
        };
        format!("{}{dot}", html_escape::encode_text(&name))
    }

    /// The site's title, "jb55's nostr notes": the `<title>` of the index,
    /// `og:site_name`, and the tail of every other page title. The top bar
    /// and masthead show [`Self::site_name`], the person.
    fn site_title(&self) -> String {
        site_title(&self.site_name())
    }

    /// A page title: `page · site title`, or just the site title for the
    /// index.
    fn page_title(&self, page: Option<&str>) -> String {
        let site = self.site_title();
        match page.map(str::trim).filter(|page| !page.is_empty()) {
            Some(page) => format!("{page} · {site}"),
            None => site,
        }
    }

    /// The owner's avatar URL, or the bundled default.
    fn avatar_url(&self, base_url: &str) -> String {
        self.text
            .picture
            .map(str::to_string)
            .unwrap_or_else(|| format!("{base_url}/assets/default_pfp.jpg"))
    }

    /// The owner's kind-0 banner URL, if set.
    fn banner(&self) -> Option<&'a str> {
        self.profile
            .and_then(|p| p.banner())
            .map(str::trim)
            .filter(|url| !url.is_empty())
    }
}

/// What a page wears around its content: its title, `og:site_name`,
/// `theme-color` and the whole `<body>`.
struct PageChrome {
    page_title: String,
    site_name: String,
    theme_color: &'static str,
    body: String,
}

/// The `href` for a kind-0 `website`, which is often given without a scheme.
fn website_href(website: &str) -> String {
    if website.starts_with("http://") || website.starts_with("https://") {
        website.to_owned()
    } else {
        format!("https://{website}")
    }
}

/// Wraps center content in the personal-mode shell: a sticky top bar with
/// the owner's avatar and name (linking home, where their profile and posts
/// are) and their Atom feed, one centred column, and a footer. `page_class`
/// goes on `<body>` for page-specific styling.
fn render_personal_body(
    app: &Notecrumbs,
    owner: &OwnerSite<'_>,
    page_class: &str,
    center: &str,
    scripts: &str,
) -> String {
    let base_url = &app.config.base_url;
    let attr = |s: &str| html_escape::encode_double_quoted_attribute(s).into_owned();
    let home = attr(&app.config.index_url(owner.user));
    let feed = attr(&app.config.feed_url(owner.user));
    let avatar = attr(&owner.avatar_url(base_url));
    let name = owner.site_name_html();
    // A way back to the owner's own site (NIP-05 domain, else website): the
    // first action in the top bar, and a footer link.
    let home_link = owner.home_link();
    let home_site = home_link.as_ref().map(|link| {
        format!(
            r#"href="{}" rel="me" aria-label="{}""#,
            attr(&link.href),
            attr(&link.label)
        )
    });
    let home_label = home_link
        .as_ref()
        .map(|link| html_escape::encode_text(&link.label).into_owned())
        .unwrap_or_default();
    let home_nav = home_site
        .as_deref()
        .map(|link| {
            format!(
                r#"<a class="nc-nav-link nc-nav-home" {link}><span class="nc-nav-icon" aria-hidden="true">{ICON_GLOBE}</span><span class="nc-nav-label">{home_label}</span></a>"#
            )
        })
        .unwrap_or_default();
    let home_footer = home_site
        .as_deref()
        .map(|link| {
            format!(
                r#"<a {link}>{home_label}</a>
        <span aria-hidden="true">·</span>
        "#
            )
        })
        .unwrap_or_default();
    format!(
        r#"<body class="damus-shell-body nc-personal {page_class}">
    <header class="nc-topbar">
      <div class="nc-topbar-inner">
        <a class="nc-brand" href="{home}">
          <img class="nc-brand-avatar" src="{avatar}" alt="" width="30" height="30" />
          <span class="nc-brand-name">{name}</span>
        </a>
        <nav class="nc-nav" aria-label="Primary">
          {home_nav}<a class="nc-nav-link" href="{feed}"><span class="nc-nav-icon" aria-hidden="true">{feed_icon}</span><span class="nc-nav-label">Feed</span></a>
        </nav>
      </div>
    </header>
    <main class="nc-main">
{center}
    </main>
    <footer class="nc-footer">
      <a class="nc-footer-sig" href="{home}">
        <img class="nc-footer-avatar" src="{avatar}" alt="" width="28" height="28" />
        <span class="nc-footer-name">{name}</span>
      </a>
      <div class="nc-footer-links">
        {home_footer}<a href="{feed}">Atom feed</a>
        <span aria-hidden="true">·</span>
        <a href="https://github.com/damus-io/notecrumbs" target="_blank" rel="noopener noreferrer">Rendered by notecrumbs</a>
      </div>
    </footer>
{scripts}
  </body>"#,
        feed_icon = ICON_FEED,
    )
}

/// The top of the personal index: the owner's avatar, name, handle, website,
/// NIP-05 and about, then subscribe/follow buttons, over their banner faded
/// into the background, in place of the gateway's full profile card.
fn build_owner_masthead_html(app: &Notecrumbs, txn: &Transaction, owner: &OwnerSite<'_>) -> String {
    let attr = |s: &str| html_escape::encode_double_quoted_attribute(s).into_owned();
    fn nonblank(s: Option<&str>) -> Option<&str> {
        s.map(str::trim).filter(|s| !s.is_empty())
    }
    let profile = owner.profile;

    let banner_html = match owner.banner() {
        Some(banner) => format!(
            r#"<div class="nc-masthead-banner" aria-hidden="true"><img src="{}" alt="" /></div>"#,
            attr(banner)
        ),
        None => r#"<div class="nc-masthead-banner" aria-hidden="true"></div>"#.to_string(),
    };

    let mut meta = Vec::new();
    if profile.is_some() {
        meta.push(format!(
            r#"<span class="nc-masthead-handle">@{}</span>"#,
            html_escape::encode_text(owner.text.username)
        ));
    }
    if let Some(website) = nonblank(profile.and_then(|p| p.website())) {
        let shown = website
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .trim_end_matches('/');
        meta.push(format!(
            r#"<a href="{}" rel="me noopener noreferrer" target="_blank">{}</a>"#,
            attr(&website_href(website)),
            html_escape::encode_text(shown)
        ));
    }
    if let Some(nip05) = nonblank(profile.and_then(|p| p.nip05())) {
        // `_@domain` is the domain's own identity; show just the domain.
        let shown = html_escape::encode_text(nip05.strip_prefix("_@").unwrap_or(nip05));
        // A NIP-05 whose domain is a plain hostname links to that domain.
        meta.push(match nip05_domain(nip05) {
            Some(domain) => format!(
                r#"<a class="nc-masthead-nip05" href="{}" rel="me noopener noreferrer" target="_blank">{shown}</a>"#,
                attr(&format!("https://{domain}/"))
            ),
            None => format!(r#"<span class="nc-masthead-nip05">{shown}</span>"#),
        });
    }
    let meta_html = if meta.is_empty() {
        String::new()
    } else {
        format!(
            r#"<div class="nc-masthead-meta">{}</div>"#,
            meta.join(r#"<span class="nc-masthead-dot" aria-hidden="true">·</span>"#)
        )
    };

    let about_block = if owner.text.about.is_empty() {
        String::new()
    } else {
        format!(
            r#"<p class="nc-masthead-about">{}</p>"#,
            about_html(&app.ndb, txn, owner.text.about)
        )
    };

    format!(
        r#"<header class="nc-masthead">
          {banner_html}
          <div class="nc-masthead-body">
            <img class="nc-masthead-avatar" src="{avatar}" alt="" width="112" height="112" />
            <h1 class="nc-masthead-name">{name}</h1>
            {meta_html}
            {about_block}
            <nav class="nc-masthead-actions" aria-label="Follow">
              <a class="nc-button" href="{feed}"><span class="nc-button-icon" aria-hidden="true">{feed_icon}</span>Subscribe</a>
              <a class="nc-button nc-button-ghost" href="{nostr}">Follow on nostr</a>
            </nav>
          </div>
        </header>"#,
        avatar = attr(&owner.avatar_url(&app.config.base_url)),
        feed = attr(&app.config.feed_url(owner.user)),
        feed_icon = ICON_FEED,
        nostr = attr(&format!("nostr:{}", owner.npub)),
        name = owner.site_name_html(),
    )
}

/// One index row: an article card for a kind-30023 post, else a feed row.
fn build_index_row_html(
    app: &Notecrumbs,
    txn: &Transaction,
    note: &Note,
    base_url: &str,
) -> String {
    if note.kind() == 30023 {
        build_index_article_html(app, note)
    } else {
        build_feed_item_html(app, txn, note, base_url)
    }
}

const MONTH_ABBREVS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// The personal index's posts as a journal: one section per UTC day (the
/// day their permalinks carry), each headed by its date, newest first.
fn build_journal_html(
    app: &Notecrumbs,
    txn: &Transaction,
    posts: &[Note<'_>],
    base_url: &str,
) -> String {
    let mut html = String::new();
    let mut current_day = None;
    for note in posts {
        let day = permalink::utc_date(note.created_at());
        if current_day != Some(day) {
            if current_day.is_some() {
                html.push_str("</div></section>");
            }
            current_day = Some(day);
            let (year, month, date) = day;
            let month_name = MONTH_ABBREVS[(month as usize).saturating_sub(1) % 12];
            let _ = write!(
                html,
                r#"<section class="nc-day"><h2 class="nc-day-label"><time datetime="{year:04}-{month:02}-{date:02}"><span class="nc-day-month">{month_name}</span> <span class="nc-day-num">{date}</span> <span class="nc-day-year">{year}</span></time></h2><div class="nc-day-posts">"#
            );
        }
        html.push_str(&build_index_row_html(app, txn, note, base_url));
    }
    if current_day.is_some() {
        html.push_str("</div></section>");
    }
    html
}

/// Renders the x.com-style left navigation rail shared by the home feed and
/// profile pages. `active_home` highlights the Home entry. `cta_url` is the
/// "Open in Damus" fallback target (a `nostr:` deep link on profiles, else a
/// web URL); `cta_external` opens it in a new tab.
fn render_left_nav(base_url: &str, active_home: bool, cta_url: &str, cta_external: bool) -> String {
    let home_active = if active_home {
        " damus-nav-link-active"
    } else {
        ""
    };
    let cta_url_attr = html_escape::encode_double_quoted_attribute(cta_url);
    let (cta_target, cta_data_target, cta_rel) = if cta_external {
        (
            r#" target="_blank""#,
            r#" data-default-target="_blank""#,
            r#" rel="noopener noreferrer""#,
        )
    } else {
        ("", "", "")
    };
    format!(
        r#"<nav class="damus-nav" aria-label="Primary">
          <div class="damus-nav-inner">
            <a class="damus-nav-logo" href="{base}/" aria-label="Home">
              <img src="/assets/logo_icon.png?v=2" alt="Damus" width="38" height="38" />
            </a>
            <a class="damus-nav-link{home_active}" href="{base}/">
              <span class="damus-nav-icon">{home_icon}</span>
              <span class="damus-nav-label">Home</span>
            </a>
            <a class="damus-nav-link" href="https://damus.io" target="_blank" rel="noopener noreferrer">
              <span class="damus-nav-icon">{explore_icon}</span>
              <span class="damus-nav-label">Explore</span>
            </a>
            <a class="damus-nav-cta" data-damus-cta data-default-url="{cta_url}"{cta_data_target} href="{cta_url}"{cta_target}{cta_rel}>
              <span class="damus-nav-cta-label">Open in Damus</span>
              <span class="damus-nav-cta-icon" aria-hidden="true">{plus_icon}</span>
            </a>
            <a class="damus-nav-account" href="https://damus.io" target="_blank" rel="noopener noreferrer">
              <img src="/assets/logo_icon.png?v=2" alt="" width="40" height="40" />
              <span class="damus-nav-account-names">
                <span class="damus-nav-account-name">Damus</span>
                <span class="damus-nav-account-handle">@damus</span>
              </span>
            </a>
          </div>
        </nav>"#,
        base = base_url,
        home_active = home_active,
        home_icon = ICON_HOME,
        explore_icon = ICON_EXPLORE,
        plus_icon = ICON_PLUS,
        cta_url = cta_url_attr,
        cta_data_target = cta_data_target,
        cta_target = cta_target,
        cta_rel = cta_rel,
    )
}

/// Wraps center-column content in the shared app shell (`<body>` with the left
/// nav rail + centered feed column), appending the given scripts.
fn render_shell_body(
    base_url: &str,
    active_home: bool,
    cta_url: &str,
    cta_external: bool,
    center: &str,
    scripts: &str,
) -> String {
    format!(
        r#"<body class="damus-shell-body">
    <div class="damus-shell">
      {nav}
      <main class="damus-shell-center">
{center}
      </main>
    </div>
{scripts}
  </body>"#,
        nav = render_left_nav(base_url, active_home, cta_url, cta_external),
        center = center,
        scripts = scripts,
    )
}

/// A note's body as HTML: its parsed blocks (links, media, mentions) when
/// nostrdb has them, else the escaped content. Mention links are
/// `{link_base}/npub1…`: pass `""` for site-relative links on our own
/// pages, the base URL for feeds.
pub(crate) fn note_body_html(ndb: &Ndb, txn: &Transaction, note: &Note, link_base: &str) -> String {
    let mut body_buf = Vec::new();
    match note
        .key()
        .and_then(|nk| ndb.get_blocks_by_key(txn, nk).ok())
    {
        Some(blocks) => render_note_content(&mut body_buf, note, &blocks, ndb, txn, link_base),
        None => {
            let _ = write!(body_buf, "{}", html_escape::encode_text(note.content()));
        }
    }
    String::from_utf8(body_buf).unwrap_or_default()
}

/// A personal site's title, named for its owner: "jb55's nostr notes".
pub fn site_title(owner_name: &str) -> String {
    format!("{owner_name}'s nostr notes")
}

/// The title of `user`'s Atom feed, given their display `name`: the site's
/// title when `user` owns this personal site, else just their name.
pub fn feed_title(config: &Config, user: &IndexedUser, name: &str) -> String {
    match config.owner() {
        Some(owner) if owner.pubkey == user.pubkey => site_title(name),
        _ => name.to_string(),
    }
}

/// The `<link rel="alternate">` tags pointing feed readers at `user`'s Atom
/// and JSON feeds, for the `<head>` of their index, profile and post pages.
/// `name` is the user's display name; the title is [`feed_title`].
fn feed_link_tag(app: &Notecrumbs, user: &IndexedUser, name: &str) -> String {
    let title = feed_title(&app.config, user, name);
    let title = html_escape::encode_double_quoted_attribute(&title);
    format!(
        r#"<link rel="alternate" type="application/atom+xml" title="{title}" href="{atom}" />
    <link rel="alternate" type="application/feed+json" title="{title}" href="{json}" />"#,
        atom = html_escape::encode_double_quoted_attribute(&app.config.feed_url(user)),
        json = html_escape::encode_double_quoted_attribute(&app.config.json_feed_url(user)),
    )
}

/// The "Replying to …" line over a reply in a feed, linking to the note it
/// replies to: that note's author when nostrdb has it, else "a note" (in
/// personal mode a parent arrives only if context backfill found it). Empty
/// for a note that isn't a reply.
fn feed_reply_html(ndb: &Ndb, txn: &Transaction, note: &Note, base_url: &str) -> String {
    use nostrdb::NoteReply;

    let Some(parent) = NoteReply::new(note.tags()).reply() else {
        return String::new();
    };
    let target = ndb
        .get_note_by_id(txn, parent.id)
        .ok()
        .and_then(|parent| {
            get_profile_display_name(
                ndb.get_profile_by_pubkey(txn, parent.pubkey())
                    .ok()
                    .as_ref(),
            )
            .map(|name| format!("@{name}"))
        })
        .unwrap_or_else(|| "a note".to_string());
    let link = EventId::from_byte_array(*parent.id)
        .to_bech32()
        .map(|b| format!("{base_url}/{b}"))
        .unwrap_or_else(|_| "#".to_string());
    format!(
        r#"<div class="damus-feed-reply">Replying to <a href="{}">{}</a></div>"#,
        html_escape::encode_double_quoted_attribute(&link),
        html_escape::encode_text(&target)
    )
}

/// Renders a single kind:1 note as a compact x.com-style feed row: avatar on the
/// left, then a meta line (name · handle · time), a "Replying to" line for a
/// reply, the note body, embedded quotes, and engagement stats.
fn build_feed_item_html(
    app: &Notecrumbs,
    txn: &Transaction,
    note: &Note,
    base_url: &str,
) -> String {
    let profile_rec = app.ndb.get_profile_by_pubkey(txn, note.pubkey()).ok();
    let display_name = get_profile_display_name(profile_rec.as_ref()).unwrap_or("nostrich");
    let display_name_html = html_escape::encode_text(display_name).into_owned();

    let handle_html = profile_rec
        .as_ref()
        .and_then(|p| p.record().profile())
        .and_then(|p| p.name())
        .filter(|n| !n.is_empty())
        .map(|name| {
            format!(
                r#"<span class="damus-feed-handle">@{}</span>"#,
                html_escape::encode_text(name)
            )
        })
        .unwrap_or_default();

    let pfp_attr = pfp_url_attr(
        profile_rec.as_ref().and_then(|r| r.record().profile()),
        base_url,
    );

    let time_str = format_relative_time(note.created_at());
    let time_html = html_escape::encode_text(&time_str).into_owned();

    let reply_html = feed_reply_html(&app.ndb, txn, note, base_url);
    let note_body = note_body_html(&app.ndb, txn, note, "");

    let quote_refs = collect_all_quote_refs(&app.ndb, txn, note);
    let quotes_html = build_embedded_quotes_html(&app.ndb, txn, &quote_refs);
    let stats_html = build_note_stats_html(&app.ndb, txn, note, true);

    let note_href =
        html_escape::encode_double_quoted_attribute(&canonical_url(&app.config, note)).into_owned();
    let author_npub = PublicKey::from_slice(note.pubkey())
        .ok()
        .and_then(|pk| pk.to_bech32().ok())
        .unwrap_or_default();

    format!(
        r#"<article class="damus-feed-item">
          <a href="{base}/{npub}" class="damus-feed-avatar-link">
            <img src="{pfp}" class="damus-feed-avatar" alt="" />
          </a>
          <div class="damus-feed-main">
            <div class="damus-feed-meta">
              <a href="{base}/{npub}" class="damus-feed-author">{name}</a>
              {handle}
              <span class="damus-feed-dot">·</span>
              <a href="{note_href}" class="damus-feed-time">{time}</a>
            </div>
            {reply}
            <div class="damus-feed-content damus-note-body">{body}</div>
            {quotes}
            {stats}
          </div>
        </article>"#,
        base = base_url,
        npub = author_npub,
        pfp = pfp_attr,
        name = display_name_html,
        handle = handle_html,
        note_href = note_href,
        time = time_html,
        reply = reply_html,
        body = note_body,
        quotes = quotes_html,
        stats = stats_html,
    )
}

/// Serves the home feed at `/`: the latest kind:1 notes notecrumbs has fetched,
/// rendered as an x.com-style timeline inside the app shell.
pub fn serve_home_feed(app: &Notecrumbs) -> Result<Response<Full<Bytes>>, Error> {
    let base_url = app.config.base_url.clone();

    let page_title = "Damus — Nostr home feed";
    let description = "The latest notes flowing through Nostr, rendered by notecrumbs.";
    let og_image_url = format!("{}/assets/default_pfp.jpg", base_url);

    let canonical_url_attr = html_escape::encode_double_quoted_attribute(&base_url).into_owned();
    let description_attr = html_escape::encode_double_quoted_attribute(description).into_owned();
    let og_image_attr = html_escape::encode_double_quoted_attribute(&og_image_url).into_owned();
    let og_title_attr = html_escape::encode_double_quoted_attribute(page_title).into_owned();
    let page_title_html = html_escape::encode_text(page_title).into_owned();

    // Build the feed from the latest kind:1 notes nostrdb has fetched.
    let mut feed_html = String::new();
    {
        let txn = Transaction::new(&app.ndb)?;
        let filter = Filter::new()
            .kinds([1])
            .limit(HOME_FEED_LIMIT as u64)
            .build();
        match app.ndb.query(&txn, &[filter], HOME_FEED_LIMIT as i32) {
            Ok(mut results) => {
                results.sort_by_key(|r| r.note.created_at());
                results.reverse();
                for result in results.into_iter().take(HOME_FEED_LIMIT) {
                    feed_html.push_str(&build_feed_item_html(app, &txn, &result.note, &base_url));
                }
            }
            Err(err) => warn!("home feed query failed: {err}"),
        };
    }

    if feed_html.is_empty() {
        feed_html.push_str(
            r#"<div class="damus-feed-empty">No notes yet. As people browse profiles and notes, the latest ones show up here.</div>"#,
        );
    }

    let center = format!(
        r#"<div class="damus-feed-head">
          <div class="damus-feed-tabs">
            <span class="damus-feed-tab damus-feed-tab-active">For you</span>
          </div>
        </div>
        <div class="damus-feed">{feed}</div>"#,
        feed = feed_html,
    );

    let scripts = format!("{LOCAL_TIME_SCRIPT}{DAMUS_PLATFORM_SCRIPT}");
    let body = render_shell_body(&base_url, true, "https://damus.io", true, &center, &scripts);

    let page = format!(
        r##"<!DOCTYPE html>
<html lang="en">
  <head>
    <meta charset="UTF-8" />
    <title>{page_title}</title>
    <meta name="viewport" content="width=device-width, initial-scale=1" />
    <meta name="description" content="{description}" />
    <link rel="preload" href="/fonts/PoetsenOne-Regular.ttf" as="font" type="font/ttf" crossorigin />
    <link rel="stylesheet" href="/damus.css?v=23" type="text/css" />
    <meta property="og:title" content="{og_title}" />
    <meta property="og:description" content="{description}" />
    <meta property="og:type" content="website" />
    <meta property="og:url" content="{canonical_url}" />
    <meta property="og:image" content="{og_image}" />
    <meta property="og:site_name" content="Damus" />
    <meta name="twitter:card" content="summary_large_image" />
    <meta name="twitter:title" content="{og_title}" />
    <meta name="twitter:description" content="{description}" />
    <meta name="twitter:image" content="{og_image}" />
    <meta name="theme-color" content="#bd66ff" />
  </head>
  {body}
</html>
"##,
        page_title = page_title_html,
        description = description_attr,
        og_title = og_title_attr,
        canonical_url = canonical_url_attr,
        og_image = og_image_attr,
        body = body,
    );

    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "text/html")
        .status(StatusCode::OK)
        .body(Full::new(Bytes::from(page)))?)
}

/// The canonical URL of a stored note: its permalink when the author is an
/// indexed user (and the kind has one), otherwise the relay-less
/// `note1…`/`naddr1…`. Percent-encoded; still attribute-escape it for HTML.
pub fn canonical_url(config: &Config, note: &Note) -> String {
    let base_url = &config.base_url;
    let permalink = config
        .user_by_pubkey(note.pubkey())
        .and_then(|user| permalink::permalink_path(note, user.name.as_deref()));
    match permalink {
        Some(path) => format!("{base_url}{}", permalink::encode_path(&path)),
        None => {
            let bech32 = crate::nip19::relayless_nip19(note)
                .to_bech32()
                .unwrap_or_default();
            format!("{base_url}/{bech32}")
        }
    }
}

pub fn serve_note_html(
    app: &Notecrumbs,
    nip19: &Nip19,
    note_rd: &NoteAndProfileRenderData,
) -> Result<Response<Full<Bytes>>, Error> {
    let mut data = Vec::new();

    let txn = Transaction::new(&app.ndb)?;

    let note = match note_rd.note_rd.lookup(&txn, &app.ndb) {
        Ok(note) => note,
        Err(_) => return Err(Error::NotFound),
    };

    let profile_record = note_rd
        .profile_rd
        .as_ref()
        .and_then(|profile_rd| match profile_rd {
            ProfileRenderData::Missing(pk) => app.ndb.get_profile_by_pubkey(&txn, pk).ok(),
            ProfileRenderData::Profile(key) => app.ndb.get_profile_by_key(&txn, *key).ok(),
        });

    let profile_data = profile_record
        .as_ref()
        .and_then(|record| record.record().profile());

    let profile_name_raw = profile_data
        .and_then(|profile| profile.name())
        .unwrap_or("nostrich");

    let profile = Profile::from_record(
        nostr_sdk::PublicKey::from_slice(note.pubkey()).unwrap(),
        profile_record,
    );

    // Generate bech32 with source relay hints for better discoverability.
    // This applies to all event types (notes, articles, highlights).
    // Falls back to original nip19 encoding if relay-enhanced encoding fails.
    let note_bech32 = match crate::nip19::bech32_with_relays(nip19, &note_rd.source_relays) {
        Some(bech32) => bech32,
        None => {
            warn!(
                "failed to encode bech32 with relays for nip19: {:?}, falling back to original",
                nip19
            );
            metrics::counter!("bech32_encode_fallback_total", 1);
            nip19
                .to_bech32()
                .map_err(|e| Error::Generic(format!("failed to encode nip19: {}", e)))?
        }
    };
    let base_url = app.config.base_url.clone();
    let canonical_url = canonical_url(&app.config, &note);
    let fallback_image_url = format!("{}/{}.png", base_url, note_bech32);

    let mut display_title_raw = profile_name_raw.to_string();
    let mut og_description_raw = collapse_whitespace(abbreviate(note.content(), 64));
    let mut og_image_url_raw = fallback_image_url.clone();
    let mut timestamp_value = note.created_at();
    let mut og_type = "website";

    let main_content_html = if matches!(note.kind(), 30023 | 30024) {
        og_type = "article";

        let ArticleMetadata {
            title,
            image,
            summary,
            published_at,
            topics,
        } = extract_article_metadata(&note);

        if let Some(title) = title
            .as_deref()
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
        {
            display_title_raw = title.to_owned();
        }

        if let Some(published_at) = published_at {
            timestamp_value = published_at;
        }

        let summary_source = summary
            .as_deref()
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .map(|value| value.to_owned())
            .unwrap_or_else(|| abbreviate(note.content(), 240).to_string());

        if let Some(ref image_url) = image {
            if !image_url.trim().is_empty() {
                og_image_url_raw = image_url.trim().to_owned();
            }
        }

        og_description_raw = collapse_whitespace(&summary_source);

        let article_title_html = html_escape::encode_text(&display_title_raw).into_owned();
        let summary_display_html = if summary_source.is_empty() {
            None
        } else {
            Some(html_escape::encode_text(&summary_source).into_owned())
        };
        let article_body_html = render_markdown(note.content());

        build_article_content_html(
            &profile,
            timestamp_value,
            &article_title_html,
            image.as_deref(),
            summary_display_html.as_deref(),
            &article_body_html,
            &topics,
            note.kind() == 30024, // is_draft
            &base_url,
        )
    } else if note.kind() == 9802 {
        // NIP-84: Highlights
        let highlight_meta = extract_highlight_metadata(&note);

        display_title_raw = format!("Highlight by {}", profile_name_raw);
        og_description_raw = collapse_whitespace(abbreviate(note.content(), 200));

        let highlight_text_html = html_escape::encode_text(note.content()).replace("\n", "<br/>");

        // Only show context if it meaningfully differs from the highlight text.
        // Some clients add/remove trailing punctuation, so we normalize before comparing.
        let content_normalized = normalize_for_comparison(note.content());
        let context_html = highlight_meta
            .context
            .as_deref()
            .filter(|ctx| normalize_for_comparison(ctx) != content_normalized)
            .map(|ctx| html_escape::encode_text(ctx).into_owned());

        let comment_html = highlight_meta
            .comment
            .as_deref()
            .map(|c| html_escape::encode_text(c).into_owned());

        let source_markup = build_highlight_source_markup(&app.ndb, &txn, &highlight_meta);

        build_highlight_content_html(
            &profile,
            &base_url,
            timestamp_value,
            &highlight_text_html,
            context_html.as_deref(),
            comment_html.as_deref(),
            &source_markup,
        )
    } else {
        // Regular notes (kind 1, etc.)
        // Use source relays from fetch if available, otherwise fall back to nip19 relay hints
        let relays = if note_rd.source_relays.is_empty() {
            crate::nip19::nip19_relays(nip19)
        } else {
            note_rd.source_relays.clone()
        };
        build_note_content_html(app, &note, &txn, &base_url, &profile, &relays)
    };

    if og_description_raw.is_empty() {
        og_description_raw = display_title_raw.clone();
    }

    if og_image_url_raw.trim().is_empty() {
        og_image_url_raw = fallback_image_url;
    }

    let owner = OwnerSite::lookup(app, &txn);
    let chrome = match &owner {
        Some(owner) => {
            // Articles and highlights have a title; a plain note is named by
            // its opening words.
            let label = if matches!(note.kind(), 30023 | 30024 | 9802) {
                &display_title_raw
            } else {
                &og_description_raw
            };
            let center = format!(
                r#"<a class="nc-back" href="{home}"><span aria-hidden="true">←</span> All posts</a>
        <div class="nc-note">{main_content_html}</div>"#,
                home =
                    html_escape::encode_double_quoted_attribute(&app.config.index_url(owner.user)),
            );
            PageChrome {
                page_title: owner.page_title(Some(label)),
                site_name: owner.site_title(),
                theme_color: PERSONAL_THEME_COLOR,
                body: render_personal_body(app, owner, "nc-note-page", &center, LOCAL_TIME_SCRIPT),
            }
        }
        None => PageChrome {
            page_title: format!("{} on nostr", display_title_raw),
            site_name: GATEWAY_SITE_NAME.to_string(),
            theme_color: GATEWAY_THEME_COLOR,
            body: gateway_note_body(&main_content_html, &note_bech32),
        },
    };

    let page_title_text = &chrome.page_title;
    let og_image_alt_text = format!("{}: {}", display_title_raw, og_description_raw);

    let page_title_html = html_escape::encode_text(page_title_text).into_owned();
    let og_description_attr =
        html_escape::encode_double_quoted_attribute(&og_description_raw).into_owned();
    let og_image_attr = html_escape::encode_double_quoted_attribute(&og_image_url_raw).into_owned();
    let og_title_attr = html_escape::encode_double_quoted_attribute(page_title_text).into_owned();
    let og_image_alt_attr =
        html_escape::encode_double_quoted_attribute(&og_image_alt_text).into_owned();
    let canonical_url_attr =
        html_escape::encode_double_quoted_attribute(&canonical_url).into_owned();
    let feed_link = app
        .config
        .user_by_pubkey(note.pubkey())
        .map(|user| {
            let name = ProfileText::new(profile_data).display_name;
            feed_link_tag(app, user, name)
        })
        .unwrap_or_default();
    let site_name_attr = html_escape::encode_double_quoted_attribute(&chrome.site_name);

    let _ = write!(
        data,
        r##"<!DOCTYPE html>
<html lang="en">
  <head>
    <meta charset="UTF-8" />
    <title>{page_title}</title>
    <meta name="viewport" content="width=device-width, initial-scale=1" />
    <meta name="description" content="{og_description}" />
    {robots}
    <link rel="canonical" href="{canonical_url}" />
    {feed_link}
    <link rel="preload" href="/fonts/PoetsenOne-Regular.ttf" as="font" type="font/ttf" crossorigin />
    <link rel="stylesheet" href="/damus.css?v=23" type="text/css" />
    <meta property="og:title" content="{og_title}" />
    <meta property="og:description" content="{og_description}" />
    <meta property="og:type" content="{og_type}" />
    <meta property="og:url" content="{canonical_url}" />
    <meta property="og:image" content="{og_image}" />
    <meta property="og:image:alt" content="{og_image_alt}" />
    <meta property="og:image:height" content="600" />
    <meta property="og:image:width" content="1200" />
    <meta property="og:image:type" content="image/png" />
    <meta property="og:site_name" content="{site_name}" />
    <meta name="twitter:card" content="summary_large_image" />
    <meta name="twitter:title" content="{og_title}" />
    <meta name="twitter:description" content="{og_description}" />
    <meta name="twitter:image" content="{og_image}" />
    <meta name="theme-color" content="{theme_color}" />
  </head>
  {body}
</html>
"##,
        page_title = page_title_html,
        og_description = og_description_attr,
        og_image = og_image_attr,
        og_image_alt = og_image_alt_attr,
        og_title = og_title_attr,
        canonical_url = canonical_url_attr,
        feed_link = feed_link,
        robots = robots_meta(app.config.noindex(note.pubkey())),
        og_type = og_type,
        site_name = site_name_attr,
        theme_color = chrome.theme_color,
        body = chrome.body,
    );

    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "text/html")
        .status(StatusCode::OK)
        .body(Full::new(Bytes::from(data)))?)
}

/// The `<body>` of a gateway note page: the Damus logo header with its
/// "Open in Damus" CTA, the note, and the notecrumbs footer.
fn gateway_note_body(main_content: &str, bech32: &str) -> String {
    let scripts = format!("{LOCAL_TIME_SCRIPT}{DAMUS_PLATFORM_SCRIPT}");
    format!(
        r##"<body>
    <div class="damus-app">
      <header class="damus-header">
        <a class="damus-logo-link" href="https://damus.io" target="_blank" rel="noopener noreferrer"><img class="damus-logo-image" src="/assets/logo_icon.png?v=2" alt="Damus" width="40" height="40" /></a>
        <div class="damus-header-actions">
          <a class="damus-cta" data-damus-cta data-default-url="nostr:{bech32}" href="nostr:{bech32}">Open in Damus</a>
        </div>
      </header>
      <main class="damus-main">
        {main_content}
      </main>
      <footer class="damus-footer">
        <a href="https://github.com/damus-io/notecrumbs" target="_blank" rel="noopener noreferrer">Rendered by notecrumbs</a>
      </footer>
    </div>
{scripts}
  </body>"##
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_ndb::{build_note, ingest, temp_ndb};

    /// `nostr:` mentions in an about link like a note's: a known profile by
    /// name even when glued to an emoji, an unknown one abbreviated, and
    /// anything that doesn't decode left as text.
    #[tokio::test]
    async fn about_links_nostr_mentions() {
        let ndb = temp_ndb("about-mentions");
        let alice = build_note(
            &[3u8; 32],
            0,
            r#"{"name":"alice","picture":"https://example.com/alice.jpg"}"#,
            1_700_000_000,
            &[],
        );
        ingest(&ndb, &[alice.clone()]).await;
        let alice_npub = PublicKey::from_slice(alice.pubkey())
            .unwrap()
            .to_bech32()
            .unwrap();
        // Nobody nostrdb has a profile for.
        let bob_npub = nostr_sdk::Keys::generate()
            .public_key()
            .to_bech32()
            .unwrap();

        let about = format!("I <3 zaps\n💍nostr:{alice_npub}\nsee nostr:{bob_npub}, or nostr:nope");
        let txn = Transaction::new(&ndb).unwrap();
        let html = about_html(&ndb, &txn, &about);

        assert_eq!(
            html,
            format!(
                r#"I &lt;3 zaps<br/>💍<a class="damus-mention-chip" href="/{alice_npub}"><img src="https://example.com/alice.jpg" alt="" width="20" height="20" /><span>alice</span></a><br/>see <a class="damus-mention-chip" href="/{bob_npub}"><img src="/assets/default_pfp.jpg" alt="" width="20" height="20" /><span>{bob}</span></a>, or nostr:nope"#,
                bob = abbrev_str(&bob_npub),
            )
        );
    }

    /// A profile mention in a note's content renders as the same chip as
    /// in a bio.
    #[tokio::test]
    async fn note_mentions_render_as_chips() {
        let ndb = temp_ndb("note-mention-chips");
        let alice = build_note(
            &[4u8; 32],
            0,
            r#"{"name":"alice","picture":"https://example.com/alice.jpg"}"#,
            1_700_000_000,
            &[],
        );
        let alice_npub = PublicKey::from_slice(alice.pubkey())
            .unwrap()
            .to_bech32()
            .unwrap();
        let post = build_note(
            &[5u8; 32],
            1,
            &format!("thanks nostr:{alice_npub}!"),
            1_700_000_100,
            &[],
        );
        ingest(&ndb, &[alice, post.clone()]).await;

        let txn = Transaction::new(&ndb).unwrap();
        let stored = ndb.get_note_by_id(&txn, post.id()).unwrap();
        assert_eq!(
            note_body_html(&ndb, &txn, &stored, ""),
            format!(
                r#"thanks <a class="damus-mention-chip" href="/{alice_npub}"><img src="https://example.com/alice.jpg" alt="" width="20" height="20" /><span>alice</span></a>!"#
            )
        );
    }

    /// A quote written as both a `q` tag and an inline mention is one ref,
    /// which keeps the relay hints of both for fetching it.
    #[tokio::test]
    async fn quote_refs_merge_the_q_tag_and_the_inline_mention() {
        let ndb = temp_ndb("quote-refs-merge");
        let quoted_id = [9u8; 32];
        let mention_relay = RelayUrl::parse("wss://a.example.com").unwrap();
        let tag_relay = RelayUrl::parse("wss://b.example.com").unwrap();
        let nevent = Nip19Event::new(EventId::from_byte_array(quoted_id))
            .relays([mention_relay.clone()])
            .to_bech32()
            .unwrap();
        let post = build_note(
            &[6u8; 32],
            1,
            &format!("look\n\nnostr:{nevent}"),
            1_700_000_000,
            &[&["q", &hex::encode(quoted_id), "wss://b.example.com"]],
        );
        ingest(&ndb, &[post.clone()]).await;

        let txn = Transaction::new(&ndb).unwrap();
        let stored = ndb.get_note_by_id(&txn, post.id()).unwrap();
        let refs = collect_all_quote_refs(&ndb, &txn, &stored);
        let [QuoteRef::Event { id, relays, .. }] = refs.as_slice() else {
            panic!("expected one event ref, got {}", refs.len());
        };
        assert_eq!(*id, quoted_id);
        assert_eq!(*relays, [tag_relay, mention_relay]);
    }

    /// A NIP-05 links home only when its domain is a plain hostname.
    #[test]
    fn nip05_domain_takes_plain_hostnames_only() {
        assert_eq!(nip05_domain("_@jb55.com"), Some("jb55.com"));
        assert_eq!(nip05_domain(" jb55@jb55.com "), Some("jb55.com"));
        assert_eq!(nip05_domain("notes.jb55.com"), Some("notes.jb55.com"));
        for bad in [
            "jb55@localhost",
            "a@evil.com/path",
            "a@evil.com:8080",
            "a@-x.com",
            "a@x..com",
            "a@\"x.com",
            "a@exa mple.com",
            "",
        ] {
            assert_eq!(nip05_domain(bad), None, "{bad}");
        }
    }

    /// Before the owner's kind 0 syncs, the site is named by their
    /// abbreviated npub, never the "nostrich" placeholder.
    #[test]
    fn owner_site_without_a_profile_uses_the_npub() {
        let user = IndexedUser {
            name: None,
            pubkey: nostr_sdk::Keys::generate().public_key().to_bytes(),
        };
        let owner = OwnerSite::new(&user, None);
        let name = owner.site_name();
        assert!(name.starts_with("npub1"), "{name}");
        assert!(name.contains('…'), "{name}");
        assert_eq!(name.chars().count(), 15, "{name}");
        let title = format!("{name}'s nostr notes");
        assert_eq!(owner.site_title(), title);
        assert_eq!(owner.page_title(None), title);
        assert_eq!(owner.page_title(Some("  ")), title);
        assert_eq!(
            owner.page_title(Some("Profile")),
            format!("Profile · {title}")
        );
        assert_eq!(
            owner.avatar_url("https://example.com"),
            "https://example.com/assets/default_pfp.jpg"
        );
    }
}

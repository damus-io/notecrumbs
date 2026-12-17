use std::time::Instant;

use dashmap::DashMap;
use tokio::sync::watch;
use tokio::task::AbortHandle;

use http_body_util::Full;
use hyper::body::Bytes;
use hyper::header;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use metrics_exporter_prometheus::PrometheusHandle;
use std::sync::Arc;
use tokio::net::TcpListener;
use tracing::{error, info};

use crate::{
    config::IndexedUser,
    error::Error,
    permalink::Resolved,
    render::{NoteRenderData, ProfileRenderData, RenderData},
};
use nostr_sdk::prelude::*;
use nostrdb::{Config as NdbConfig, Filter, Ndb, NoteKey, Transaction};
use std::time::Duration;

mod abbrev;
mod backfill;
mod config;
mod error;
mod feed;
mod fonts;
#[cfg(test)]
mod gateway_fanout;
mod gradient;
mod html;
mod index_page;
mod index_sync;
mod nip19;
mod permalink;
mod pfp;
#[cfg(test)]
mod query_bench;
mod relay_pool;
mod relay_req;
mod render;
mod sitemap;
#[cfg(test)]
mod test_ndb;
mod unknowns;

use config::Config;
use nostrdb_net::relay::sync::Session;
use relay_pool::RelayPool;
use relay_req::RelayBackoff;

const FRONTEND_CSS: &str = include_str!("../assets/damus.css");
const POETSEN_FONT: &[u8] = include_bytes!("../fonts/PoetsenOne-Regular.ttf");
const DEFAULT_PFP_IMAGE: &[u8] = include_bytes!("../assets/default_pfp.jpg");
const DAMUS_LOGO_ICON: &[u8] = include_bytes!("../assets/logo_icon.png");

/// Minimum interval between background profile feed refreshes for the same pubkey
const PROFILE_REFRESH_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Minimum interval between background note secondary fetches (unknowns, stats, replies)
const NOTE_REFRESH_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Prune refresh tracking maps when they exceed this size (~40KB max memory each)
const REFRESH_MAP_PRUNE_THRESHOLD: usize = 1000;

/// How long a relay fetch that came back without what a page needed keeps
/// later requests for the same page from asking the relays again. Crawlers
/// and link previews hit a dead link over and over; one fetch per window
/// answers them all.
const MISS_TTL: Duration = Duration::from_secs(5 * 60);

/// Tracks the state of a background refresh (used for both profiles and notes)
enum RefreshState {
    /// Refresh currently in progress with handle to abort if stuck
    InProgress {
        started: Instant,
        handle: AbortHandle,
    },
    /// Last successful refresh completed at this time
    Completed(Instant),
}

#[derive(Clone)]
pub struct Notecrumbs {
    pub ndb: Ndb,
    pub config: Arc<Config>,
    _keys: Keys,
    relay_pool: Arc<RelayPool>,
    font_data: egui::FontData,
    default_pfp: egui::ImageData,
    background: egui::ImageData,
    prometheus_handle: PrometheusHandle,

    /// How long do we wait for remote note requests
    _timeout: Duration,

    /// Tracks refresh state per pubkey - prevents excessive relay queries and concurrent fetches
    profile_refresh_state: Arc<DashMap<[u8; 32], RefreshState>>,

    /// Tracks refresh state per note id - debounces background fetches (unknowns, stats, replies)
    note_refresh_state: Arc<DashMap<[u8; 32], RefreshState>>,

    /// Inflight fetches - deduplicates concurrent relay queries for the same resource.
    /// Keyed by nip19 debounce key. Waiters clone the watch::Receiver and wait for
    /// the fetcher to signal completion. Uses watch instead of Notify to avoid
    /// missed-notification races.
    inflight: Arc<DashMap<[u8; 32], watch::Receiver<bool>>>,

    /// When a fetch last came back missing something, per nip19 debounce
    /// key: the negative cache [`MISS_TTL`] bounds.
    misses: Arc<DashMap<[u8; 32], Instant>>,
}

impl Notecrumbs {
    /// Assemble the app around an open nostrdb and relay pool, loading the
    /// embedded fonts and images.
    pub fn new(
        ndb: Ndb,
        config: Arc<Config>,
        keys: Keys,
        relay_pool: Arc<RelayPool>,
        timeout: Duration,
        prometheus_handle: PrometheusHandle,
    ) -> Self {
        Notecrumbs {
            ndb,
            config,
            _keys: keys,
            relay_pool,
            _timeout: timeout,
            background: egui::ImageData::Color(Arc::new(get_gradient())),
            font_data: egui::FontData::from_static(include_bytes!("../fonts/NotoSans-Regular.ttf")),
            default_pfp: egui::ImageData::Color(Arc::new(get_default_pfp())),
            prometheus_handle,
            profile_refresh_state: Arc::new(DashMap::new()),
            note_refresh_state: Arc::new(DashMap::new()),
            inflight: Arc::new(DashMap::new()),
            misses: Arc::new(DashMap::new()),
        }
    }
}

#[inline]
pub fn floor_char_boundary(s: &str, index: usize) -> usize {
    if index >= s.len() {
        s.len()
    } else {
        let lower_bound = index.saturating_sub(3);
        let new_index = s.as_bytes()[lower_bound..=index]
            .iter()
            .rposition(|b| is_utf8_char_boundary(*b));

        // SAFETY: we know that the character boundary will be within four bytes
        unsafe { lower_bound + new_index.unwrap_unchecked() }
    }
}

#[inline]
fn is_utf8_char_boundary(c: u8) -> bool {
    // This is bit magic equivalent to: b < 128 || b >= 192
    (c as i8) >= -0x40
}

/// Derive a 32-byte debounce key from any nip19 reference.
/// Used to deduplicate relay fetches across concurrent and repeated requests.
fn nip19_debounce_key(nip19: &Nip19) -> [u8; 32] {
    use std::hash::{Hash, Hasher};
    match nip19 {
        Nip19::Event(ev) => *ev.event_id.as_bytes(),
        Nip19::EventId(id) => *id.as_bytes(),
        Nip19::Pubkey(pk) => pk.to_bytes(),
        Nip19::Profile(p) => p.public_key.to_bytes(),
        Nip19::Coordinate(coord) => {
            // Hash the address components into a stable 32-byte key
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            coord.coordinate.public_key.to_bytes().hash(&mut hasher);
            coord.coordinate.kind.as_u16().hash(&mut hasher);
            coord.coordinate.identifier.hash(&mut hasher);
            let h = hasher.finish().to_le_bytes();
            let mut key = [0u8; 32];
            // Repeat the 8-byte hash to fill 32 bytes
            key[..8].copy_from_slice(&h);
            key[8..16].copy_from_slice(&h);
            key[16..24].copy_from_slice(&h);
            key[24..32].copy_from_slice(&h);
            key
        }
        Nip19::Secret(_) => [0u8; 32], // shouldn't happen, rejected earlier
    }
}

/// Try to spawn a debounced background task. Returns true if the task was spawned.
///
/// Uses the refresh state map to prevent concurrent and rapid-fire fetches for the
/// same key. Tasks that are stuck (>10 min) are aborted and retried.
fn try_spawn_debounced<F>(
    state_map: &Arc<DashMap<[u8; 32], RefreshState>>,
    key: [u8; 32],
    interval: Duration,
    task: F,
) -> bool
where
    F: FnOnce(Arc<DashMap<[u8; 32], RefreshState>>, [u8; 32]) -> tokio::task::JoinHandle<()>,
{
    use dashmap::mapref::entry::Entry;

    let now = Instant::now();

    // Prune stale entries to bound memory
    if state_map.len() > REFRESH_MAP_PRUNE_THRESHOLD {
        state_map.retain(|_, state| match state {
            RefreshState::InProgress { .. } => true,
            RefreshState::Completed(t) => now.duration_since(*t) < interval,
        });
    }

    match state_map.entry(key) {
        Entry::Occupied(mut occupied) => {
            let should_refresh = match occupied.get() {
                // Already refreshing - skip unless stuck (>10 min)
                RefreshState::InProgress { started, .. }
                    if now.duration_since(*started) < Duration::from_secs(10 * 60) =>
                {
                    false
                }
                // Recently completed - skip
                RefreshState::Completed(t) if now.duration_since(*t) < interval => false,
                // Stuck fetch - abort and restart
                RefreshState::InProgress { handle, .. } => {
                    handle.abort();
                    true
                }
                // Stale completion - refresh
                RefreshState::Completed(_) => true,
            };

            if should_refresh {
                let handle = task(state_map.clone(), key);
                occupied.insert(RefreshState::InProgress {
                    started: now,
                    handle: handle.abort_handle(),
                });
                true
            } else {
                false
            }
        }
        Entry::Vacant(vacant) => {
            let handle = task(state_map.clone(), key);
            vacant.insert(RefreshState::InProgress {
                started: now,
                handle: handle.abort_handle(),
            });
            true
        }
    }
}

/// Whether a fetch for `key` came back missing data within [`MISS_TTL`].
fn recently_missed(misses: &DashMap<[u8; 32], Instant>, key: [u8; 32]) -> bool {
    misses
        .get(&key)
        .is_some_and(|missed| missed.elapsed() < MISS_TTL)
}

/// Remember that a fetch for `key` came back missing data, pruning expired
/// misses once the map grows past [`REFRESH_MAP_PRUNE_THRESHOLD`].
fn record_miss(misses: &DashMap<[u8; 32], Instant>, key: [u8; 32]) {
    if misses.len() > REFRESH_MAP_PRUNE_THRESHOLD {
        misses.retain(|_, missed| missed.elapsed() < MISS_TTL);
    }
    misses.insert(key, Instant::now());
}

/// Whether a refresh for `key` completed within `interval`.
fn recently_refreshed(
    state_map: &DashMap<[u8; 32], RefreshState>,
    key: [u8; 32],
    interval: Duration,
) -> bool {
    matches!(
        state_map.get(&key).as_deref(),
        Some(RefreshState::Completed(done)) if done.elapsed() < interval
    )
}

/// Deduplicates concurrent async work for the same key.
///
/// Returns `true` if this call was the "fetcher" (ran the work),
/// `false` if it was a "waiter" (another call was already in progress).
///
/// Uses `DashMap::entry()` for atomic check-and-insert (no TOCTOU race)
/// and `watch` channels so waiters can't miss the completion signal.
async fn run_inflight_deduplicated<F, Fut>(
    inflight: &DashMap<[u8; 32], watch::Receiver<bool>>,
    key: [u8; 32],
    work: F,
) -> bool
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    use dashmap::mapref::entry::Entry;

    match inflight.entry(key) {
        Entry::Occupied(entry) => {
            // Another request is already fetching — clone receiver then
            // release the shard lock before awaiting
            let mut rx = entry.get().clone();
            drop(entry);
            // wait_for checks the current value first, so even if the
            // fetcher already completed we won't miss it
            let _ = rx.wait_for(|&done| done).await;
            false
        }
        Entry::Vacant(entry) => {
            // We're the first — insert a watch receiver so waiters can find it
            let (tx, rx) = watch::channel(false);
            entry.insert(rx);

            work().await;

            // Clean up and signal all waiters
            inflight.remove(&key);
            let _ = tx.send(true);
            true
        }
    }
}

/// Fetch missing render data from relays, deduplicating concurrent requests
/// for the same nip19 so only one relay query fires at a time.
async fn fetch_if_missing(
    ndb: &Ndb,
    relay_pool: &Arc<RelayPool>,
    inflight: &DashMap<[u8; 32], watch::Receiver<bool>>,
    render_data: &mut RenderData,
    nip19: &Nip19,
) {
    let key = nip19_debounce_key(nip19);

    let was_fetcher = run_inflight_deduplicated(inflight, key, || {
        let ndb = ndb.clone();
        let relay_pool = relay_pool.clone();
        let nip19 = nip19.clone();
        let render_data_ref = &mut *render_data;
        async move {
            if let Err(err) = render_data_ref.complete(ndb, relay_pool, nip19).await {
                error!("Error fetching completion data: {err}");
            }
        }
    })
    .await;

    if !was_fetcher {
        // We were a waiter — re-check ndb for updated data
        let txn = match Transaction::new(ndb) {
            Ok(txn) => txn,
            Err(err) => {
                error!("failed to open transaction after inflight wait: {err}");
                return;
            }
        };
        if let Ok(new_rd) = render::get_render_data(ndb, &txn, nip19) {
            *render_data = new_rd;
        }
    }
}

/// Spawn a debounced background task to fetch secondary note data
/// (unknowns, stats, reply profiles). Skips if a fetch already ran
/// recently for this nip19 resource.
fn spawn_note_secondary_fetch(
    ndb: &Ndb,
    relay_pool: &Arc<RelayPool>,
    note_refresh_state: &Arc<DashMap<[u8; 32], RefreshState>>,
    nip19: &Nip19,
    note_rd: &render::NoteAndProfileRenderData,
) {
    let ndb = ndb.clone();
    let relay_pool = relay_pool.clone();
    let note_rd_bg = note_rd.note_rd.clone();
    let source_relays = note_rd.source_relays.clone();

    try_spawn_debounced(
        note_refresh_state,
        nip19_debounce_key(nip19),
        NOTE_REFRESH_INTERVAL,
        |state_map, key| {
            tokio::spawn(async move {
                if let Err(err) =
                    fetch_note_secondary_data(&relay_pool, &ndb, &note_rd_bg, &source_relays).await
                {
                    tracing::warn!("background note secondary fetch failed: {err}");
                    state_map.remove(&key);
                    return;
                }
                state_map.insert(key, RefreshState::Completed(Instant::now()));
            })
        },
    );
}

/// Ensure profile feed data is available, fetching from relays if needed.
/// Uses debounced background refresh when cached data exists.
async fn ensure_profile_feed(
    ndb: &Ndb,
    relay_pool: &Arc<RelayPool>,
    inflight: &DashMap<[u8; 32], watch::Receiver<bool>>,
    profile_refresh_state: &Arc<DashMap<[u8; 32], RefreshState>>,
    profile_opt: &Option<ProfileRenderData>,
) -> Result<(), Error> {
    let maybe_pubkey = {
        let txn = Transaction::new(ndb)?;
        match profile_opt {
            Some(ProfileRenderData::Profile(profile_key)) => {
                if let Ok(profile_rec) = ndb.get_profile_by_key(&txn, *profile_key) {
                    let note_key = NoteKey::new(profile_rec.record().note_key());
                    ndb.get_note_by_key(&txn, note_key)
                        .ok()
                        .map(|note| *note.pubkey())
                } else {
                    None
                }
            }
            Some(ProfileRenderData::Missing(pk)) => Some(*pk),
            None => None,
        }
    };

    let Some(pubkey) = maybe_pubkey else {
        return Ok(());
    };

    let has_cached_notes = {
        let txn = Transaction::new(ndb)?;
        let notes_filter = Filter::new().authors([&pubkey]).kinds([1]).limit(1).build();
        ndb.query(&txn, &[notes_filter], 1)
            .map(|results| !results.is_empty())
            .unwrap_or(false)
    };

    let pool = relay_pool.clone();
    let ndb = ndb.clone();

    if has_cached_notes {
        try_spawn_debounced(
            profile_refresh_state,
            pubkey,
            PROFILE_REFRESH_INTERVAL,
            |state_map, key| {
                tokio::spawn(async move {
                    match render::fetch_profile_feed(pool, ndb, key).await {
                        Ok(()) => {
                            state_map.insert(key, RefreshState::Completed(Instant::now()));
                        }
                        Err(err) => {
                            error!("Background profile feed refresh failed: {err}");
                            state_map.remove(&key);
                        }
                    }
                })
            },
        );
    } else if !recently_refreshed(profile_refresh_state, pubkey, PROFILE_REFRESH_INTERVAL) {
        // No cached data: must wait for relay fetch before rendering.
        // Use inflight dedup so concurrent requests for the same profile
        // don't each fire their own relay queries. A fetch that found no
        // notes still counts as a refresh, so a profile with none isn't
        // refetched on every hit.
        let state_map = profile_refresh_state.clone();
        run_inflight_deduplicated(inflight, pubkey, || async move {
            match render::fetch_profile_feed(pool, ndb, pubkey).await {
                Ok(()) => {
                    state_map.insert(pubkey, RefreshState::Completed(Instant::now()));
                }
                Err(err) => error!("Error fetching profile feed: {err}"),
            }
        })
        .await;
    }

    Ok(())
}

/// Background task: fetch all secondary data for a note: its stats
/// (reactions, replies, reposts), then everything its page shows that
/// nostrdb lacks (author, mentions, quotes, reply chain, reply authors) in
/// one pass.
async fn fetch_note_secondary_data(
    relay_pool: &Arc<RelayPool>,
    ndb: &Ndb,
    note_rd: &render::NoteRenderData,
    source_relays: &[nostr::RelayUrl],
) -> crate::error::Result<()> {
    let reply_authors = render::fetch_note_stats(relay_pool, ndb, note_rd, source_relays).await?;

    if let Some(unknowns) = render::collect_note_unknowns(ndb, note_rd, &reply_authors) {
        tracing::debug!("fetching {} unknowns", unknowns.ids_len());
        render::fetch_unknowns(relay_pool, ndb, unknowns).await?;
    }

    Ok(())
}

/// Gateway mode's request-time relay work: fill in a missing note/profile,
/// then kick off secondary and profile-feed refreshes. Personal mode never
/// calls this — only the sync engine talks to relays there.
async fn fetch_on_request(
    app: &Notecrumbs,
    nip19: &Nip19,
    render_data: &mut RenderData,
) -> Result<(), Error> {
    // Fetch missing note/profile data from relays (deduplicated across
    // concurrent requests), unless that came up short recently.
    if !render_data.is_complete() {
        let key = nip19_debounce_key(nip19);
        if recently_missed(&app.misses, key) {
            tracing::debug!("not refetching {nip19:?}: missed within the last {MISS_TTL:?}");
        } else {
            fetch_if_missing(&app.ndb, &app.relay_pool, &app.inflight, render_data, nip19).await;
            if !render_data.is_complete() {
                record_miss(&app.misses, key);
            }
        }
    }

    // Spawn debounced background fetch for secondary note data (unknowns, stats, replies)
    if let RenderData::Note(note_rd) = render_data {
        spawn_note_secondary_fetch(
            &app.ndb,
            &app.relay_pool,
            &app.note_refresh_state,
            nip19,
            note_rd,
        );
    }

    // Ensure profile feed data is available (debounced background refresh or blocking fetch)
    if let RenderData::Profile(profile_opt) = render_data {
        ensure_profile_feed(
            &app.ndb,
            &app.relay_pool,
            &app.inflight,
            &app.profile_refresh_state,
            profile_opt,
        )
        .await?;
    }

    Ok(())
}

async fn serve(
    app: &Notecrumbs,
    r: Request<hyper::body::Incoming>,
) -> Result<Response<Full<Bytes>>, Error> {
    let target = r
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or_else(|| r.uri().path());
    serve_path(app, target).await
}

/// Route one request by its path and optional `?query`. Every route is a GET
/// that only reads the target, so this is the whole server minus hyper,
/// callable from tests.
async fn serve_path(app: &Notecrumbs, target: &str) -> Result<Response<Full<Bytes>>, Error> {
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (target, None),
    };

    if path == "/metrics" {
        let body = app.prometheus_handle.render();
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/plain; version=0.0.4")
            .body(Full::new(Bytes::from(body)))?);
    }

    match path {
        "/damus.css" => {
            return Ok(Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/css; charset=utf-8")
                .body(Full::new(Bytes::from_static(FRONTEND_CSS.as_bytes())))?);
        }
        "/fonts/PoetsenOne-Regular.ttf" => {
            return Ok(Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "font/ttf")
                .header(header::CACHE_CONTROL, "public, max-age=604800, immutable")
                .body(Full::new(Bytes::from_static(POETSEN_FONT)))?);
        }
        "/assets/default_pfp.jpg" => {
            return Ok(Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "image/jpeg")
                .header(header::CACHE_CONTROL, "public, max-age=604800")
                .body(Full::new(Bytes::from_static(DEFAULT_PFP_IMAGE)))?);
        }
        "/assets/logo_icon.png" => {
            return Ok(Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "image/png")
                .header(header::CACHE_CONTROL, "public, max-age=604800, immutable")
                .body(Full::new(Bytes::from_static(DAMUS_LOGO_ICON)))?);
        }
        "/" => {
            // Personal mode: `/` is the owner's index. Gateway keeps the
            // global home feed.
            return match app.config.owner() {
                Some(owner) => html::serve_index_html(app, owner, index_page::parse_before(query)),
                None => html::serve_home_feed(app),
            };
        }
        "/robots.txt" => {
            let body = sitemap::generate_robots_txt(&app.config.base_url);
            return Ok(Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
                .header(header::CACHE_CONTROL, "public, max-age=86400")
                .body(Full::new(Bytes::from(body)))?);
        }
        "/sitemap.xml" => match sitemap::generate_sitemap(&app.ndb, &app.config) {
            Ok(xml) => {
                return Ok(Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/xml; charset=utf-8")
                    .header(header::CACHE_CONTROL, "public, max-age=3600")
                    .body(Full::new(Bytes::from(xml)))?);
            }
            Err(err) => {
                error!("Failed to generate sitemap: {err}");
                return Ok(Response::builder()
                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                    .body(Full::new(Bytes::from("Failed to generate sitemap\n")))?);
            }
        },
        _ => {}
    }

    if let Some(feed) = feed_request(app, path) {
        return feed::serve_feed(app, feed.user, feed.format);
    }

    if let Some(response) = serve_user_index(app, path, query)? {
        return Ok(response);
    }

    if let Some(response) = serve_permalink(app, path).await? {
        return Ok(response);
    }

    let is_png = path.ends_with(".png");
    let is_json = path.ends_with(".json");
    let until = if is_png {
        4
    } else if is_json {
        5
    } else {
        0
    };

    let nip19 = match Nip19::from_bech32(&path[1..path.len() - until]) {
        Ok(nip19) => nip19,
        Err(_) => {
            return Ok(Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Full::new(Bytes::from("Invalid url\n")))?);
        }
    };

    // render_data is always returned, it just might be empty
    let mut render_data = {
        let txn = Transaction::new(&app.ndb)?;
        match render::get_render_data(&app.ndb, &txn, &nip19) {
            Err(_err) => {
                return Ok(Response::builder()
                    .status(StatusCode::BAD_REQUEST)
                    .body(Full::new(Bytes::from(
                        "nsecs are not supported, what were you thinking!?\n",
                    )))?);
            }
            Ok(render_data) => render_data,
        }
    };

    // Personal mode: the owner's profile is `/` and their notes live at
    // their permalinks, so send HTML visitors there. Images and JSON stay
    // on the bech32 URL.
    if !is_png && !is_json {
        if let Some(location) = owner_index(app, &nip19) {
            return redirect(&location);
        }
        if let Some(location) = owner_permalink(app, &render_data)? {
            return redirect(&location);
        }
    }

    if app.config.fetch_on_demand() {
        fetch_on_request(app, &nip19, &mut render_data).await?;
    } else if render_data.needs_note() {
        // Personal mode serves only what sync stored; a note it doesn't have
        // is simply not here.
        return note_not_found();
    }

    respond(app, &nip19, render_data, is_png, is_json)
}

/// A feed request: whose feed, in which format.
struct FeedRequest<'a> {
    user: &'a IndexedUser,
    format: feed::FeedFormat,
}

/// The feed `path` names: `/feed.xml` or `/feed.json` is the personal
/// owner's, `/{username}/feed.{xml,json}` a gateway user's. `None` for
/// anything else, which falls through (a gateway `/feed.xml` 404s).
fn feed_request<'a>(app: &'a Notecrumbs, path: &str) -> Option<FeedRequest<'a>> {
    let (dir, file) = path.rsplit_once('/')?;
    let format = feed::FeedFormat::from_file_name(file)?;
    let user = match dir {
        "" => app.config.owner(),
        prefix => {
            let name = prefix.strip_prefix('/').filter(|n| !n.contains('/'))?;
            app.config.user_by_prefix(Some(name))
        }
    }?;
    Some(FeedRequest { user, format })
}

/// Serve `/{username}` as that gateway user's index page. `Ok(None)` when
/// `path` isn't a single segment naming an indexed user, so the caller falls
/// through. `.png` serves the profile image; `.json` has no index form.
fn serve_user_index(
    app: &Notecrumbs,
    path: &str,
    query: Option<&str>,
) -> Result<Option<Response<Full<Bytes>>>, Error> {
    let Some(segment) = path.strip_prefix('/').filter(|s| !s.contains('/')) else {
        return Ok(None);
    };
    let (name, png, json) = if let Some(name) = segment.strip_suffix(".png") {
        (name, true, false)
    } else if let Some(name) = segment.strip_suffix(".json") {
        (name, false, true)
    } else {
        (segment, false, false)
    };
    if name.is_empty() {
        return Ok(None);
    }
    let Some(user) = app.config.user_by_prefix(Some(name)) else {
        return Ok(None);
    };

    if json {
        return note_not_found().map(Some);
    }
    if png {
        let profile_rd = {
            let txn = Transaction::new(&app.ndb)?;
            match app.ndb.get_profilekey_by_pubkey(&txn, &user.pubkey) {
                Ok(key) => ProfileRenderData::Profile(key),
                Err(_) => ProfileRenderData::Missing(user.pubkey),
            }
        };
        let render_data = RenderData::Profile(Some(profile_rd));
        let data = render::render_note(app, &render_data);
        return Ok(Some(
            Response::builder()
                .header(header::CONTENT_TYPE, "image/png")
                .status(StatusCode::OK)
                .body(Full::new(Bytes::from(data)))?,
        ));
    }
    html::serve_index_html(app, user, index_page::parse_before(query)).map(Some)
}

/// Serve `path` as an indexed user's permalink. `Ok(None)` when it isn't one
/// (not the permalink shape, or no indexed user under that prefix), so the
/// caller falls through to bech32 routing.
async fn serve_permalink(
    app: &Notecrumbs,
    path: &str,
) -> Result<Option<Response<Full<Bytes>>>, Error> {
    let Ok(decoded) = percent_encoding::percent_decode_str(path).decode_utf8() else {
        return Ok(None);
    };
    let Some(link) = permalink::parse_permalink(&decoded) else {
        return Ok(None);
    };
    let Some(user) = app.config.user_by_prefix(link.prefix) else {
        return Ok(None);
    };

    let (nip19, mut render_data) = {
        let txn = Transaction::new(&app.ndb)?;
        let key = match permalink::resolve(&app.ndb, &txn, &user.pubkey, &link) {
            Resolved::Found(key) => key,
            Resolved::Redirect(canonical) => {
                let suffix = if link.png { ".png" } else { "" };
                let location = format!("{}{suffix}", permalink::encode_path(&canonical));
                return redirect(&location).map(Some);
            }
            Resolved::NotFound => return note_not_found().map(Some),
        };
        let Ok(note) = app.ndb.get_note_by_key(&txn, key) else {
            return note_not_found().map(Some);
        };

        let profile_rd = match app.ndb.get_profilekey_by_pubkey(&txn, &user.pubkey) {
            Ok(profile_key) => ProfileRenderData::Profile(profile_key),
            Err(_) => ProfileRenderData::Missing(user.pubkey),
        };
        let render_data = RenderData::note(NoteRenderData::Note(key), Some(profile_rd));
        (nip19::relayless_nip19(&note), render_data)
    };

    if app.config.fetch_on_demand() {
        fetch_on_request(app, &nip19, &mut render_data).await?;
    }

    respond(app, &nip19, render_data, link.png, false).map(Some)
}

/// In personal mode, the index path when `nip19` is the owner's own npub or
/// nprofile: `/` already shows their profile and posts. Always `None` in
/// gateway mode.
fn owner_index(app: &Notecrumbs, nip19: &Nip19) -> Option<String> {
    let owner = app.config.owner()?;
    let pubkey = match nip19 {
        Nip19::Pubkey(pk) => pk.to_bytes(),
        Nip19::Profile(profile) => profile.public_key.to_bytes(),
        _ => return None,
    };
    (pubkey == owner.pubkey).then(|| match &owner.name {
        Some(name) => format!("/{name}"),
        None => "/".to_string(),
    })
}

/// In personal mode, the encoded permalink path of a stored note by the
/// owner, if `render_data` is one. Always `None` in gateway mode.
fn owner_permalink(app: &Notecrumbs, render_data: &RenderData) -> Result<Option<String>, Error> {
    let Some(owner) = app.config.owner() else {
        return Ok(None);
    };
    let Some(NoteRenderData::Note(key)) = render_data.note_render_data() else {
        return Ok(None);
    };
    let txn = Transaction::new(&app.ndb)?;
    let Ok(note) = app.ndb.get_note_by_key(&txn, *key) else {
        return Ok(None);
    };
    if note.pubkey() != &owner.pubkey {
        return Ok(None);
    }
    Ok(permalink::permalink_path(&note, owner.name.as_deref())
        .map(|path| permalink::encode_path(&path)))
}

fn redirect(location: &str) -> Result<Response<Full<Bytes>>, Error> {
    Ok(Response::builder()
        .status(StatusCode::MOVED_PERMANENTLY)
        .header(header::LOCATION, location)
        .body(Full::new(Bytes::new()))?)
}

fn note_not_found() -> Result<Response<Full<Bytes>>, Error> {
    Ok(Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Full::new(Bytes::from("Note not found\n")))?)
}

/// Render resolved data as a PNG, JSON or the HTML page.
fn respond(
    app: &Notecrumbs,
    nip19: &Nip19,
    render_data: RenderData,
    is_png: bool,
    is_json: bool,
) -> Result<Response<Full<Bytes>>, Error> {
    if is_png {
        let data = render::render_note(app, &render_data);

        Ok(Response::builder()
            .header(header::CONTENT_TYPE, "image/png")
            .status(StatusCode::OK)
            .body(Full::new(Bytes::from(data)))?)
    } else if is_json {
        match render_data {
            RenderData::Note(note_rd) => html::serve_note_json(app, &note_rd),
            RenderData::Profile(_profile_rd) => Ok(Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Full::new(Bytes::from("todo: profile json")))?),
        }
    } else {
        match render_data {
            RenderData::Note(note_rd) => html::serve_note_html(app, nip19, &note_rd),
            RenderData::Profile(profile_rd) => {
                html::serve_profile_html(app, nip19, profile_rd.as_ref())
            }
        }
    }
}

fn get_env_timeout() -> Duration {
    let timeout_env = std::env::var("TIMEOUT_MS").unwrap_or("2000".to_string());
    let timeout_ms: u64 = timeout_env.parse().unwrap_or(2000);
    Duration::from_millis(timeout_ms)
}

fn get_gradient() -> egui::ColorImage {
    use egui::{Color32, ColorImage};
    //use egui::pos2;
    use gradient::Gradient;

    //let gradient = Gradient::linear(Color32::LIGHT_GRAY, Color32::DARK_GRAY);
    //let size = pfp::PFP_SIZE as usize;
    //let radius = (pfp::PFP_SIZE as f32) / 2.0;
    //let center = pos2(radius, radius);

    let scol = [0x1C, 0x55, 0xFF];
    //let ecol = [0xFA, 0x0D, 0xD4];
    let mcol = [0x7F, 0x35, 0xAB];
    //let ecol = [0xFF, 0x0B, 0xD6];
    let ecol = [0xC0, 0x2A, 0xBE];

    // TODO: skia has r/b colors swapped for some reason, fix this
    let start_color = Color32::from_rgb(scol[2], scol[1], scol[0]);
    let mid_color = Color32::from_rgb(mcol[2], mcol[1], mcol[0]);
    let end_color = Color32::from_rgb(ecol[2], ecol[1], ecol[0]);

    let gradient = Gradient::linear_many(vec![start_color, mid_color, end_color]);
    let pixels = gradient.to_pixel_row();
    let width = pixels.len();
    let height = 1;

    ColorImage {
        size: [width, height],
        pixels,
    }
}

fn get_default_pfp() -> egui::ColorImage {
    let mut dyn_image =
        ::image::load_from_memory(DEFAULT_PFP_IMAGE).expect("failed to load embedded default pfp");
    pfp::process_pfp_bitmap(&mut dyn_image)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use tracing_subscriber;

    tracing_subscriber::fmt::init();

    let config = match Config::from_env() {
        Ok(config) => Arc::new(config),
        Err(e) => {
            eprintln!("notecrumbs: {e}");
            std::process::exit(2);
        }
    };
    info!(mode = ?config.mode, users = config.users.len(), "starting");

    let listener = TcpListener::bind(config.bind).await?;
    info!("Listening on {}", config.bind);

    let db_dir = config
        .db_dir
        .to_str()
        .ok_or("--db-dir must be valid UTF-8")?;
    std::fs::create_dir_all(db_dir)?;
    let ndb = Ndb::new(db_dir, &NdbConfig::new()).expect("ndb failed to open");
    let keys = Keys::generate();
    let timeout = get_env_timeout();
    let prometheus_handle = metrics_exporter_prometheus::PrometheusBuilder::new()
        .install_recorder()
        .expect("install prometheus recorder");
    let relays: Vec<&str> = config.relays.iter().map(String::as_str).collect();
    let relay_pool = Arc::new(RelayPool::new(keys.clone(), &relays).await?);
    spawn_relay_pool_metrics_logger(relay_pool.clone());
    // Index sync owns its own websockets (a nostrdb_net Session); without
    // indexed users nothing is opened. Context backfill subscribes to ndb
    // first, so it sees every note index sync brings in, and fetches
    // parents, quotes and profiles in every mode over its own nostrdb_net
    // connections; the relay pool is left to gateway request-time fetching.
    // Both honor relay rate limits through one shared backoff: a relay's
    // read budget is per client, not per caller.
    if !config.users.is_empty() {
        let backoff = RelayBackoff::new();
        let relays: Vec<nostr::RelayUrl> = config
            .relays
            .iter()
            .filter_map(|r| nostr::RelayUrl::parse(r).ok())
            .collect();
        backfill::spawn(ndb.clone(), relays, backoff.clone(), config.users.clone());
        index_sync::spawn(
            ndb.clone(),
            index_sync::SessionSubs {
                session: Session::new(ndb.clone()),
                backoff,
            },
            config.users.clone(),
            &config.relays,
        );
    }
    let app = Notecrumbs::new(ndb, config, keys, relay_pool, timeout, prometheus_handle);

    // We start a loop to continuously accept incoming connections
    loop {
        let (stream, _) = listener.accept().await?;

        // Use an adapter to access something implementing `tokio::io` traits as if they implement
        // `hyper::rt` IO traits.
        let io = TokioIo::new(stream);

        let app_copy = app.clone();

        // Spawn a tokio task to serve multiple connections concurrently
        tokio::task::spawn(async move {
            // Finally, we bind the incoming connection to our `hello` service
            if let Err(err) = http1::Builder::new()
                // `service_fn` converts our function in a `Service`
                .serve_connection(io, service_fn(|req| serve(&app_copy, req)))
                .await
            {
                println!("Error serving connection: {:?}", err);
            }
        });
    }
}

fn spawn_relay_pool_metrics_logger(pool: Arc<RelayPool>) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(60));
        loop {
            ticker.tick().await;
            let (stats, tracked) = pool.relay_stats().await;
            metrics::gauge!("relay_pool_known_relays", tracked as f64);
            info!(
                total_relays = tracked,
                ensure_calls = stats.ensure_calls,
                relays_added = stats.relays_added,
                connect_successes = stats.connect_successes,
                connect_failures = stats.connect_failures,
                "relay pool metrics snapshot"
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::nips::nip19::{Nip19Coordinate, Nip19Profile};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Helper: create a fresh DashMap wrapped in Arc for testing
    fn new_state_map() -> Arc<DashMap<[u8; 32], RefreshState>> {
        Arc::new(DashMap::new())
    }

    /// Helper: a test key (arbitrary 32 bytes)
    fn test_key(byte: u8) -> [u8; 32] {
        [byte; 32]
    }

    /// Helper: spawn a no-op task that completes immediately, tracking call count
    fn counting_task(
        counter: Arc<AtomicUsize>,
    ) -> impl FnOnce(Arc<DashMap<[u8; 32], RefreshState>>, [u8; 32]) -> tokio::task::JoinHandle<()>
    {
        move |state_map, key| {
            counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                state_map.insert(key, RefreshState::Completed(Instant::now()));
            })
        }
    }

    // ---------------------------------------------------------------
    // nip19_debounce_key tests
    // ---------------------------------------------------------------

    #[test]
    fn debounce_key_event_uses_event_id() {
        let event_id = EventId::all_zeros();
        let nip19 = Nip19::EventId(event_id);
        assert_eq!(nip19_debounce_key(&nip19), *event_id.as_bytes());
    }

    #[test]
    fn debounce_key_pubkey_uses_pubkey_bytes() {
        let keys = Keys::generate();
        let pk = keys.public_key();
        let nip19 = Nip19::Pubkey(pk);
        assert_eq!(nip19_debounce_key(&nip19), pk.to_bytes());
    }

    #[test]
    fn debounce_key_profile_uses_pubkey_bytes() {
        let keys = Keys::generate();
        let pk = keys.public_key();
        let nip19 = Nip19::Profile(Nip19Profile::new(pk, []));
        assert_eq!(nip19_debounce_key(&nip19), pk.to_bytes());
    }

    #[test]
    fn debounce_key_coordinate_is_deterministic() {
        use nostr::nips::nip01::Coordinate;
        let keys = Keys::generate();
        let coord =
            Coordinate::new(Kind::LongFormTextNote, keys.public_key()).identifier("test-article");
        let nip19 = Nip19::Coordinate(Nip19Coordinate::new(coord, []));
        let key1 = nip19_debounce_key(&nip19);
        let key2 = nip19_debounce_key(&nip19);
        assert_eq!(key1, key2);
    }

    #[test]
    fn debounce_key_different_coordinates_differ() {
        use nostr::nips::nip01::Coordinate;
        let keys = Keys::generate();
        let coord_a =
            Coordinate::new(Kind::LongFormTextNote, keys.public_key()).identifier("article-a");
        let coord_b =
            Coordinate::new(Kind::LongFormTextNote, keys.public_key()).identifier("article-b");
        let nip19_a = Nip19::Coordinate(Nip19Coordinate::new(coord_a, []));
        let nip19_b = Nip19::Coordinate(Nip19Coordinate::new(coord_b, []));
        assert_ne!(nip19_debounce_key(&nip19_a), nip19_debounce_key(&nip19_b));
    }

    // ---------------------------------------------------------------
    // try_spawn_debounced tests
    // ---------------------------------------------------------------

    #[tokio::test]
    async fn debounce_spawns_on_first_call() {
        let state = new_state_map();
        let counter = Arc::new(AtomicUsize::new(0));
        let key = test_key(1);

        let spawned = try_spawn_debounced(
            &state,
            key,
            Duration::from_secs(300),
            counting_task(counter.clone()),
        );

        assert!(spawned);
        assert_eq!(counter.load(Ordering::SeqCst), 1);
        // State should show InProgress (task may have completed already, but the
        // entry was set before the task ran)
        assert!(state.contains_key(&key));
    }

    #[tokio::test]
    async fn debounce_skips_while_in_progress() {
        let state = new_state_map();
        let key = test_key(2);

        // Insert a fake InProgress entry
        state.insert(
            key,
            RefreshState::InProgress {
                started: Instant::now(),
                handle: tokio::spawn(async {}).abort_handle(),
            },
        );

        let counter = Arc::new(AtomicUsize::new(0));
        let spawned = try_spawn_debounced(
            &state,
            key,
            Duration::from_secs(300),
            counting_task(counter.clone()),
        );

        assert!(!spawned);
        assert_eq!(counter.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn debounce_skips_recently_completed() {
        let state = new_state_map();
        let key = test_key(3);

        // Insert a Completed entry from just now
        state.insert(key, RefreshState::Completed(Instant::now()));

        let counter = Arc::new(AtomicUsize::new(0));
        let spawned = try_spawn_debounced(
            &state,
            key,
            Duration::from_secs(300),
            counting_task(counter.clone()),
        );

        assert!(!spawned);
        assert_eq!(counter.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn debounce_refreshes_after_interval_expires() {
        let state = new_state_map();
        let key = test_key(4);

        // Insert a Completed entry from "long ago" (past the interval)
        let old_time = Instant::now() - Duration::from_secs(600);
        state.insert(key, RefreshState::Completed(old_time));

        let counter = Arc::new(AtomicUsize::new(0));
        let spawned = try_spawn_debounced(
            &state,
            key,
            Duration::from_secs(300),
            counting_task(counter.clone()),
        );

        assert!(spawned);
        assert_eq!(counter.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn debounce_aborts_stuck_task_and_retries() {
        let state = new_state_map();
        let key = test_key(5);

        // Insert InProgress from >10 minutes ago (stuck)
        let stuck_time = Instant::now() - Duration::from_secs(11 * 60);
        let stuck_handle = tokio::spawn(async { std::future::pending::<()>().await });
        let abort_handle = stuck_handle.abort_handle();
        state.insert(
            key,
            RefreshState::InProgress {
                started: stuck_time,
                handle: abort_handle.clone(),
            },
        );

        let counter = Arc::new(AtomicUsize::new(0));
        let spawned = try_spawn_debounced(
            &state,
            key,
            Duration::from_secs(300),
            counting_task(counter.clone()),
        );

        assert!(spawned, "should retry after stuck task");
        assert_eq!(counter.load(Ordering::SeqCst), 1);
        // The old task should have been aborted — yield to let the runtime process it
        tokio::task::yield_now().await;
        assert!(stuck_handle.is_finished());
    }

    #[tokio::test]
    async fn debounce_does_not_abort_recent_in_progress() {
        let state = new_state_map();
        let key = test_key(6);

        // Insert InProgress from just now (not stuck)
        let handle = tokio::spawn(async { std::future::pending::<()>().await });
        state.insert(
            key,
            RefreshState::InProgress {
                started: Instant::now(),
                handle: handle.abort_handle(),
            },
        );

        let counter = Arc::new(AtomicUsize::new(0));
        let spawned = try_spawn_debounced(
            &state,
            key,
            Duration::from_secs(300),
            counting_task(counter.clone()),
        );

        assert!(!spawned);
        assert_eq!(counter.load(Ordering::SeqCst), 0);
        // The original task should NOT have been aborted
        assert!(!handle.is_finished());
        handle.abort(); // cleanup
    }

    #[tokio::test]
    async fn debounce_prunes_stale_entries_over_threshold() {
        let state = new_state_map();
        let old_time = Instant::now() - Duration::from_secs(600);
        let interval = Duration::from_secs(300);

        // Fill the map past the threshold with stale Completed entries
        for i in 0..(REFRESH_MAP_PRUNE_THRESHOLD + 50) {
            let mut key = [0u8; 32];
            key[0] = (i & 0xFF) as u8;
            key[1] = ((i >> 8) & 0xFF) as u8;
            state.insert(key, RefreshState::Completed(old_time));
        }

        assert!(state.len() > REFRESH_MAP_PRUNE_THRESHOLD);

        // The next call should trigger pruning
        let key = test_key(0xFF);
        let counter = Arc::new(AtomicUsize::new(0));
        try_spawn_debounced(&state, key, interval, counting_task(counter.clone()));

        // Stale entries should have been pruned (only the new one + any InProgress remain)
        assert!(
            state.len() < REFRESH_MAP_PRUNE_THRESHOLD,
            "state map should have been pruned, but has {} entries",
            state.len()
        );
    }

    #[tokio::test]
    async fn debounce_independent_keys_both_spawn() {
        let state = new_state_map();
        let key_a = test_key(0xAA);
        let key_b = test_key(0xBB);

        let counter = Arc::new(AtomicUsize::new(0));
        let spawned_a = try_spawn_debounced(
            &state,
            key_a,
            Duration::from_secs(300),
            counting_task(counter.clone()),
        );
        let spawned_b = try_spawn_debounced(
            &state,
            key_b,
            Duration::from_secs(300),
            counting_task(counter.clone()),
        );

        assert!(spawned_a);
        assert!(spawned_b);
        assert_eq!(counter.load(Ordering::SeqCst), 2);
    }

    // ---------------------------------------------------------------
    // run_inflight_deduplicated tests
    // ---------------------------------------------------------------

    #[tokio::test]
    async fn inflight_first_caller_runs_work_and_returns_true() {
        let inflight: Arc<DashMap<[u8; 32], watch::Receiver<bool>>> = Arc::new(DashMap::new());
        let key = test_key(0xCC);
        let work_count = Arc::new(AtomicUsize::new(0));

        let wc = work_count.clone();
        let was_fetcher = run_inflight_deduplicated(&inflight, key, || async move {
            wc.fetch_add(1, Ordering::SeqCst);
        })
        .await;

        assert!(was_fetcher);
        assert_eq!(work_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn inflight_concurrent_callers_only_run_work_once() {
        let inflight: Arc<DashMap<[u8; 32], watch::Receiver<bool>>> = Arc::new(DashMap::new());
        let key = test_key(0xDD);
        let work_count = Arc::new(AtomicUsize::new(0));

        // Use a channel to control when the fetcher's work completes,
        // so we can launch waiters while it's in progress
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();

        // Spawn the fetcher — it will block until we send on tx
        let inflight_c = inflight.clone();
        let wc = work_count.clone();
        let fetcher = tokio::spawn(async move {
            run_inflight_deduplicated(&inflight_c, key, || async move {
                wc.fetch_add(1, Ordering::SeqCst);
                rx.await.ok();
            })
            .await
        });

        // Yield to let fetcher start and insert its Notify
        tokio::task::yield_now().await;

        // Spawn 10 concurrent waiters that call the same function
        let mut waiters = Vec::new();
        for _ in 0..10 {
            let inflight_c = inflight.clone();
            let wc = work_count.clone();
            waiters.push(tokio::spawn(async move {
                run_inflight_deduplicated(&inflight_c, key, || async move {
                    wc.fetch_add(1, Ordering::SeqCst);
                })
                .await
            }));
        }

        // Yield to let waiters register
        tokio::task::yield_now().await;

        // Let the fetcher complete
        tx.send(()).unwrap();

        let fetcher_result = fetcher.await.unwrap();
        assert!(fetcher_result, "first caller should be the fetcher");

        for w in waiters {
            let was_fetcher = w.await.unwrap();
            assert!(!was_fetcher, "waiters should not have run work");
        }

        // Work closure should have executed exactly once
        assert_eq!(work_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn inflight_cleans_up_after_completion() {
        let inflight: Arc<DashMap<[u8; 32], watch::Receiver<bool>>> = Arc::new(DashMap::new());
        let key = test_key(0xEE);

        run_inflight_deduplicated(&inflight, key, || async {}).await;

        // The inflight entry should have been removed
        assert!(
            !inflight.contains_key(&key),
            "inflight entry should be cleaned up after work completes"
        );
    }

    #[tokio::test]
    async fn inflight_second_call_after_completion_runs_work_again() {
        let inflight: Arc<DashMap<[u8; 32], watch::Receiver<bool>>> = Arc::new(DashMap::new());
        let key = test_key(0xFF);
        let work_count = Arc::new(AtomicUsize::new(0));

        // First call
        let wc = work_count.clone();
        run_inflight_deduplicated(&inflight, key, || async move {
            wc.fetch_add(1, Ordering::SeqCst);
        })
        .await;

        // Second call — should run work again since inflight was cleaned up
        let wc = work_count.clone();
        let was_fetcher = run_inflight_deduplicated(&inflight, key, || async move {
            wc.fetch_add(1, Ordering::SeqCst);
        })
        .await;

        assert!(was_fetcher, "second call should be a fetcher, not a waiter");
        assert_eq!(work_count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn inflight_independent_keys_both_run_work() {
        let inflight: Arc<DashMap<[u8; 32], watch::Receiver<bool>>> = Arc::new(DashMap::new());
        let key_a = test_key(0xAA);
        let key_b = test_key(0xBB);
        let work_count = Arc::new(AtomicUsize::new(0));

        let wc = work_count.clone();
        let a = run_inflight_deduplicated(&inflight, key_a, || async move {
            wc.fetch_add(1, Ordering::SeqCst);
        })
        .await;

        let wc = work_count.clone();
        let b = run_inflight_deduplicated(&inflight, key_b, || async move {
            wc.fetch_add(1, Ordering::SeqCst);
        })
        .await;

        assert!(a);
        assert!(b);
        assert_eq!(work_count.load(Ordering::SeqCst), 2);
    }

    // ---- negative cache ----

    #[test]
    fn miss_is_remembered_until_it_expires() {
        let misses = DashMap::new();
        let key = test_key(1);
        assert!(!recently_missed(&misses, key));
        record_miss(&misses, key);
        assert!(recently_missed(&misses, key));

        let expired = test_key(2);
        misses.insert(expired, Instant::now() - MISS_TTL - Duration::from_secs(1));
        assert!(!recently_missed(&misses, expired));
    }

    #[test]
    fn record_miss_prunes_expired_misses_past_threshold() {
        let misses = DashMap::new();
        let old = Instant::now() - MISS_TTL - Duration::from_secs(1);
        for i in 0..=REFRESH_MAP_PRUNE_THRESHOLD {
            let mut key = [0u8; 32];
            key[..8].copy_from_slice(&(i as u64).to_le_bytes());
            misses.insert(key, old);
        }
        record_miss(&misses, test_key(0xff));
        assert_eq!(misses.len(), 1);
    }

    // ---- personal mode never fetches on request ----

    use crate::config::{IndexedUser, Mode};
    use nostr::nips::nip19::Nip19Event;

    /// A `Notecrumbs` over an empty temp nostrdb and a relay pool with no
    /// relays, so nothing a test does can reach the network. Personal mode
    /// gets a random owner.
    async fn test_app(mode: Mode, prefix: &str) -> Notecrumbs {
        let users = match mode {
            Mode::Personal => vec![IndexedUser {
                name: None,
                pubkey: Keys::generate().public_key().to_bytes(),
            }],
            Mode::Gateway => vec![],
        };
        test_app_with_users(mode, prefix, users).await
    }

    async fn test_app_with_users(mode: Mode, prefix: &str, users: Vec<IndexedUser>) -> Notecrumbs {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time went backwards")
            .as_nanos();
        let db_dir = std::path::PathBuf::from("target/test-dbs").join(format!("{prefix}-{nanos}"));
        std::fs::create_dir_all(&db_dir).expect("create test db dir");
        let ndb = Ndb::new(&db_dir.to_string_lossy(), &NdbConfig::new()).expect("open ndb");

        let config = Arc::new(Config {
            mode,
            base_url: "https://example.com".to_string(),
            bind: "127.0.0.1:0".parse().unwrap(),
            db_dir,
            relays: vec!["wss://relay.invalid".to_string()],
            users,
        });

        let keys = Keys::generate();
        let relay_pool = Arc::new(RelayPool::new(keys.clone(), &[]).await.expect("relay pool"));
        let prometheus_handle = metrics_exporter_prometheus::PrometheusBuilder::new()
            .build_recorder()
            .handle();
        Notecrumbs::new(
            ndb,
            config,
            keys,
            relay_pool,
            Duration::from_millis(500),
            prometheus_handle,
        )
    }

    async fn stream_calls(app: &Notecrumbs) -> u64 {
        app.relay_pool.relay_stats().await.0.stream_calls
    }

    fn unknown_nevent() -> String {
        let id = EventId::from_slice(&[7u8; 32]).unwrap();
        Nip19Event::new(id).to_bech32().unwrap()
    }

    #[tokio::test]
    async fn personal_unknown_note_is_404_without_touching_relays() {
        let app = test_app(Mode::Personal, "personal-404").await;
        for suffix in ["", ".png", ".json"] {
            let path = format!("/{}{suffix}", unknown_nevent());
            let resp = serve_path(&app, &path).await.expect("response");
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{path}");
        }
        assert_eq!(stream_calls(&app).await, 0);
    }

    #[tokio::test]
    async fn personal_unknown_profile_is_404_without_touching_relays() {
        let app = test_app(Mode::Personal, "personal-profile-404").await;
        let npub = Keys::generate().public_key().to_bech32().unwrap();
        let resp = serve_path(&app, &format!("/{npub}"))
            .await
            .expect("response");
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(stream_calls(&app).await, 0);
    }

    #[tokio::test]
    async fn personal_renders_stored_note_with_missing_author_profile() {
        let app = test_app(Mode::Personal, "personal-partial").await;
        let event = EventBuilder::text_note("already synced, author profile is not")
            .sign_with_keys(&Keys::generate())
            .expect("sign note");
        let id = event.id.to_bytes();
        let sub = app
            .ndb
            .subscribe(&[Filter::new().ids([&id]).build()])
            .expect("ndb subscribe");
        app.ndb
            .process_event(&event.as_json())
            .expect("ingest note");
        tokio::time::timeout(Duration::from_secs(5), app.ndb.wait_for_notes(sub, 1))
            .await
            .expect("note ingested before timeout")
            .expect("wait_for_notes");

        let nevent = Nip19Event::new(event.id).to_bech32().unwrap();
        let resp = serve_path(&app, &format!("/{nevent}"))
            .await
            .expect("response");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(stream_calls(&app).await, 0);
    }

    #[tokio::test]
    async fn gateway_unknown_note_still_fetches_on_request() {
        let app = test_app(Mode::Gateway, "gateway-fetch").await;
        let path = format!("/{}", unknown_nevent());
        // With no relays the fetch finds nothing; what matters is that it ran.
        let _ = tokio::time::timeout(Duration::from_secs(10), serve_path(&app, &path))
            .await
            .expect("gateway request finished");
        assert!(stream_calls(&app).await > 0);
    }

    // ---- permalinks ----

    /// 2024-01-01T12:00:00Z
    const NOON_JAN_1_2024: u64 = 1_704_110_400;

    fn sign_note(keys: &Keys, content: &str, created_at: u64) -> Event {
        EventBuilder::text_note(content)
            .custom_created_at(Timestamp::from(created_at))
            .sign_with_keys(keys)
            .expect("sign note")
    }

    async fn ingest(app: &Notecrumbs, event: &Event) {
        let id = event.id.to_bytes();
        let sub = app
            .ndb
            .subscribe(&[Filter::new().ids([&id]).build()])
            .expect("ndb subscribe");
        app.ndb.process_event(&event.as_json()).expect("ingest");
        tokio::time::timeout(Duration::from_secs(5), app.ndb.wait_for_notes(sub, 1))
            .await
            .expect("note ingested before timeout")
            .expect("wait_for_notes");
    }

    /// The unencoded permalink path of a stored event.
    fn stored_permalink(app: &Notecrumbs, event: &Event, prefix: Option<&str>) -> String {
        let txn = Transaction::new(&app.ndb).unwrap();
        let note = app.ndb.get_note_by_id(&txn, event.id.as_bytes()).unwrap();
        permalink::permalink_path(&note, prefix).unwrap()
    }

    async fn body_string(resp: Response<Full<Bytes>>) -> String {
        use http_body_util::BodyExt;
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    fn location(resp: &Response<Full<Bytes>>) -> &str {
        resp.headers()
            .get(header::LOCATION)
            .expect("Location header")
            .to_str()
            .unwrap()
    }

    async fn personal_app_with_owner(prefix: &str) -> (Notecrumbs, Keys) {
        let owner = Keys::generate();
        let users = vec![IndexedUser {
            name: None,
            pubkey: owner.public_key().to_bytes(),
        }];
        (
            test_app_with_users(Mode::Personal, prefix, users).await,
            owner,
        )
    }

    #[tokio::test]
    async fn personal_permalink_serves_note_with_canonical() {
        let (app, owner) = personal_app_with_owner("personal-permalink").await;
        let event = sign_note(&owner, "Hello permalink world", NOON_JAN_1_2024);
        ingest(&app, &event).await;
        let path = stored_permalink(&app, &event, None);
        assert!(
            path.starts_with("/2024/01/01/hello-permalink-world-"),
            "{path}"
        );

        let resp = serve_path(&app, &path).await.expect("response");
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_string(resp).await;
        let canonical = format!("https://example.com{path}");
        assert!(
            body.contains(&format!(r#"<link rel="canonical" href="{canonical}" />"#)),
            "{body}"
        );
        assert!(body.contains(&format!(
            r#"<meta property="og:url" content="{canonical}" />"#
        )));
        assert_eq!(stream_calls(&app).await, 0);
    }

    #[tokio::test]
    async fn personal_permalink_wrong_slug_redirects() {
        let (app, owner) = personal_app_with_owner("personal-permalink-301").await;
        let event = sign_note(&owner, "Hello permalink world", NOON_JAN_1_2024);
        ingest(&app, &event).await;
        let path = stored_permalink(&app, &event, None);
        let sid = permalink::short_id(event.id.as_bytes());

        let resp = serve_path(&app, &format!("/2024/01/01/old-words-{sid}"))
            .await
            .expect("response");
        assert_eq!(resp.status(), StatusCode::MOVED_PERMANENTLY);
        assert_eq!(location(&resp), path);

        let resp = serve_path(&app, &format!("/2024/01/01/old-words-{sid}.png"))
            .await
            .expect("response");
        assert_eq!(resp.status(), StatusCode::MOVED_PERMANENTLY);
        assert_eq!(location(&resp), format!("{path}.png"));
    }

    #[tokio::test]
    async fn personal_permalink_unknown_or_prefixed_is_404() {
        let (app, owner) = personal_app_with_owner("personal-permalink-404").await;
        let event = sign_note(&owner, "Hello permalink world", NOON_JAN_1_2024);
        ingest(&app, &event).await;
        let path = stored_permalink(&app, &event, None);

        for path in [
            "/2024/01/01/hello-permalink-world-zzzzzz".to_string(),
            "/2024/01/01/hello-permalink-world-000000".to_string(),
            // personal mode has no prefixes: falls through to bech32 and 404s
            format!("/jb55{path}"),
        ] {
            let resp = serve_path(&app, &path).await.expect("response");
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{path}");
        }
        assert_eq!(stream_calls(&app).await, 0);
    }

    #[tokio::test]
    async fn personal_permalink_non_ascii_slug_is_percent_encoded() {
        let (app, owner) = personal_app_with_owner("personal-permalink-utf8").await;
        let event = sign_note(&owner, "日本語のノート です", NOON_JAN_1_2024);
        ingest(&app, &event).await;
        let path = stored_permalink(&app, &event, None);
        let encoded = permalink::encode_path(&path);
        assert_ne!(path, encoded);

        // Requests arrive encoded; the canonical goes out encoded.
        let resp = serve_path(&app, &encoded).await.expect("response");
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_string(resp).await;
        assert!(body.contains(&format!(
            r#"<link rel="canonical" href="https://example.com{encoded}" />"#
        )));

        // A wrong-words request redirects to the encoded canonical.
        let sid = permalink::short_id(event.id.as_bytes());
        let resp = serve_path(&app, &format!("/2024/01/01/x-{sid}"))
            .await
            .expect("response");
        assert_eq!(location(&resp), encoded);
    }

    #[tokio::test]
    async fn personal_owner_bech32_html_redirects_to_permalink() {
        let (app, owner) = personal_app_with_owner("personal-bech32-301").await;
        let event = sign_note(&owner, "Hello permalink world", NOON_JAN_1_2024);
        ingest(&app, &event).await;
        let path = stored_permalink(&app, &event, None);
        let nevent = Nip19Event::new(event.id).to_bech32().unwrap();

        let resp = serve_path(&app, &format!("/{nevent}"))
            .await
            .expect("response");
        assert_eq!(resp.status(), StatusCode::MOVED_PERMANENTLY);
        assert_eq!(location(&resp), path);

        // JSON stays on the bech32 URL.
        let resp = serve_path(&app, &format!("/{nevent}.json"))
            .await
            .expect("response");
        assert_eq!(resp.status(), StatusCode::OK);

        // Someone else's stored note renders where it is.
        let other = sign_note(&Keys::generate(), "not the owner", NOON_JAN_1_2024);
        ingest(&app, &other).await;
        let other_nevent = Nip19Event::new(other.id).to_bech32().unwrap();
        let resp = serve_path(&app, &format!("/{other_nevent}"))
            .await
            .expect("response");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(stream_calls(&app).await, 0);
    }

    #[tokio::test]
    async fn gateway_indexed_user_permalinks_and_canonicals() {
        let jb55 = Keys::generate();
        let users = vec![IndexedUser {
            name: Some("jb55".to_string()),
            pubkey: jb55.public_key().to_bytes(),
        }];
        let app = test_app_with_users(Mode::Gateway, "gateway-permalink", users).await;
        let event = sign_note(&jb55, "Hello gateway world", NOON_JAN_1_2024);
        ingest(&app, &event).await;
        let path = stored_permalink(&app, &event, Some("jb55"));
        assert!(
            path.starts_with("/jb55/2024/01/01/hello-gateway-world-"),
            "{path}"
        );
        let canonical_tag = format!(r#"<link rel="canonical" href="https://example.com{path}" />"#);

        let resp = serve_path(&app, &path).await.expect("response");
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(body_string(resp).await.contains(&canonical_tag));

        // bech32 still renders in gateway mode, with the permalink canonical.
        let nevent = Nip19Event::new(event.id).to_bech32().unwrap();
        let resp = serve_path(&app, &format!("/{nevent}"))
            .await
            .expect("response");
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(body_string(resp).await.contains(&canonical_tag));

        // Unknown prefixes and prefix-less paths are not permalinks here.
        let unprefixed = path.trim_start_matches("/jb55").to_string();
        for other in [format!("/bob{unprefixed}"), unprefixed] {
            let resp = serve_path(&app, &other).await.expect("response");
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{other}");
        }
    }

    #[tokio::test]
    async fn canonical_url_for_non_indexed_author_is_relayless_note1() {
        let app = test_app(Mode::Personal, "canonical-other").await;
        let event = sign_note(&Keys::generate(), "someone else", NOON_JAN_1_2024);
        ingest(&app, &event).await;
        let txn = Transaction::new(&app.ndb).unwrap();
        let note = app.ndb.get_note_by_id(&txn, event.id.as_bytes()).unwrap();
        let note1 = event.id.to_bech32().unwrap();
        assert_eq!(
            html::canonical_url(&app.config, &note),
            format!("https://example.com/{note1}")
        );
    }

    #[tokio::test]
    async fn canonical_url_for_addressable_is_relayless_naddr() {
        let app = test_app(Mode::Personal, "canonical-naddr").await;
        let author = Keys::generate();
        let event = EventBuilder::long_form_text_note("body")
            .tag(Tag::identifier("my-post"))
            .sign_with_keys(&author)
            .expect("sign article");
        ingest(&app, &event).await;
        let txn = Transaction::new(&app.ndb).unwrap();
        let note = app.ndb.get_note_by_id(&txn, event.id.as_bytes()).unwrap();

        let url = html::canonical_url(&app.config, &note);
        let bech32 = url.strip_prefix("https://example.com/").expect(&url);
        match Nip19::from_bech32(bech32).expect("valid bech32") {
            Nip19::Coordinate(c) => {
                assert!(c.relays.is_empty());
                assert_eq!(c.coordinate.identifier, "my-post");
            }
            other => panic!("expected naddr, got {other:?}"),
        }
    }

    // ---- index pages ----

    /// The owner's posts for the index tests: three top-level notes, two
    /// replies and one article, one hour apart (article newest).
    async fn ingest_index_posts(app: &Notecrumbs, author: &Keys) {
        let parent = EventId::from_slice(&[1u8; 32]).unwrap();
        let mut events = Vec::new();
        for (i, content) in ["top one", "top two", "top three"].iter().enumerate() {
            events.push(sign_note(
                author,
                content,
                NOON_JAN_1_2024 + 3600 * i as u64,
            ));
        }
        for (i, content) in ["reply one", "reply two"].iter().enumerate() {
            events.push(
                EventBuilder::text_note(*content)
                    .tag(Tag::parse(["e", &parent.to_hex(), "", "root"]).unwrap())
                    .custom_created_at(Timestamp::from(NOON_JAN_1_2024 + 3600 * (3 + i as u64)))
                    .sign_with_keys(author)
                    .expect("sign reply"),
            );
        }
        events.push(
            EventBuilder::long_form_text_note("article body")
                .tag(Tag::identifier("my-post"))
                .tag(Tag::parse(["title", "My <Post>"]).unwrap())
                .tag(Tag::parse(["summary", "what it says"]).unwrap())
                .custom_created_at(Timestamp::from(NOON_JAN_1_2024 + 3600 * 5))
                .sign_with_keys(author)
                .expect("sign article"),
        );
        for event in &events {
            ingest(app, event).await;
        }
    }

    #[tokio::test]
    async fn personal_root_is_the_owner_index() {
        let (app, owner) = personal_app_with_owner("personal-index").await;
        ingest_index_posts(&app, &owner).await;

        let resp = serve_path(&app, "/").await.expect("response");
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_string(resp).await;
        assert!(body.contains(r#"<link rel="canonical" href="https://example.com/" />"#));
        assert!(!body.contains("reply one") && !body.contains("reply two"));
        assert!(!body.contains("Older posts"));
        // Escaped article title, then notes newest first.
        let at = |needle: &str| body.find(needle).unwrap_or_else(|| panic!("{needle}"));
        assert!(body.contains("My &lt;Post&gt;"));
        assert!(at("My &lt;Post&gt;") < at("top three"));
        assert!(at("top three") < at("top two"));
        assert!(at("top two") < at("top one"));
        // Notes link to their permalinks.
        assert!(body.contains("https://example.com/2024/01/01/top-one-"));

        // `before` drops everything at or after it; junk is ignored.
        let before = NOON_JAN_1_2024 + 3600;
        let resp = serve_path(&app, &format!("/?before={before}"))
            .await
            .expect("response");
        let body = body_string(resp).await;
        assert!(body.contains("top one") && !body.contains("top two"));
        assert!(!body.contains("My &lt;Post&gt;"));
        assert!(body.contains(&format!(
            r#"<link rel="canonical" href="https://example.com/?before={before}" />"#
        )));
        let resp = serve_path(&app, "/?before=junk").await.expect("response");
        assert!(body_string(resp).await.contains("top two"));
        assert_eq!(stream_calls(&app).await, 0);
    }

    #[tokio::test]
    async fn gateway_username_is_the_user_index() {
        let jb55 = Keys::generate();
        let users = vec![IndexedUser {
            name: Some("jb55".to_string()),
            pubkey: jb55.public_key().to_bytes(),
        }];
        let app = test_app_with_users(Mode::Gateway, "gateway-index", users).await;
        ingest_index_posts(&app, &jb55).await;

        let resp = serve_path(&app, "/jb55").await.expect("response");
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_string(resp).await;
        assert!(body.contains(r#"<link rel="canonical" href="https://example.com/jb55" />"#));
        assert!(body.contains("https://example.com/jb55/2024/01/01/top-one-"));
        assert!(!body.contains("reply one"));

        // The gateway `/` is still the global feed.
        let resp = serve_path(&app, "/").await.expect("response");
        assert!(!body_string(resp)
            .await
            .contains(r#"<link rel="canonical" href="https://example.com/jb55" />"#));

        let resp = serve_path(&app, "/jb55.png").await.expect("response");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "image/png");
        let resp = serve_path(&app, "/jb55.json").await.expect("response");
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // Names not in the users file are not index routes.
        let resp = serve_path(&app, "/bob").await.expect("response");
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn indexed_profile_canonical_is_the_index() {
        let jb55 = Keys::generate();
        let users = vec![IndexedUser {
            name: Some("jb55".to_string()),
            pubkey: jb55.public_key().to_bytes(),
        }];
        let app = test_app_with_users(Mode::Personal, "profile-canonical", users).await;
        let other = Keys::generate();
        for keys in [&jb55, &other] {
            let metadata = EventBuilder::metadata(&Metadata::new().name("someone"))
                .sign_with_keys(keys)
                .expect("sign metadata");
            ingest(&app, &metadata).await;
        }

        let profile_html = |keys: &Keys| {
            let pk = keys.public_key();
            let key = {
                let txn = Transaction::new(&app.ndb).unwrap();
                app.ndb
                    .get_profilekey_by_pubkey(&txn, &pk.to_bytes())
                    .unwrap()
            };
            html::serve_profile_html(
                &app,
                &Nip19::Pubkey(pk),
                Some(&ProfileRenderData::Profile(key)),
            )
            .expect("profile html")
        };
        let jb55_body = body_string(profile_html(&jb55)).await;
        assert!(jb55_body.contains(r#"<link rel="canonical" href="https://example.com/jb55" />"#));
        let other_npub = other.public_key().to_bech32().unwrap();
        let other_body = body_string(profile_html(&other)).await;
        assert!(other_body.contains(&format!(
            r#"<link rel="canonical" href="https://example.com/{other_npub}" />"#
        )));
    }

    #[tokio::test]
    async fn profile_feed_marks_replies() {
        let (app, owner) = personal_app_with_owner("profile-replies").await;
        let alice = Keys::generate();
        for (keys, name) in [(&owner, "owner"), (&alice, "alice")] {
            let metadata = EventBuilder::metadata(&Metadata::new().name(name))
                .sign_with_keys(keys)
                .expect("sign metadata");
            ingest(&app, &metadata).await;
        }
        let parent = sign_note(&alice, "a note of alice's", NOON_JAN_1_2024);
        let missing = sign_note(&alice, "never synced", NOON_JAN_1_2024);
        let reply_to = |to: &Event, content: &str| {
            EventBuilder::text_note(content)
                .tags([Tag::parse(["e", &to.id.to_hex(), "", "root"]).unwrap()])
                .custom_created_at(Timestamp::from(NOON_JAN_1_2024 + 60))
                .sign_with_keys(&owner)
                .expect("sign reply")
        };
        let known = reply_to(&parent, "replying to alice");
        let unknown = reply_to(&missing, "replying to a missing note");
        let top = sign_note(&owner, "a top-level note", NOON_JAN_1_2024 + 120);
        for event in [&parent, &known, &unknown, &top] {
            ingest(&app, event).await;
        }

        let key = {
            let txn = Transaction::new(&app.ndb).unwrap();
            app.ndb
                .get_profilekey_by_pubkey(&txn, &owner.public_key().to_bytes())
                .unwrap()
        };
        let body = body_string(
            html::serve_profile_html(
                &app,
                &Nip19::Pubkey(owner.public_key()),
                Some(&ProfileRenderData::Profile(key)),
            )
            .expect("profile html"),
        )
        .await;

        let link = |event: &Event| format!("https://example.com/{}", event.id.to_bech32().unwrap());
        assert!(body.contains(&format!(
            r#"Replying to <a href="{}">@alice</a>"#,
            link(&parent)
        )));
        // The parent isn't in nostrdb: still a reply, linked by id.
        assert!(body.contains(&format!(
            r#"Replying to <a href="{}">a note</a>"#,
            link(&missing)
        )));
        // Only the two replies get the line, not the top-level note.
        assert_eq!(body.matches(r#"class="damus-feed-reply""#).count(), 2);
    }

    const NOINDEX: &str = r#"<meta name="robots" content="noindex" />"#;

    /// The HTML of a stored note, requested by nevent.
    async fn note_page(app: &Notecrumbs, event: &Event) -> String {
        let nevent = Nip19Event::new(event.id).to_bech32().unwrap();
        let resp = serve_path(app, &format!("/{nevent}"))
            .await
            .expect("response");
        assert_eq!(resp.status(), StatusCode::OK);
        body_string(resp).await
    }

    #[tokio::test]
    async fn personal_noindexes_other_peoples_pages_only() {
        let (app, owner) = personal_app_with_owner("noindex-personal").await;
        let stranger = Keys::generate();
        let mine = sign_note(&owner, "my own note", NOON_JAN_1_2024);
        let theirs = sign_note(&stranger, "a reply to you", NOON_JAN_1_2024);
        for event in [&mine, &theirs] {
            ingest(&app, event).await;
        }
        for keys in [&owner, &stranger] {
            let metadata = EventBuilder::metadata(&Metadata::new().name("someone"))
                .sign_with_keys(keys)
                .expect("sign metadata");
            ingest(&app, &metadata).await;
        }

        // The owner's note over the bech32 route redirects to its
        // permalink, so check the permalink page.
        let resp = serve_path(&app, &stored_permalink(&app, &mine, None))
            .await
            .expect("response");
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(!body_string(resp).await.contains(NOINDEX));
        assert!(note_page(&app, &theirs).await.contains(NOINDEX));

        let profile_html = |keys: &Keys| {
            let pk = keys.public_key();
            let key = {
                let txn = Transaction::new(&app.ndb).unwrap();
                app.ndb
                    .get_profilekey_by_pubkey(&txn, &pk.to_bytes())
                    .unwrap()
            };
            html::serve_profile_html(
                &app,
                &Nip19::Pubkey(pk),
                Some(&ProfileRenderData::Profile(key)),
            )
            .expect("profile html")
        };
        assert!(!body_string(profile_html(&owner)).await.contains(NOINDEX));
        assert!(body_string(profile_html(&stranger)).await.contains(NOINDEX));

        let resp = serve_path(&app, "/").await.expect("response");
        assert!(!body_string(resp).await.contains(NOINDEX));
    }

    #[tokio::test]
    async fn gateway_never_noindexes() {
        let app = test_app(Mode::Gateway, "noindex-gateway").await;
        let event = sign_note(&Keys::generate(), "anyone", NOON_JAN_1_2024);
        ingest(&app, &event).await;
        assert!(!note_page(&app, &event).await.contains(NOINDEX));
    }

    // ---- Atom feeds ----

    /// The `<entry>` elements of a feed as (title, link) pairs, in order.
    fn feed_entries(xml: &str) -> Vec<(String, String)> {
        let doc = roxmltree::Document::parse(xml).expect("feed parses as XML");
        doc.root_element()
            .children()
            .filter(|n| n.has_tag_name("entry"))
            .map(|entry| {
                let title = entry
                    .children()
                    .find(|n| n.has_tag_name("title"))
                    .and_then(|n| n.text())
                    .unwrap_or_default()
                    .to_string();
                let link = entry
                    .children()
                    .find(|n| n.has_tag_name("link"))
                    .and_then(|n| n.attribute("href"))
                    .unwrap_or_default()
                    .to_string();
                (title, link)
            })
            .collect()
    }

    #[tokio::test]
    async fn personal_feed_lists_the_index_posts() {
        let (app, owner) = personal_app_with_owner("personal-feed").await;
        ingest_index_posts(&app, &owner).await;
        ingest(
            &app,
            &sign_note(
                &owner,
                "escape <b>me</b> & ]]> please",
                NOON_JAN_1_2024 - 60,
            ),
        )
        .await;

        let resp = serve_path(&app, "/feed.xml").await.expect("response");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()[header::CONTENT_TYPE],
            "application/atom+xml; charset=utf-8"
        );
        let xml = body_string(resp).await;
        assert!(!xml.contains("]]>"), "{xml}");
        // The owner's feed is titled as the site; its author is the person.
        assert!(
            xml.contains("<title>nostrich&apos;s nostr notes</title>"),
            "{xml}"
        );
        assert!(xml.contains("<author><name>nostrich</name>"), "{xml}");
        assert!(!xml.contains("reply one") && !xml.contains("reply two"));
        assert!(xml.contains(
            r#"<link rel="self" type="application/atom+xml" href="https://example.com/feed.xml"/>"#
        ));
        assert!(
            xml.contains(r#"<link rel="alternate" type="text/html" href="https://example.com/"/>"#)
        );

        let entries = feed_entries(&xml);
        let titles: Vec<&str> = entries.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(
            titles,
            [
                "My <Post>",
                "top three",
                "top two",
                "top one",
                "escape <b>me</b> & ]]> please"
            ]
        );
        assert_eq!(entries[0].1, "https://example.com/2024/01/01/my-post");
        for (_, link) in &entries[1..] {
            assert!(
                link.starts_with("https://example.com/2024/01/01/"),
                "{link}"
            );
        }

        // The feed is linked from the index and from the owner's post pages.
        let alternate = r#"<link rel="alternate" type="application/atom+xml" title="nostrich's nostr notes" href="https://example.com/feed.xml" />"#;
        let resp = serve_path(&app, "/").await.expect("response");
        assert!(body_string(resp).await.contains(alternate));
        let post_path = entries[1].1.strip_prefix("https://example.com").unwrap();
        let resp = serve_path(&app, post_path).await.expect("response");
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(body_string(resp).await.contains(alternate));
        assert_eq!(stream_calls(&app).await, 0);
    }

    #[tokio::test]
    async fn gateway_feed_is_per_username() {
        let jb55 = Keys::generate();
        let users = vec![IndexedUser {
            name: Some("jb55".to_string()),
            pubkey: jb55.public_key().to_bytes(),
        }];
        let app = test_app_with_users(Mode::Gateway, "gateway-feed", users).await;
        ingest_index_posts(&app, &jb55).await;

        let resp = serve_path(&app, "/jb55/feed.xml").await.expect("response");
        assert_eq!(resp.status(), StatusCode::OK);
        let xml = body_string(resp).await;
        assert!(xml.contains("<id>https://example.com/jb55/feed.xml</id>"));
        // A gateway feed has no owner's site: it is titled by the author.
        assert!(xml.contains("<title>nostrich</title>"), "{xml}");
        let entries = feed_entries(&xml);
        assert_eq!(entries.len(), 4);
        for (_, link) in &entries {
            assert!(
                link.starts_with("https://example.com/jb55/2024/01/01/"),
                "{link}"
            );
        }

        let resp = serve_path(&app, "/jb55").await.expect("response");
        assert!(body_string(resp)
            .await
            .contains(r#"href="https://example.com/jb55/feed.xml" />"#));

        // Gateway has no root feed, and only listed names have one.
        for path in ["/feed.xml", "/bob/feed.xml", "/a/jb55/feed.xml"] {
            let resp = serve_path(&app, path).await.expect("response");
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{path}");
        }
    }

    #[tokio::test]
    async fn feed_caps_at_feed_size() {
        let (app, owner) = personal_app_with_owner("feed-cap").await;
        for i in 0..(feed::FEED_SIZE as u64 + 5) {
            ingest(
                &app,
                &sign_note(&owner, &format!("n{i}"), NOON_JAN_1_2024 + i),
            )
            .await;
        }
        let resp = serve_path(&app, "/feed.xml").await.expect("response");
        let entries = feed_entries(&body_string(resp).await);
        assert_eq!(entries.len(), feed::FEED_SIZE);
        assert_eq!(entries[0].0, format!("n{}", feed::FEED_SIZE + 4));
        assert_eq!(entries.last().unwrap().0, "n5");
    }

    // ---- JSON feeds ----

    async fn body_json(resp: Response<Full<Bytes>>) -> serde_json::Value {
        let body = body_string(resp).await;
        serde_json::from_str(&body).unwrap_or_else(|err| panic!("{err}: {body}"))
    }

    /// The JSON Feed lists exactly the Atom feed's posts, as permalinks, and
    /// carries each one's event and parsed blocks, readable cross-origin.
    #[tokio::test]
    async fn personal_json_feed_mirrors_the_atom_feed() {
        let (app, owner) = personal_app_with_owner("personal-json-feed").await;
        ingest_index_posts(&app, &owner).await;
        let alice = Keys::generate();
        let alice_profile = EventBuilder::metadata(
            &Metadata::new()
                .name("alice")
                .picture(Url::parse("https://example.com/alice.jpg").unwrap()),
        )
        .sign_with_keys(&alice)
        .expect("sign metadata");
        ingest(&app, &alice_profile).await;
        let alice_npub = alice.public_key().to_bech32().unwrap();
        let quoted = sign_note(&owner, "quoted post", NOON_JAN_1_2024 - 120);
        ingest(&app, &quoted).await;
        let quoted_note1 = quoted.id.to_bech32().unwrap();
        let mentioner = sign_note(
            &owner,
            &format!("hi nostr:{alice_npub} see https://example.com/x nostr:{quoted_note1}"),
            NOON_JAN_1_2024 - 60,
        );
        ingest(&app, &mentioner).await;

        let resp = serve_path(&app, "/feed.json").await.expect("response");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()[header::CONTENT_TYPE],
            "application/feed+json; charset=utf-8"
        );
        assert_eq!(resp.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        let feed = body_json(resp).await;
        assert_eq!(feed["version"], "https://jsonfeed.org/version/1.1");
        assert_eq!(feed["title"], "nostrich's nostr notes");
        assert_eq!(feed["home_page_url"], "https://example.com/");
        assert_eq!(feed["feed_url"], "https://example.com/feed.json");
        assert_eq!(feed["authors"][0]["name"], "nostrich");

        // The same posts as the Atom feed, newest first, no replies.
        let resp = serve_path(&app, "/feed.xml").await.expect("response");
        assert_eq!(resp.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        let atom_links: Vec<String> = feed_entries(&body_string(resp).await)
            .into_iter()
            .map(|(_, link)| link)
            .collect();
        let items = feed["items"].as_array().expect("items");
        let urls: Vec<&str> = items.iter().map(|i| i["url"].as_str().unwrap()).collect();
        assert_eq!(urls, atom_links);
        assert_eq!(urls.len(), 6);
        assert_eq!(urls[0], "https://example.com/2024/01/01/my-post");
        for item in items {
            let url = item["url"].as_str().unwrap();
            assert!(url.starts_with("https://example.com/2024/01/01/"), "{url}");
            assert_eq!(item["id"], item["url"]);
            assert!(!item["content_text"].as_str().unwrap().contains("reply"));
            assert!(item["_nostr"]["blocks"].is_array(), "{item}");
        }
        let published: Vec<&str> = items
            .iter()
            .map(|i| i["date_published"].as_str().unwrap())
            .collect();
        assert!(published.windows(2).all(|w| w[0] >= w[1]), "{published:?}");
        // Articles are titled; notes, per JSON Feed's microblog convention,
        // are not.
        assert_eq!(items[0]["title"], "My <Post>");
        assert_eq!(items[0]["summary"], "what it says");
        assert!(items[1].get("title").is_none(), "{}", items[1]);
        assert_eq!(items[1]["content_text"], "top three");
        assert_eq!(items[1]["date_published"], "2024-01-01T14:00:00Z");

        // The note with mentions: its event, and blocks a client can render
        // without another request.
        let item = &items[4];
        assert_eq!(item["_nostr"]["event"]["id"], mentioner.id.to_hex());
        assert_eq!(item["content_text"], mentioner.content);
        let quoted_url = format!(
            "https://example.com{}",
            permalink::encode_path(&stored_permalink(&app, &quoted, None))
        );
        assert_eq!(items[5]["url"], quoted_url.as_str());
        let alice_href = format!("https://example.com/{alice_npub}");
        let expected = serde_json::json!([
            {"text": "hi "},
            {
                "mention": alice_npub,
                "type": "profile",
                "pubkey": alice.public_key().to_hex(),
                "name": "alice",
                "picture": "https://example.com/alice.jpg",
                "href": alice_href,
            },
            {"text": " see "},
            {"url": "https://example.com/x"},
            {"text": " "},
            {
                "mention": quoted_note1,
                "type": "note",
                "id": quoted.id.to_hex(),
                "href": quoted_url,
            },
        ]);
        assert_eq!(item["_nostr"]["blocks"], expected);
        // Its HTML links the mention absolutely, for readers off-site.
        let html = item["content_html"].as_str().unwrap();
        assert!(html.contains(&format!(r#"href="{alice_href}""#)), "{html}");

        // The per-note JSON has the same blocks, also readable cross-origin.
        let nevent = Nip19Event::new(mentioner.id).to_bech32().unwrap();
        let resp = serve_path(&app, &format!("/{nevent}.json"))
            .await
            .expect("response");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        let note_json = body_json(resp).await;
        assert_eq!(note_json["parsed_content"], expected);
        assert_eq!(note_json["note"]["id"], mentioner.id.to_hex());

        // Pages advertise it beside the Atom feed.
        let resp = serve_path(&app, "/").await.expect("response");
        assert!(body_string(resp).await.contains(
            r#"<link rel="alternate" type="application/feed+json" title="nostrich's nostr notes" href="https://example.com/feed.json" />"#
        ));
        assert_eq!(stream_calls(&app).await, 0);
    }

    /// NIP-18 writes a quote twice, as a `q` tag and as an inline `nostr:`
    /// mention. The index and the note's own page embed it once.
    #[tokio::test]
    async fn quote_in_q_tag_and_content_is_embedded_once() {
        let (app, owner) = personal_app_with_owner("personal-quote-once").await;
        let quoted = sign_note(&Keys::generate(), "the quoted post", NOON_JAN_1_2024 - 60);
        ingest(&app, &quoted).await;
        // Each form hints its own relay, as clients write them.
        let nevent = Nip19Event::new(quoted.id)
            .relays([nostr::RelayUrl::parse("wss://a.example.com").unwrap()])
            .to_bech32()
            .unwrap();
        let quoter = EventBuilder::text_note(format!("look\n\nnostr:{nevent}"))
            .tag(Tag::parse(["q", &quoted.id.to_hex(), "wss://b.example.com/"]).unwrap())
            .custom_created_at(Timestamp::from(NOON_JAN_1_2024))
            .sign_with_keys(&owner)
            .expect("sign quote");
        ingest(&app, &quoter).await;

        let permalink = permalink::encode_path(&stored_permalink(&app, &quoter, None));
        for path in ["/", permalink.as_str()] {
            let resp = serve_path(&app, path).await.expect("response");
            assert_eq!(resp.status(), StatusCode::OK, "{path}");
            let embeds = body_string(resp)
                .await
                .matches(r#"<div class="damus-embedded-quote-header">"#)
                .count();
            assert_eq!(embeds, 1, "{path}");
        }
    }

    /// Personal mode never fetches, so a mention of something nostrdb lacks
    /// has no `href`.
    #[tokio::test]
    async fn personal_json_feed_omits_hrefs_it_cannot_serve() {
        let (app, owner) = personal_app_with_owner("personal-json-unknown").await;
        let stranger = Keys::generate().public_key().to_bech32().unwrap();
        let missing = EventId::from_slice(&[7u8; 32])
            .unwrap()
            .to_bech32()
            .unwrap();
        let note = sign_note(
            &owner,
            &format!("nostr:{stranger} nostr:{missing}"),
            NOON_JAN_1_2024,
        );
        ingest(&app, &note).await;

        let feed = body_json(serve_path(&app, "/feed.json").await.expect("response")).await;
        let blocks = feed["items"][0]["_nostr"]["blocks"]
            .as_array()
            .expect("blocks")
            .clone();
        let mentions: Vec<&serde_json::Value> = blocks
            .iter()
            .filter(|b| b.get("mention").is_some())
            .collect();
        assert_eq!(mentions.len(), 2, "{blocks:?}");
        assert_eq!(mentions[0]["mention"], stranger.as_str());
        assert_eq!(mentions[0]["type"], "profile");
        assert_eq!(mentions[1]["type"], "note");
        for mention in mentions {
            assert!(mention.get("href").is_none(), "{mention}");
            assert!(mention.get("name").is_none(), "{mention}");
        }
        assert_eq!(stream_calls(&app).await, 0);
    }

    #[tokio::test]
    async fn gateway_json_feed_is_per_username() {
        let jb55 = Keys::generate();
        let users = vec![IndexedUser {
            name: Some("jb55".to_string()),
            pubkey: jb55.public_key().to_bytes(),
        }];
        let app = test_app_with_users(Mode::Gateway, "gateway-json-feed", users).await;
        ingest_index_posts(&app, &jb55).await;

        let resp = serve_path(&app, "/jb55/feed.json").await.expect("response");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        let feed = body_json(resp).await;
        assert_eq!(feed["title"], "nostrich");
        assert_eq!(feed["home_page_url"], "https://example.com/jb55");
        assert_eq!(feed["feed_url"], "https://example.com/jb55/feed.json");
        let items = feed["items"].as_array().expect("items");
        assert_eq!(items.len(), 4);
        for item in items {
            let url = item["url"].as_str().unwrap();
            assert!(
                url.starts_with("https://example.com/jb55/2024/01/01/"),
                "{url}"
            );
        }

        for path in ["/feed.json", "/bob/feed.json", "/a/jb55/feed.json"] {
            let resp = serve_path(&app, path).await.expect("response");
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{path}");
        }
    }

    // ---- site chrome: Damus on the gateway, the owner in personal mode ----

    /// Strings only the Damus gateway chrome carries.
    const DAMUS_BRANDING: &[&str] = &[
        "Open in Damus",
        "logo_icon.png",
        r#"og:site_name" content="Damus""#,
        "@damus<",
        "#bd66ff",
        "data-damus-cta",
        "apps.apple.com",
    ];

    /// `body` is a personal page of the owner named "owner": no Damus
    /// branding, "owner's nostr notes" as the site, links home and to their
    /// feed.
    fn assert_personal_chrome(body: &str, page: &str) {
        for brand in DAMUS_BRANDING {
            assert!(!body.contains(brand), "{page} carries {brand:?}");
        }
        assert!(
            body.contains(r#"<meta property="og:site_name" content="owner's nostr notes" />"#),
            "{page} site name"
        );
        assert!(body.contains("nc-personal"), "{page} body class");
        assert!(
            body.contains(
                r#"<span class="nc-brand-name">owner<span class="nc-dot">.</span></span>"#
            ),
            "{page} top-bar name"
        );
        for href in ["https://example.com/", "https://example.com/feed.xml"] {
            assert!(
                body.contains(&format!(r#"href="{href}""#)),
                "{page} links {href}"
            );
        }
    }

    /// Gateway pages keep the Damus chrome: logo, CTA, site name and colour.
    #[tokio::test]
    async fn gateway_pages_keep_damus_branding() {
        let jb55 = Keys::generate();
        let users = vec![IndexedUser {
            name: Some("jb55".to_string()),
            pubkey: jb55.public_key().to_bytes(),
        }];
        let app = test_app_with_users(Mode::Gateway, "gateway-branding", users).await;
        let metadata = EventBuilder::metadata(&Metadata::new().name("jb55"))
            .sign_with_keys(&jb55)
            .expect("sign metadata");
        let note = sign_note(&jb55, "Hello gateway world", NOON_JAN_1_2024);
        ingest(&app, &metadata).await;
        ingest(&app, &note).await;

        let home = body_string(serve_path(&app, "/").await.expect("/")).await;
        let index = body_string(serve_path(&app, "/jb55").await.expect("/jb55")).await;
        let key = {
            let txn = Transaction::new(&app.ndb).unwrap();
            app.ndb
                .get_profilekey_by_pubkey(&txn, &jb55.public_key().to_bytes())
                .unwrap()
        };
        let profile = body_string(
            html::serve_profile_html(
                &app,
                &Nip19::Pubkey(jb55.public_key()),
                Some(&ProfileRenderData::Profile(key)),
            )
            .expect("profile html"),
        )
        .await;
        let note = note_page(&app, &note).await;

        for (page, body) in [
            ("/", &home),
            ("/jb55", &index),
            ("profile", &profile),
            ("note", &note),
        ] {
            for brand in [
                "Open in Damus",
                "logo_icon.png",
                r#"og:site_name" content="Damus""#,
                "#bd66ff",
            ] {
                assert!(body.contains(brand), "{page} lost {brand:?}");
            }
            assert!(
                !body.contains("nc-personal"),
                "{page} wears personal chrome"
            );
        }
        for (page, body) in [("/", &home), ("/jb55", &index), ("profile", &profile)] {
            assert!(
                body.contains("damus-nav-account"),
                "{page} lost the account chip"
            );
        }
        assert!(note.contains("damus-logo-link"));
        assert!(profile.contains("<title>jb55 on nostr</title>"));
    }

    // ---- end to end: personal mode ----

    /// Every route personal mode serves, against one seeded database: the
    /// owner's profile, two top-level notes, a reply and an article, plus a
    /// stranger's reply to the owner. Nothing may touch a relay.
    #[tokio::test]
    async fn personal_mode_end_to_end() {
        let (app, owner) = personal_app_with_owner("personal-e2e").await;
        let stranger = Keys::generate();

        let profile = EventBuilder::metadata(
            &Metadata::new()
                .name("owner")
                .banner(Url::parse("https://example.com/banner.jpg").unwrap()),
        )
        .sign_with_keys(&owner)
        .expect("sign metadata");
        let first = sign_note(&owner, "First post on the blog", NOON_JAN_1_2024);
        let second = sign_note(&owner, "Second post on the blog", NOON_JAN_1_2024 + 3600);
        let reply = EventBuilder::text_note("an owner reply")
            .tag(
                Tag::parse([
                    "e",
                    &EventId::from_slice(&[1u8; 32]).unwrap().to_hex(),
                    "",
                    "root",
                ])
                .unwrap(),
            )
            .custom_created_at(Timestamp::from(NOON_JAN_1_2024 + 2 * 3600))
            .sign_with_keys(&owner)
            .expect("sign reply");
        let article = EventBuilder::long_form_text_note("article body")
            .tag(Tag::identifier("my-article"))
            .tag(Tag::parse(["title", "My Article"]).unwrap())
            .custom_created_at(Timestamp::from(NOON_JAN_1_2024 + 3 * 3600))
            .sign_with_keys(&owner)
            .expect("sign article");
        let stranger_reply = EventBuilder::text_note("a stranger replies")
            .tag(Tag::parse(["e", &first.id.to_hex(), "", "root"]).unwrap())
            .tag(Tag::public_key(owner.public_key()))
            .custom_created_at(Timestamp::from(NOON_JAN_1_2024 + 4 * 3600))
            .sign_with_keys(&stranger)
            .expect("sign stranger reply");
        for event in [&profile, &first, &second, &reply, &article, &stranger_reply] {
            ingest(&app, event).await;
        }
        let base = "https://example.com";
        let first_path = stored_permalink(&app, &first, None);
        let second_path = stored_permalink(&app, &second, None);
        let article_path = stored_permalink(&app, &article, None);
        assert_eq!(article_path, "/2024/01/01/my-article");

        // `/` is the owner's blog: the three top-level posts, no reply.
        let resp = serve_path(&app, "/").await.expect("/");
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_string(resp).await;
        for path in [&first_path, &second_path, &article_path] {
            assert!(body.contains(&format!("{base}{path}")), "/ lists {path}");
        }
        assert!(!body.contains("an owner reply"));
        assert!(!body.contains("a stranger replies"));
        assert!(body.contains(&format!(
            r#"<link rel="alternate" type="application/atom+xml" title="owner's nostr notes" href="{base}/feed.xml" />"#
        )));

        // Every page wears the owner's chrome, not the gateway's.
        let owner_npub = owner.public_key().to_bech32().unwrap();
        assert_personal_chrome(&body, "/");
        assert!(body.contains("<title>owner's nostr notes</title>"));
        // The masthead still names the person, not the site.
        assert!(body
            .contains(r#"<h1 class="nc-masthead-name">owner<span class="nc-dot">.</span></h1>"#));
        assert!(body.contains(r#"<p class="nc-label">notes</p>"#));
        assert!(body.contains(r#"class="nc-masthead""#));
        // The journal heads the day's posts with their permalink date.
        assert!(body.contains(r#"<time datetime="2024-01-01">"#));
        assert_eq!(body.matches(r#"<section class="nc-day">"#).count(), 1);
        assert!(body.contains(r#"<img src="https://example.com/banner.jpg" alt="" />"#));

        // A permalink is its own canonical.
        let resp = serve_path(&app, &first_path).await.expect("permalink");
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_string(resp).await;
        assert!(body.contains(&format!(
            r#"<link rel="canonical" href="{base}{first_path}" />"#
        )));
        assert_personal_chrome(&body, "permalink");
        assert!(body.contains("<title>First post on the blog · owner's nostr notes</title>"));

        let resp = serve_path(&app, &article_path).await.expect("article");
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_string(resp).await;
        assert_personal_chrome(&body, "article");
        assert!(body.contains("<title>My Article · owner's nostr notes</title>"));

        // The owner's npub and nprofile are the index: `/` is their profile.
        let nprofile = Nip19Profile::new(owner.public_key(), [])
            .to_bech32()
            .unwrap();
        for bech32 in [&owner_npub, &nprofile] {
            let resp = serve_path(&app, &format!("/{bech32}"))
                .await
                .expect("owner profile");
            assert_eq!(resp.status(), StatusCode::MOVED_PERMANENTLY, "{bech32}");
            assert_eq!(location(&resp), "/");
        }

        // Wrong slug words: 301 to the canonical.
        let sid = permalink::short_id(first.id.as_bytes());
        let resp = serve_path(&app, &format!("/2024/01/01/stale-words-{sid}"))
            .await
            .expect("stale slug");
        assert_eq!(resp.status(), StatusCode::MOVED_PERMANENTLY);
        assert_eq!(location(&resp), first_path);

        // The owner's nevent: 301 to the permalink.
        let nevent = Nip19Event::new(second.id).to_bech32().unwrap();
        let resp = serve_path(&app, &format!("/{nevent}"))
            .await
            .expect("owner nevent");
        assert_eq!(resp.status(), StatusCode::MOVED_PERMANENTLY);
        assert_eq!(location(&resp), second_path);

        // The feed: the same three posts, newest first.
        let resp = serve_path(&app, "/feed.xml").await.expect("feed");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()[header::CONTENT_TYPE],
            "application/atom+xml; charset=utf-8"
        );
        let links: Vec<String> = feed_entries(&body_string(resp).await)
            .into_iter()
            .map(|(_, link)| link)
            .collect();
        assert_eq!(
            links,
            [&article_path, &second_path, &first_path].map(|p| format!("{base}{p}"))
        );

        // The sitemap: the index and the owner's three posts, nothing else.
        let resp = serve_path(&app, "/sitemap.xml").await.expect("sitemap");
        assert_eq!(resp.status(), StatusCode::OK);
        let xml = body_string(resp).await;
        let doc = roxmltree::Document::parse(&xml).expect("sitemap parses as XML");
        let mut locs: Vec<&str> = doc
            .descendants()
            .filter(|n| n.has_tag_name("loc"))
            .filter_map(|n| n.text())
            .collect();
        locs.sort_unstable();
        let mut expected: Vec<String> =
            [&"/".to_string(), &first_path, &second_path, &article_path]
                .iter()
                .map(|p| format!("{base}{p}"))
                .collect();
        expected.sort_unstable();
        assert_eq!(locs, expected);

        // An unknown note is simply not here.
        let resp = serve_path(&app, &format!("/{}", unknown_nevent()))
            .await
            .expect("unknown nevent");
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // The stranger's reply renders, but asks not to be indexed.
        let body = note_page(&app, &stranger_reply).await;
        assert!(body.contains(NOINDEX));
        assert_personal_chrome(&body, "stranger's note");

        assert_eq!(
            stream_calls(&app).await,
            0,
            "personal mode fetched on request"
        );
    }

    /// Walking `?before=` links from `/` over the HTTP routes visits every
    /// post exactly once, including posts made in the same second.
    #[tokio::test]
    async fn personal_index_pages_walk_every_post() {
        let (app, owner) = personal_app_with_owner("personal-e2e-pages").await;
        let total = index_page::INDEX_PAGE_SIZE * 2 + 5;
        for i in 0..total {
            // Two posts per second, so page edges land inside a second.
            let at = NOON_JAN_1_2024 + (i / 2) as u64;
            ingest(&app, &sign_note(&owner, &format!("walk post {i:03}"), at)).await;
        }

        let mut seen = Vec::new();
        let mut target = "/".to_string();
        for _ in 0..10 {
            let resp = serve_path(&app, &target).await.expect("index page");
            assert_eq!(resp.status(), StatusCode::OK, "{target}");
            let body = body_string(resp).await;
            seen.extend(
                body.match_indices("walk post ")
                    .map(|(at, _)| body[at..at + 13].to_string()),
            );
            // Follow the pager's "Older posts" link, not the canonical.
            let Some(nav) = body.find(r#"<nav class="damus-index-pager"><a href=""#) else {
                break;
            };
            let href = &body[nav..];
            let href = &href[href.find("href=\"").unwrap() + 6..];
            let href = &href[..href.find('"').expect("closing quote")];
            target = href
                .strip_prefix("https://example.com")
                .expect(href)
                .replace("&amp;", "&");
        }
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), total, "{seen:?}");
    }
}

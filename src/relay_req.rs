//! NIP-01 `REQ`s into nostrdb, honoring relay rate limits.
//!
//! Index sync's history fallback and context backfill both pull through a
//! [`RelayReq`]: one [`nostrdb_net`] connection to one relay, which `REQ`s
//! each filter in turn and ingests what comes back. Context backfill keeps
//! its configured relays' `RelayReq`s, so their connections stay open from
//! batch to batch rather than reconnecting every second, which relays
//! refuse (relay.damus.io with HTTP 503, nos.lol with 429).
//!
//! **Rate limits.** A relay that runs out of read budget for us ends the
//! `REQ` with a `CLOSED` whose message starts `rate-limited:` (strfry:
//! `["CLOSED", sub, "rate-limited: read bandwidth budget exhausted (retry in
//! 12000ms)", "12000"]`), or refuses the websocket upgrade with HTTP 429 or
//! 503. [`closed_retry`] reads how long to wait from the `CLOSED`, and
//! [`RelayBackoff`] records "not before" per relay, shared by every caller
//! (the budget is per client IP, not per caller). A fetch either waits a
//! hold out and resumes from the filter that was closed, or, when it may
//! wait no more, stops and reports which filters went unanswered. Other
//! relays carry on meanwhile: nothing here holds a lock across a wait.

use nostr::RelayUrl;
use nostrdb::Ndb;
use nostrdb_net::relay::sync::Relay as SyncRelay;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;
use tracing::{debug, info, warn};

/// How long to stay off a relay that says `rate-limited:` without saying
/// for how long. NIP-01: a client must not retry at once without params.
pub const DEFAULT_RATE_LIMIT_WAIT: Duration = Duration::from_secs(30);

/// The longest wait a relay's retry hint can impose, so a bogus value
/// can't park a fetch for hours.
pub const MAX_RATE_LIMIT_WAIT: Duration = Duration::from_secs(10 * 60);

/// Holds index sync's [`req_backfill`] waits out before it gives up on the
/// filters it has left.
pub const MAX_RATE_LIMITS_PER_FETCH: usize = 3;

/// How long to stay off a relay whose connection failed for a reason other
/// than a rate limit (a 403, a DNS failure, a timeout), so a dead relay
/// isn't dialed again every batch.
pub const CONNECT_FAILURE_HOLD: Duration = Duration::from_secs(60);

/// HTTP statuses, as tungstenite prints them in a refused upgrade
/// (`HTTP error: 429 Too Many Requests`), that mean "too much, come back
/// later" rather than "never".
const RATE_LIMIT_HTTP: [&str; 2] = ["HTTP error: 429", "HTTP error: 503"];

/// What nostrdb_net's `Relay::sync_into` (nostrdb-rs 7cd416e,
/// `nostrdb_net/src/relay/sync/relay.rs`) puts before the raw frame when a
/// relay answers a `REQ` with `CLOSED`. Its errors are untyped strings, so
/// this prefix is how a `CLOSED` is told apart from a dropped connection.
const CLOSED_ERR_PREFIX: &str = "relay closed subscription: ";

/// A relay's request to stop reading from it for a while.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimit {
    pub retry_after: Duration,
}

/// The [`RateLimit`] in a `CLOSED` frame, or `None` when it isn't one (a
/// different frame, or a `blocked:`/`restricted:`/`error:` refusal). The
/// `rate-limited:` prefix may come after an `ERROR: `, as relay.damus.io
/// sends it.
///
/// The wait comes from the message's `(retry in Nms)` first, then from the
/// 4th element as milliseconds (NIP-01), else [`DEFAULT_RATE_LIMIT_WAIT`].
/// The text goes first because relay.damus.io's strfry sends whole seconds
/// in the 4th element until it switches to milliseconds.
pub fn closed_retry(frame: &str) -> Option<RateLimit> {
    let frame: Vec<Value> = serde_json::from_str(frame).ok()?;
    if frame.first().and_then(Value::as_str) != Some("CLOSED") {
        return None;
    }
    let message = frame.get(2).and_then(Value::as_str)?;
    // Deployed strfry wraps its reason: "ERROR: rate-limited: …".
    let reason = message.strip_prefix("ERROR:").unwrap_or(message);
    let (prefix, _) = reason.split_once(':')?;
    if prefix.trim() != "rate-limited" {
        return None;
    }
    let param_ms = frame.get(3).and_then(|param| match param {
        Value::String(s) => s.trim().parse::<u64>().ok(),
        Value::Number(n) => n.as_u64(),
        _ => None,
    });
    let retry_after = retry_in_text(message)
        .or(param_ms.map(Duration::from_millis))
        .unwrap_or(DEFAULT_RATE_LIMIT_WAIT)
        .min(MAX_RATE_LIMIT_WAIT);
    Some(RateLimit { retry_after })
}

/// `N` from a `retry in Nms` (or `Ns`) in `message`.
fn retry_in_text(message: &str) -> Option<Duration> {
    let (_, rest) = message.split_once("retry in ")?;
    let digits_end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let n: u64 = rest[..digits_end].parse().ok()?;
    let unit = &rest[digits_end..];
    if unit.starts_with("ms") {
        Some(Duration::from_millis(n))
    } else if unit.starts_with('s') {
        Some(Duration::from_secs(n))
    } else {
        None
    }
}

/// Per relay, the instant before which nothing should be requested from it.
/// Cheap to clone; every clone shares the same map.
#[derive(Clone, Default)]
pub struct RelayBackoff {
    not_before: Arc<Mutex<HashMap<String, Instant>>>,
}

impl RelayBackoff {
    pub fn new() -> Self {
        Self::default()
    }

    /// Keep requests off `relay` until `until`, or later if it is already
    /// held longer.
    pub fn hold(&self, relay: &str, until: Instant) {
        let mut map = self.not_before.lock().unwrap();
        let entry = map.entry(relay.to_owned()).or_insert(until);
        *entry = (*entry).max(until);
    }

    /// When `relay` may be asked again, if it is held into the future.
    pub fn not_before(&self, relay: &str) -> Option<Instant> {
        let map = self.not_before.lock().unwrap();
        map.get(relay).copied().filter(|&t| t > Instant::now())
    }
}

/// What one [`RelayReq::fetch`] got from its relay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReqOutcome {
    /// Events received across every filter.
    pub events: usize,
    /// Per filter, in order: whether the relay finished it with `EOSE`.
    pub answered: Vec<bool>,
}

/// How one filter's `REQ` ended.
enum ReqEnd {
    Eose(usize),
    RateLimited(RateLimit),
    /// A `CLOSED` that isn't a rate limit: this filter is refused, the
    /// connection is still good for the next one.
    Refused(String),
    /// The connection failed: nothing more on it.
    Failed(String),
}

impl ReqEnd {
    fn from_error(err: String) -> Self {
        let Some(frame) = err.strip_prefix(CLOSED_ERR_PREFIX) else {
            return ReqEnd::Failed(err);
        };
        match closed_retry(frame) {
            Some(limit) => ReqEnd::RateLimited(limit),
            None => ReqEnd::Refused(frame.to_owned()),
        }
    }
}

/// One relay to `REQ` from, keeping its connection open between fetches.
pub struct RelayReq {
    relay: RelayUrl,
    backoff: RelayBackoff,
    conn: Option<SyncRelay>,
}

impl RelayReq {
    /// Nothing connects until the first [`fetch`](Self::fetch).
    pub fn new(relay: RelayUrl, backoff: RelayBackoff) -> Self {
        RelayReq {
            relay,
            backoff,
            conn: None,
        }
    }

    pub fn relay(&self) -> &RelayUrl {
        &self.relay
    }

    /// `REQ` each of `filters` (wire JSON) in turn, ingesting what comes
    /// back into `ndb` and waiting until it is queryable.
    ///
    /// A hold on the relay in the backoff, whether it was there already or
    /// a rate-limited `CLOSED` or refused upgrade puts it there, is waited
    /// out and the fetch resumes from the filter it stopped at, at most
    /// `max_waits` times; past that the rest go unanswered. Another
    /// `CLOSED` skips its filter. A connection that fails ends the fetch
    /// (after one reconnect, if it was left open by an earlier fetch and
    /// may have gone stale), and any other failed connect holds the relay
    /// for [`CONNECT_FAILURE_HOLD`]. Errors are logged, not returned: the
    /// outcome says which filters the relay answered.
    pub async fn fetch(&mut self, ndb: &Ndb, filters: &[String], max_waits: usize) -> ReqOutcome {
        let relay = self.relay.clone();
        let mut outcome = ReqOutcome {
            events: 0,
            answered: vec![false; filters.len()],
        };
        let mut next = 0;
        let mut waits = 0;
        let mut may_reconnect = self.conn.is_some();
        'connection: while next < filters.len() {
            if let Some(until) = self.backoff.not_before(relay.as_str()) {
                if waits == max_waits {
                    debug!(%relay, left = filters.len() - next, "REQ backfill: relay held, skipped");
                    break;
                }
                waits += 1;
                self.conn = None;
                tokio::time::sleep_until(until).await;
                continue;
            }
            if self.conn.is_none() {
                // The `Box<dyn Error>`s here are `!Send`: turn each into a
                // string inside its match arm, before the next `.await`.
                let err = match SyncRelay::connect(relay.as_str()).await {
                    Ok(conn) => {
                        self.conn = Some(conn);
                        None
                    }
                    Err(err) => Some(err.to_string()),
                };
                if let Some(err) = err {
                    if RATE_LIMIT_HTTP.iter().any(|status| err.contains(status)) {
                        self.rate_limited(DEFAULT_RATE_LIMIT_WAIT, &err);
                        continue;
                    }
                    warn!("REQ backfill: {relay}: {err}");
                    self.backoff
                        .hold(relay.as_str(), Instant::now() + CONNECT_FAILURE_HOLD);
                    break;
                }
            }
            while next < filters.len() {
                let Some(conn) = self.conn.as_mut() else {
                    continue 'connection;
                };
                let end = match conn.sync_into(ndb, &filters[next]).await {
                    Ok(ids) => ReqEnd::Eose(ids.len()),
                    Err(err) => ReqEnd::from_error(err.to_string()),
                };
                match end {
                    ReqEnd::Eose(events) => {
                        may_reconnect = false;
                        outcome.events += events;
                        outcome.answered[next] = true;
                        next += 1;
                    }
                    ReqEnd::RateLimited(limit) => {
                        may_reconnect = false;
                        self.conn = None;
                        self.rate_limited(limit.retry_after, "CLOSED");
                        continue 'connection;
                    }
                    ReqEnd::Refused(frame) => {
                        may_reconnect = false;
                        warn!("REQ backfill: {relay} refused a filter: {frame}");
                        next += 1;
                    }
                    ReqEnd::Failed(err) => {
                        self.conn = None;
                        if std::mem::take(&mut may_reconnect) {
                            debug!(%relay, "REQ backfill: kept connection went stale: {err}");
                            continue 'connection;
                        }
                        warn!("REQ backfill: {relay}: {err}");
                        break 'connection;
                    }
                }
            }
        }
        outcome
    }

    /// Record a rate limit: hold the relay for `retry_after`, log it, count
    /// it. `how` says what the relay sent.
    fn rate_limited(&self, retry_after: Duration, how: &str) {
        let relay = self.relay.as_str();
        let retry_ms = retry_after.as_millis() as u64;
        info!(relay, retry_ms, how, "REQ backfill: rate-limited");
        metrics::counter!(
            "notecrumbs_relay_rate_limited_total",
            1,
            "relay" => relay.to_owned()
        );
        self.backoff.hold(relay, Instant::now() + retry_after);
    }
}

/// Index sync's history fallback: [`RelayReq::fetch`] over a fresh
/// connection to `relay`, waiting out up to [`MAX_RATE_LIMITS_PER_FETCH`]
/// holds. Owned arguments, so it can be spawned.
pub async fn req_backfill(
    ndb: Ndb,
    relay: RelayUrl,
    filters: Vec<String>,
    backoff: RelayBackoff,
) -> ReqOutcome {
    RelayReq::new(relay, backoff)
        .fetch(&ndb, &filters, MAX_RATE_LIMITS_PER_FETCH)
        .await
}

/// A local relay for tests: answers each `REQ` as told, by its index
/// across every connection, and records what it was sent.
#[cfg(test)]
pub(crate) mod fake_relay {
    use nostr_sdk::async_utility::futures_util::{SinkExt, StreamExt};
    use serde_json::Value;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;
    use tokio::sync::Notify;
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
    use tokio_tungstenite::tungstenite::Message;

    /// How the fake relay ends the `n`th `REQ`.
    pub enum Reply {
        Eose,
        /// `["CLOSED", sub, <message>, <param>?]`.
        Closed(&'static str, Option<&'static str>),
    }

    pub struct FakeRelay {
        pub url: String,
        /// The filter JSON of every `REQ`, in arrival order.
        pub reqs: Arc<Mutex<Vec<String>>>,
        pub connections: Arc<AtomicUsize>,
        hangup: Arc<Notify>,
        /// Events this relay holds; each `REQ` gets the ones its filter
        /// matches before its reply. Empty unless a test [`serve`]s some.
        ///
        /// [`serve`]: Self::serve
        events: Arc<Mutex<Vec<Value>>>,
    }

    /// Whether `event` matches a NIP-01 `filter` (ids, authors, kinds,
    /// `#x` tags, since, until), enough of one for request-time tests.
    fn matches(filter: &Value, event: &Value) -> bool {
        let Some(filter) = filter.as_object() else {
            return false;
        };
        filter.iter().all(|(key, want)| {
            let any = |have: &Value| want.as_array().is_some_and(|w| w.contains(have));
            match key.as_str() {
                "ids" => any(&event["id"]),
                "authors" => any(&event["pubkey"]),
                "kinds" => any(&event["kind"]),
                "since" => event["created_at"].as_u64() >= want.as_u64(),
                "until" => event["created_at"].as_u64() <= want.as_u64(),
                "limit" => true,
                tag if tag.starts_with('#') => event["tags"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|t| t[0].as_str() == Some(&tag[1..]) && any(&t[1])),
                _ => true,
            }
        })
    }

    impl FakeRelay {
        pub async fn start(reply: impl Fn(usize) -> Reply + Send + Sync + 'static) -> Self {
            Self::start_refusing(0, 200, reply).await
        }

        /// Like [`start`](Self::start), but the first `refuse` connections
        /// are refused at the websocket upgrade with HTTP `status`.
        pub async fn start_refusing(
            refuse: usize,
            status: u16,
            reply: impl Fn(usize) -> Reply + Send + Sync + 'static,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("ws://{}", listener.local_addr().unwrap());
            let reqs = Arc::new(Mutex::new(Vec::new()));
            let connections = Arc::new(AtomicUsize::new(0));
            let hangup = Arc::new(Notify::new());
            let events = Arc::new(Mutex::new(Vec::new()));
            let reply = Arc::new(reply);
            let (r, c, h, e) = (
                reqs.clone(),
                connections.clone(),
                hangup.clone(),
                events.clone(),
            );
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let n = c.fetch_add(1, Ordering::SeqCst);
                    let (reqs, reply, hangup, events) =
                        (r.clone(), reply.clone(), h.clone(), e.clone());
                    tokio::spawn(async move {
                        // tungstenite's callback signature fixes the error type.
                        #[allow(clippy::result_large_err)]
                        let upgrade = |_: &Request, resp: Response| {
                            if n < refuse {
                                Err(Response::builder().status(status).body(None).unwrap())
                            } else {
                                Ok(resp)
                            }
                        };
                        let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(stream, upgrade).await
                        else {
                            return;
                        };
                        let hangup = hangup.notified();
                        tokio::pin!(hangup);
                        loop {
                            let msg = tokio::select! {
                                msg = ws.next() => msg,
                                () = &mut hangup => return,
                            };
                            let Some(Ok(msg)) = msg else { return };
                            let Message::Text(text) = msg else { continue };
                            let Ok(frame) = serde_json::from_str::<Vec<Value>>(&text) else {
                                continue;
                            };
                            if frame.first().and_then(Value::as_str) != Some("REQ") {
                                continue;
                            }
                            let sub = frame[1].clone();
                            let matching: Vec<Value> = {
                                let events = events.lock().unwrap();
                                let limit = frame[2]["limit"].as_u64().unwrap_or(u64::MAX);
                                events
                                    .iter()
                                    .filter(|ev| matches(&frame[2], ev))
                                    .take(limit as usize)
                                    .cloned()
                                    .collect()
                            };
                            for ev in matching {
                                let out = serde_json::json!(["EVENT", sub, ev]);
                                if ws.send(Message::Text(out.to_string())).await.is_err() {
                                    return;
                                }
                            }
                            let n = {
                                let mut reqs = reqs.lock().unwrap();
                                reqs.push(frame[2].to_string());
                                reqs.len() - 1
                            };
                            let out = match reply(n) {
                                Reply::Eose => serde_json::json!(["EOSE", sub]),
                                Reply::Closed(msg, None) => serde_json::json!(["CLOSED", sub, msg]),
                                Reply::Closed(msg, Some(param)) => {
                                    serde_json::json!(["CLOSED", sub, msg, param])
                                }
                            };
                            if ws.send(Message::Text(out.to_string())).await.is_err() {
                                return;
                            }
                        }
                    });
                }
            });
            FakeRelay {
                url,
                reqs,
                connections,
                hangup,
                events,
            }
        }

        /// Hold `event` (its JSON), so `REQ`s whose filter matches it get it.
        pub fn serve(&self, event_json: &str) {
            let event = serde_json::from_str(event_json).expect("event json");
            self.events.lock().unwrap().push(event);
        }

        /// Drop every open connection without a close handshake, as a
        /// relay that restarts would.
        pub fn drop_connections(&self) {
            self.hangup.notify_waiters();
        }

        pub fn relay_url(&self) -> nostr::RelayUrl {
            nostr::RelayUrl::parse(&self.url).unwrap()
        }

        pub fn reqs(&self) -> Vec<String> {
            self.reqs.lock().unwrap().clone()
        }

        pub fn connections(&self) -> usize {
            self.connections.load(Ordering::SeqCst)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake_relay::{FakeRelay, Reply};
    use super::*;

    fn closed(message: &str, param: Option<&str>) -> String {
        match param {
            Some(p) => serde_json::json!(["CLOSED", "s", message, p]),
            None => serde_json::json!(["CLOSED", "s", message]),
        }
        .to_string()
    }

    const STRFRY_MSG: &str = "rate-limited: read bandwidth budget exhausted (retry in 12000ms)";

    #[test]
    fn closed_retry_reads_strfry_frame() {
        let limit = closed_retry(&closed(STRFRY_MSG, Some("12000")));
        assert_eq!(limit.unwrap().retry_after, Duration::from_secs(12));
    }

    #[test]
    fn closed_retry_reads_deployed_relay_damus_frame() {
        // Seen from relay.damus.io on 2026-12-03: an `ERROR: ` wrapper and
        // no 4th element.
        let msg = "ERROR: rate-limited: read bandwidth budget exhausted \
                   (1048570 bytes/min per IP) (retry in 1324ms)";
        let limit = closed_retry(&closed(msg, None));
        assert_eq!(limit.unwrap().retry_after, Duration::from_millis(1324));
        assert_eq!(closed_retry(&closed("ERROR: blocked: no", None)), None);
    }

    #[test]
    fn closed_retry_prefers_text_over_old_seconds_param() {
        let limit = closed_retry(&closed(STRFRY_MSG, Some("12")));
        assert_eq!(limit.unwrap().retry_after, Duration::from_secs(12));
    }

    #[test]
    fn closed_retry_defaults_without_params() {
        let limit = closed_retry(&closed("rate-limited:", None));
        assert_eq!(limit.unwrap().retry_after, DEFAULT_RATE_LIMIT_WAIT);
    }

    #[test]
    fn closed_retry_nip01_param_is_ms() {
        let limit = closed_retry(&closed("rate-limited: slow down", Some("2500")));
        assert_eq!(limit.unwrap().retry_after, Duration::from_millis(2500));
    }

    #[test]
    fn closed_retry_ignores_other_refusals() {
        for msg in [
            "blocked: go away",
            "restricted: no",
            "error: bad filter",
            "",
        ] {
            assert_eq!(closed_retry(&closed(msg, Some("1000"))), None, "{msg}");
        }
        assert_eq!(closed_retry(r#"["EOSE","s"]"#), None);
        assert_eq!(closed_retry("not json"), None);
    }

    #[test]
    fn closed_retry_caps_absurd_waits() {
        let limit = closed_retry(&closed("rate-limited: x", Some("999999999999")));
        assert_eq!(limit.unwrap().retry_after, MAX_RATE_LIMIT_WAIT);
    }

    #[tokio::test(start_paused = true)]
    async fn backoff_keeps_the_latest_hold_per_relay() {
        let backoff = RelayBackoff::new();
        let start = Instant::now();
        assert!(backoff.not_before("wss://a").is_none());

        backoff.hold("wss://a", start + Duration::from_secs(5));
        backoff.hold("wss://a", start + Duration::from_secs(2)); // shorter: ignored
        assert_eq!(
            backoff.not_before("wss://a"),
            Some(start + Duration::from_secs(5))
        );
        assert!(backoff.not_before("wss://b").is_none(), "per relay");
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(backoff.not_before("wss://a").is_none(), "expired");
    }

    fn temp_ndb(prefix: &str) -> Ndb {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time went backwards")
            .as_nanos();
        let dir = std::path::PathBuf::from("target/test-dbs").join(format!("{prefix}-{nanos}"));
        std::fs::create_dir_all(&dir).expect("create test db dir");
        Ndb::new(&dir.to_string_lossy(), &nostrdb::Config::new()).expect("open ndb")
    }

    fn filters(n: u8) -> Vec<String> {
        (0..n)
            .map(|i| format!(r#"{{"ids":["{}"]}}"#, hex::encode([i + 1; 32])))
            .collect()
    }

    #[tokio::test]
    async fn req_backfill_resumes_after_rate_limit() {
        let ndb = temp_ndb("relay-req-req-backfill-resumes-after-rate-limit");
        // The first REQ is rate-limited; everything after is answered.
        let relay = FakeRelay::start(|n| match n {
            0 => Reply::Closed("rate-limited: slow down (retry in 200ms)", Some("200")),
            _ => Reply::Eose,
        })
        .await;
        let backoff = RelayBackoff::new();
        let filters = filters(3);
        let started = Instant::now();
        let outcome = req_backfill(ndb, relay.relay_url(), filters.clone(), backoff.clone()).await;

        assert_eq!(outcome.answered, vec![true, true, true], "nothing dropped");
        assert!(started.elapsed() >= Duration::from_millis(200), "waited");
        let norm = |f: &String| serde_json::from_str::<Value>(f).unwrap();
        let sent: Vec<Value> = relay.reqs().iter().map(norm).collect();
        let expected: Vec<Value> = [&filters[0], &filters[0], &filters[1], &filters[2]]
            .map(norm)
            .to_vec();
        assert_eq!(sent, expected, "resumed from the closed filter");
        assert_eq!(relay.connections(), 2, "reconnected after the wait");
    }

    #[tokio::test]
    async fn req_backfill_gives_up_on_a_relay_that_stays_limited() {
        let ndb = temp_ndb("relay-req-req-backfill-gives-up-on-a-relay-that-stays-limited");
        let relay =
            FakeRelay::start(|_| Reply::Closed("rate-limited: no (retry in 10ms)", None)).await;
        let outcome = req_backfill(ndb, relay.relay_url(), filters(2), RelayBackoff::new()).await;
        assert_eq!(outcome.answered, vec![false, false]);
        assert_eq!(relay.reqs().len(), MAX_RATE_LIMITS_PER_FETCH + 1);
    }

    #[tokio::test]
    async fn refused_upgrade_429_holds_the_relay() {
        let ndb = temp_ndb("relay-req-refused-upgrade-429-holds-the-relay");
        let relay = FakeRelay::start_refusing(1, 429, |_| Reply::Eose).await;
        let backoff = RelayBackoff::new();
        let mut req = RelayReq::new(relay.relay_url(), backoff.clone());
        let started = Instant::now();
        let outcome = req.fetch(&ndb, &filters(1), 0).await;
        assert_eq!(outcome.answered, vec![false], "may not wait: unanswered");
        let until = backoff
            .not_before(relay.relay_url().as_str())
            .expect("held");
        assert!(until >= started + DEFAULT_RATE_LIMIT_WAIT);
        assert!(relay.reqs().is_empty());
    }

    #[tokio::test]
    async fn kept_connection_that_went_stale_reconnects() {
        let ndb = temp_ndb("relay-req-kept-connection-that-went-stale-reconnects");
        let relay = FakeRelay::start(|_| Reply::Eose).await;
        let mut req = RelayReq::new(relay.relay_url(), RelayBackoff::new());
        assert_eq!(req.fetch(&ndb, &filters(1), 0).await.answered, vec![true]);
        relay.drop_connections();
        assert_eq!(req.fetch(&ndb, &filters(1), 0).await.answered, vec![true]);
        assert_eq!(relay.connections(), 2);
    }

    #[tokio::test]
    async fn req_backfill_skips_a_refused_filter() {
        let ndb = temp_ndb("relay-req-req-backfill-skips-a-refused-filter");
        let relay = FakeRelay::start(|n| match n {
            0 => Reply::Closed("blocked: not that one", None),
            _ => Reply::Eose,
        })
        .await;
        let outcome = req_backfill(ndb, relay.relay_url(), filters(2), RelayBackoff::new()).await;
        assert_eq!(outcome.answered, vec![false, true]);
        assert_eq!(relay.connections(), 1, "same connection");
    }
}

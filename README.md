
# notecrumbs

[![ci](https://github.com/damus-io/notecrumbs/actions/workflows/rust.yml/badge.svg)](https://github.com/damus-io/notecrumbs/actions)

A nostr opengraph server build on [nostrdb][nostrdb], [egui][egui], and
[skia][egui-skia]. It renders notes using the CPU in around 50ms.

[nostrdb]: https://github.com/damus-io/nostrdb
[egui]: https://github.com/emilk/egui
[egui-skia]: https://github.com/lucasmerlin/egui_skia


## Status

WIP!

- [x] Local note fetching with nostrdb 
- [x] Basic note rendering
- [x] Fetch notes from relays
- [ ] Render profile pictures
- [ ] Cache profile pictures
- [x] HTML note page
- [x] Personal index mode: sync one user's notes, serve them as a blog

Very alpha. The design is still a bit rough, but getting there:

<img style="width: 600px; height: 300px" src="https://damus.io/nevent1qqstj0wgdgplzypp5fjlg5vdr9mcex5me7elhcvh2trk0836y69q9cgsn6gzr.png">

## Personal index mode

notecrumbs can host **your** notes as a blog: stable, human-friendly
permalinks, an index page, Atom and JSON feeds and a sitemap, all served from a
nostrdb that relay sync keeps fresh. There are two modes.

### personal: one user's site

```sh
notecrumbs --mode personal \
  --npub npub1xtscya34g58tk0z605fvr788k263gsu6cy9x0mhnm87echrgufzsevkk5s \
  --base-url https://jb55.com \
  --db-dir /var/lib/notecrumbs
```

- `--npub` takes an npub or a 64-char hex pubkey.
- `--base-url` is the public origin. Canonical URLs, `og:url`, the feed and the
  sitemap are built from it. Without it they point at `https://damus.io`.
- `--db-dir` is where nostrdb keeps its data. It is created if missing.
- Personal mode **never fetches on request.** A note or profile that sync has
  not stored is a 404.

### gateway: damus.io, with indexed users

The default mode is the public gateway. It fetches any note or profile from
relays on request, as it always has. `--users` names users who also get sync
and permalinks under their username:

```sh
notecrumbs --users nostr.json --base-url https://damus.io
```

`nostr.json` has the NIP-05 shape, so damus.io's own
`/.well-known/nostr.json` works as is (its `relays` key is ignored):

```json
{ "names": { "jb55": "32e1827635450ebb3c5a7d12c1f8e7b2b514439ac10a67eef3d9fd9c5c68e245" } }
```

A username becomes a URL prefix, so it has to stay clear of the other routes:

- only `a-z 0-9 - _ .`, 3–15 characters;
- not ending in `.png` or `.json`;
- not starting with a NIP-19 prefix (`npub1`, `nsec1`, `note1`, `nevent1`,
  `naddr1`, `nprofile1`);
- not a route name (`sitemap.xml`, `robots.txt`, `metrics`, `assets`,
  `fonts`, `feed.xml`, `damus.css`);
- not all digits, since that reads as a year.

A bad entry stops startup with a message naming it. The file is read once at
startup.

### What gets synced

For each indexed user (the personal-mode owner, or each `--users` entry):

- their own events: kinds 0, 1, 3, 6, 16, 1111, 9802, 10002 and 30023, all of
  them;
- everything that `#p`-tags them: kinds 1, 6, 7, 16, 1111 and 9735, for the
  last year;
- the notes they reply to and quote, and the kind 0 profile of every author
  who shows up.

Sync runs against the configured relays (`--relay`, repeatable; default
relay.damus.io, nostr.wine and nos.lol) plus each user's NIP-65 relays. At
startup it backfills history with NIP-77 negentropy, and with a capped plain
`REQ` on relays that don't speak it. Then it stays subscribed for new events.
A relay that rate-limits notecrumbs is waited out and resumed. Serving never
waits on sync: a fresh database starts serving at once and fills in over the
first minute or so.

### URLs

| URL | personal | gateway |
| --- | --- | --- |
| index | `/` | `/jb55` |
| note | `/2024/01/01/a-short-note-abc12f` | `/jb55/2024/01/01/a-short-note-abc12f` |
| article | `/2024/01/01/my-article` | `/jb55/2024/01/01/my-article` |
| Atom feed | `/feed.xml` | `/jb55/feed.xml` |
| JSON Feed | `/feed.json` | `/jb55/feed.json` |
| OG image | append `.png` to any of the above | same |
| sitemap | `/sitemap.xml` | `/sitemap.xml` |

- **Feeds** list the newest 50 posts. The JSON Feed
  ([1.1](https://jsonfeed.org/version/1.1)) also puts each post's signed event
  and its parsed body under `_nostr: {event, blocks}` (block shapes:
  `write_note_blocks` in `src/html.rs`), and is sent with
  `Access-Control-Allow-Origin: *`, as are `feed.xml` and the per-note
  `/<bech32>.json`, so other sites can read them from the browser.
- **Notes** (kind 1) are dated by `created_at` in UTC. The slug is the first
  six words of the content, slugified, then the first 6 hex chars of the note
  id.
- **Articles** (kind 30023) are dated by `published_at`, falling back to
  `created_at`. The slug is the slugified `d` tag, so it survives edits.
- A permalink with the right id but stale words or date **301s** to the
  current one. When several of an author's notes share those 6 hex chars
  (proof-of-work ids all start with zeros), the words pick the note.
- **bech32 URLs** (`/nevent1…`, `/note1…`, `/naddr1…`) still work. In
  personal mode they 301 to the permalink for the owner's notes. In gateway
  mode they render in place, with `<link rel="canonical">` pointing at the
  permalink.
- The **index** lists top-level notes and articles, 20 a page, newest first,
  with `?before=<unix time>` paging. Replies have permalinks but aren't
  listed.
- The **feed** is the newest 50 posts of the index. Index and post pages link
  it with `<link rel="alternate" type="application/atom+xml">`.
- The **sitemap** in personal mode lists the index and the owner's posts
  only. Other people's notes and profiles still render (they are here because
  they reply to or mention the owner), but carry
  `<meta name="robots" content="noindex">`.

### Behind a reverse proxy

Serve the whole domain from notecrumbs. Permalinks start at `/`, and the
stylesheet, fonts and images live under `/damus.css`, `/fonts/` and
`/assets/`. A path ending in `.png` is an OG image, not a static file, so
don't route `*.png` elsewhere. Keep `/metrics` internal.

```nginx
location / {
    proxy_pass http://127.0.0.1:3000;
    proxy_set_header Host $host;
}
location = /metrics { deny all; }
```

## Relay discovery & metrics

- Notecrumbs keeps long-lived relay connections and now learns new relays from every event it ingests. Relay list (`kind:10002`) events and contact lists (`kind:3`) are parsed for `r`/`relays` tags as well as per-contact relay hints, and the pool deduplicates and connects to any valid URLs it sees.
- Per-request fetch loops feed those hints straight into the shared pool, so visiting a profile helps warm future requests that need the same relays.
- Relay pool health counters (ensure calls, added relays, connect successes/failures, and active relay count) are exposed via Prometheus at `http://127.0.0.1:3000/metrics`, and a mirrored summary is logged every 60 seconds.

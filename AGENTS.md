# notecrumbs · Agent Briefing

## Project Snapshot
- notecrumbs is a Nostr OpenGraph renderer built on `nostrdb`, `egui`, and `skia`.
- The HTTP server lives in `src/main.rs`; rendering logic is split across `src/render.rs` and `src/html.rs`.
- Static assets (fonts, default profile picture) are loaded from the repo root, so run binaries from this directory.
- Two modes (`src/config.rs`, clap): **gateway** (default, fetches any note on request; optional `--users nostr.json` indexes named users under `/<name>/…`) and **personal** (`--mode personal --npub …`, one owner at prefix-less URLs). Both share one `Config::users` registry of `IndexedUser`s.
- Personal mode **never fetches on request**: `Config::fetch_on_demand()` is false, and anything not already in nostrdb 404s. Its data arrives only through sync.
- Index-mode modules:
  - `index_sync.rs`: live subscriptions + NIP-77 negentropy history on a `nostrdb_net::relay::sync::Session`, with a capped plain-`REQ` fallback (`relay_req.rs`) for relays without negentropy.
  - `backfill.rs`: parents, quotes and author profiles of synced notes, over its own connections.
  - `relay_req.rs`: one-shot REQs with a shared `RelayBackoff` for rate-limited relays.
  - `permalink.rs`: `/{prefix?}/yyyy/mm/dd/slug` build/parse/resolve.
  - `index_page.rs`, `feed.rs`, `sitemap.rs`: index pages, Atom + JSON feeds (`feed.json` items carry `_nostr` blocks from `html::write_note_blocks`), sitemap.
- `relay_pool.rs` (nostr-sdk) is only used for gateway request-time fetching; nostrdb is the only database.
- Gateway request-time fan-out is measured by `gateway_fanout.rs`: it drives `serve_path` over local fake relays (`relay_req::fake_relay`, which can `serve` events) and asserts the REQs, relays and latency each page hit costs. Extend it when touching request-time fetching. Profiles fetch from the defaults plus their own NIP-65 write relays, misses are remembered for `MISS_TTL`, and the pool drops idle hinted relays past `MAX_EXTRA_RELAYS`.
- `serve_path(app, target)` in `main.rs` is the whole router minus hyper; tests drive it directly on a temp Ndb (`test_app_with_users`), and `personal_mode_end_to_end` covers every personal-mode route.

## Environment & Tooling
- Requires a Rust toolchain with Skia prerequisites installed (`clang`, `cmake`, Python, build essentials).
- `nostrdb` stores data in `--db-dir` (`NOTECRUMBS_DB_DIR`, default `.`). Tests put theirs under `target/test-dbs/`.
- Flags all have env equivalents: `--mode`/`NOTECRUMBS_MODE`, `--npub`/`NOTECRUMBS_NPUB`, `--users`/`NOTECRUMBS_USERS`, `--base-url`/`NOTECRUMBS_BASE_URL` (canonical/OG/feed/sitemap origin, default `https://damus.io`), `--bind`/`NOTECRUMBS_BIND` (default `0.0.0.0:3000`), `--relay`/`NOTECRUMBS_RELAYS` (comma-separated).
- `TIMEOUT_MS` environment variable tunes remote fetch waits (default 2000 ms).

## Workflow Notes
- Build: `cargo build --release` (first run is slow while Skia compiles).
- Tests: `cargo test` (must stay green).
- Formatting: `cargo fmt`; lint: `cargo clippy -- -D warnings`.

## Coding Guidelines
- Use `tracing` macros for logging.
- HTML/attribute-escape user content before injecting into responses (`html.rs` has helpers).
- Rendering paths should avoid blocking the async runtime; reuse cached textures.
- `RenderData::complete` pairs nostrdb subscriptions with network fetches—keep it resilient to partially missing data.

## Testing Expectations
- Add unit tests around pure helpers (e.g., `abbrev.rs`) when modifying them.
- For nostrdb-heavy flows, prefer integration tests or mocked paths gated for CI.
- Manually spot-check PNG (`/<bech32>.png`) and HTML (`/<bech32>`) outputs when touching rendering code.
- Smoke-testing sync against live relays: repeated runs from one IP exhaust relay.damus.io's read budget (it answers 503 on connect, or `CLOSED: rate-limited`), so space runs out. Holds show as `REQ backfill: rate-limited` and in `notecrumbs_relay_rate_limited_total`.

## Open Threads
- Consult `TODO` for active work (formatting for unparsed notes).
- README “Status” checklist highlights upcoming features like profile picture rendering/caching.

## Pre-PR Checklist
- `cargo fmt --check`
- `cargo clippy -- -D warnings`
- `cargo test`
- Optional: manual PNG/HTML smoke tests against representative notes/profiles.

## Contribution Practices
1. Make every commit logically distinct.
2. Ensure each commit is standalone so it can be dropped later without breaking the build.
3. Keep code readable and reviewable by humans—favor clarity over cleverness.

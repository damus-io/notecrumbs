//! Runtime configuration: command-line flags, environment variables and the
//! indexed-users registry.
//!
//! notecrumbs runs in one of two modes:
//!
//! - **gateway** (the default): a public gateway that fetches any note or
//!   profile from relays on request. A `--users` file (NIP-05 `nostr.json`
//!   shape) can name users whose notes are also synced and served under
//!   `/<name>/…` permalinks.
//! - **personal**: hosts a single user's notes (`--npub`) at prefix-less
//!   permalinks and never fetches on request.
//!
//! Both modes share one registry of [`IndexedUser`]s; personal mode is simply
//! a registry of one user with no name.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use clap::{Parser, ValueEnum};
use nostr_sdk::prelude::{FromBech32, PublicKey};

const DEFAULT_BASE_URL: &str = "https://damus.io";
const DEFAULT_RELAYS: [&str; 3] = ["wss://relay.damus.io", "wss://nostr.wine", "wss://nos.lol"];

/// NIP-19 prefixes a username may not start with, so `/npub1…` and friends
/// always route to the bech32 handler.
const NIP19_PREFIXES: [&str; 6] = ["npub1", "nsec1", "note1", "nevent1", "naddr1", "nprofile1"];

/// Top-level route names a username may not shadow.
const RESERVED_ROUTES: [&str; 7] = [
    "sitemap.xml",
    "robots.txt",
    "metrics",
    "assets",
    "fonts",
    "feed.xml",
    "damus.css",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Mode {
    /// Public gateway: fetch anything on request (today's damus.io).
    Gateway,
    /// Single-user blog: serve only what is synced, never fetch on request.
    Personal,
}

/// A user whose notes are synced and served at permalinks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedUser {
    /// URL prefix (`/<name>/yyyy/…`). `None` for the personal-mode owner,
    /// whose permalinks have no prefix.
    pub name: Option<String>,
    pub pubkey: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub mode: Mode,
    /// Public origin used for canonical/OG URLs, with any trailing `/`
    /// trimmed so `format!("{base_url}/…")` never doubles it.
    pub base_url: String,
    pub bind: SocketAddr,
    /// Directory nostrdb stores its data in.
    pub db_dir: PathBuf,
    pub relays: Vec<String>,
    /// Personal: exactly the owner. Gateway: the entries of `--users`, if any.
    pub users: Vec<IndexedUser>,
}

#[derive(Parser, Debug)]
#[command(name = "notecrumbs", about = "Nostr OpenGraph renderer and note host")]
struct Cli {
    /// gateway: fetch any note on request. personal: host one user's notes.
    #[arg(long, value_enum, env = "NOTECRUMBS_MODE", default_value_t = Mode::Gateway)]
    mode: Mode,

    /// The owner's pubkey (npub or hex). Required in personal mode.
    #[arg(long, env = "NOTECRUMBS_NPUB")]
    npub: Option<String>,

    /// NIP-05 nostr.json file naming indexed users. Gateway mode only.
    #[arg(long, env = "NOTECRUMBS_USERS")]
    users: Option<PathBuf>,

    /// Public origin for canonical URLs, sitemap and robots.txt.
    #[arg(long, env = "NOTECRUMBS_BASE_URL")]
    base_url: Option<String>,

    /// Address to listen on.
    #[arg(long, env = "NOTECRUMBS_BIND", default_value = "0.0.0.0:3000")]
    bind: SocketAddr,

    /// Directory for the nostrdb database.
    #[arg(long, env = "NOTECRUMBS_DB_DIR", default_value = ".")]
    db_dir: PathBuf,

    /// Relay to connect to (repeatable; NOTECRUMBS_RELAYS is comma-separated).
    #[arg(
        long = "relay",
        env = "NOTECRUMBS_RELAYS",
        value_delimiter = ',',
        default_values_t = DEFAULT_RELAYS.map(String::from)
    )]
    relays: Vec<String>,
}

/// A startup configuration error, printed before exiting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError(String);

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}

fn err(msg: impl Into<String>) -> ConfigError {
    ConfigError(msg.into())
}

impl Config {
    /// Parse the process's arguments and environment. Exits with clap's usage
    /// message on bad flags (and on `--help`).
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_cli(Cli::parse())
    }

    fn from_cli(cli: Cli) -> Result<Self, ConfigError> {
        let users = match cli.mode {
            Mode::Personal => {
                if cli.users.is_some() {
                    return Err(err("--users is only valid in gateway mode"));
                }
                let npub = cli
                    .npub
                    .as_deref()
                    .ok_or_else(|| err("personal mode requires --npub (or NOTECRUMBS_NPUB)"))?;
                vec![IndexedUser {
                    name: None,
                    pubkey: parse_pubkey(npub)?,
                }]
            }
            Mode::Gateway => {
                if cli.npub.is_some() {
                    return Err(err(
                        "--npub is only valid in personal mode (gateway users come from --users)",
                    ));
                }
                match &cli.users {
                    Some(path) => load_users_file(path)?,
                    None => Vec::new(),
                }
            }
        };

        let base_url = cli.base_url.unwrap_or_else(|| {
            tracing::warn!(
                "NOTECRUMBS_BASE_URL not set, defaulting to {DEFAULT_BASE_URL} - \
                 canonical URLs, sitemap and robots.txt may point to the wrong domain"
            );
            DEFAULT_BASE_URL.to_string()
        });
        let base_url = base_url.trim_end_matches('/').to_string();

        let relays: Vec<String> = cli
            .relays
            .into_iter()
            .map(|r| r.trim().to_string())
            .filter(|r| !r.is_empty())
            .collect();
        if relays.is_empty() {
            return Err(err("at least one relay is required"));
        }

        Ok(Config {
            mode: cli.mode,
            base_url,
            bind: cli.bind,
            db_dir: cli.db_dir,
            relays,
            users,
        })
    }
}

impl Config {
    /// Whether requests for unknown notes/profiles may trigger relay fetches.
    pub fn fetch_on_demand(&self) -> bool {
        self.mode == Mode::Gateway
    }

    /// The indexed user served under `prefix`: `None` is the prefix-less
    /// personal-mode owner, `Some(name)` a gateway user.
    pub fn user_by_prefix(&self, prefix: Option<&str>) -> Option<&IndexedUser> {
        self.users.iter().find(|u| u.name.as_deref() == prefix)
    }

    /// The first indexed user with this pubkey. A pubkey listed under several
    /// names in the users file resolves to the alphabetically first one.
    pub fn user_by_pubkey(&self, pk: &[u8; 32]) -> Option<&IndexedUser> {
        self.users.iter().find(|u| &u.pubkey == pk)
    }

    /// The URL of `user`'s index page: `{base}/` for the prefix-less
    /// personal-mode owner, `{base}/{name}` for a gateway user.
    pub fn index_url(&self, user: &IndexedUser) -> String {
        match &user.name {
            Some(name) => format!("{}/{name}", self.base_url),
            None => format!("{}/", self.base_url),
        }
    }

    /// The URL of `user`'s Atom feed: `{base}/feed.xml` for the personal
    /// owner, `{base}/{name}/feed.xml` for a gateway user.
    pub fn feed_url(&self, user: &IndexedUser) -> String {
        self.user_file_url(user, "feed.xml")
    }

    /// The URL of `user`'s JSON Feed: `{base}/feed.json` for the personal
    /// owner, `{base}/{name}/feed.json` for a gateway user.
    pub fn json_feed_url(&self, user: &IndexedUser) -> String {
        self.user_file_url(user, "feed.json")
    }

    /// `{base}/{file}` for the prefix-less owner, `{base}/{name}/{file}`
    /// for a named user.
    fn user_file_url(&self, user: &IndexedUser, file: &str) -> String {
        match &user.name {
            Some(name) => format!("{}/{name}/{file}", self.base_url),
            None => format!("{}/{file}", self.base_url),
        }
    }

    /// The personal-mode owner; `None` in gateway mode.
    pub fn owner(&self) -> Option<&IndexedUser> {
        match self.mode {
            Mode::Personal => self.users.first(),
            Mode::Gateway => None,
        }
    }

    /// Whether pages for `author`'s notes and profile ask search engines not
    /// to index them: in personal mode everything but the owner's own
    /// content (other people's notes are only here because they reply to
    /// or mention the owner). Gateway mode indexes everything.
    pub fn noindex(&self, author: &[u8; 32]) -> bool {
        self.owner().is_some_and(|owner| &owner.pubkey != author)
    }
}

/// Parse a pubkey given as an `npub1…` or 64-char hex string.
fn parse_pubkey(s: &str) -> Result<[u8; 32], ConfigError> {
    let s = s.trim();
    let pk = if s.starts_with("npub1") {
        PublicKey::from_bech32(s).map_err(|e| err(format!("invalid npub '{s}': {e}")))?
    } else {
        PublicKey::from_hex(s).map_err(|e| err(format!("invalid pubkey '{s}': {e}")))?
    };
    Ok(pk.to_bytes())
}

fn load_users_file(path: &Path) -> Result<Vec<IndexedUser>, ConfigError> {
    let json = std::fs::read_to_string(path)
        .map_err(|e| err(format!("reading users file {}: {e}", path.display())))?;
    parse_users_json(&json).map_err(|e| err(format!("users file {}: {e}", path.display())))
}

/// Parse a NIP-05 `nostr.json` document (`{"names": {"jb55": "<hex>"}}`)
/// into indexed users, sorted by name. The `relays` key is ignored.
fn parse_users_json(json: &str) -> Result<Vec<IndexedUser>, ConfigError> {
    let doc: serde_json::Value =
        serde_json::from_str(json).map_err(|e| err(format!("invalid JSON: {e}")))?;
    let names = doc
        .get("names")
        .and_then(|n| n.as_object())
        .ok_or_else(|| err("missing \"names\" object"))?;

    let mut users = Vec::with_capacity(names.len());
    for (name, value) in names {
        validate_username(name).map_err(|e| err(format!("entry '{name}': {e}")))?;
        let hex = value
            .as_str()
            .ok_or_else(|| err(format!("entry '{name}': pubkey must be a hex string")))?;
        let pubkey = parse_hex_pubkey(hex).map_err(|e| err(format!("entry '{name}': {e}")))?;
        users.push(IndexedUser {
            name: Some(name.clone()),
            pubkey,
        });
    }
    users.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(users)
}

fn parse_hex_pubkey(s: &str) -> Result<[u8; 32], ConfigError> {
    let bytes = hex::decode(s).map_err(|e| err(format!("invalid hex pubkey '{s}': {e}")))?;
    bytes
        .try_into()
        .map_err(|_| err(format!("pubkey '{s}' is not 32 bytes")))
}

/// Check a username is usable as a URL prefix without colliding with other
/// routes: `[a-z0-9-_.]`, 3–15 chars, not a file-looking name, NIP-19 prefix,
/// reserved route or year.
pub fn validate_username(name: &str) -> Result<(), ConfigError> {
    let len = name.chars().count();
    if !(3..=15).contains(&len) {
        return Err(err(format!("username must be 3-15 characters, got {len}")));
    }
    if let Some(c) = name
        .chars()
        .find(|c| !matches!(c, 'a'..='z' | '0'..='9' | '-' | '_' | '.'))
    {
        return Err(err(format!(
            "username may only contain a-z 0-9 - _ . (found '{c}')"
        )));
    }
    if name.ends_with(".png") || name.ends_with(".json") {
        return Err(err("username may not end in .png or .json"));
    }
    if let Some(p) = NIP19_PREFIXES.iter().find(|p| name.starts_with(*p)) {
        return Err(err(format!(
            "username may not start with the NIP-19 prefix {p}"
        )));
    }
    if RESERVED_ROUTES.contains(&name) {
        return Err(err(format!("username '{name}' is a reserved route")));
    }
    if name.chars().all(|c| c.is_ascii_digit()) {
        return Err(err(
            "username may not be all digits (ambiguous with a year)",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{CommandFactory, FromArgMatches};

    const JB55_HEX: &str = "32e1827635450ebb3c5a7d12c1f8e7b2b514439ac10a67eef3d9fd9c5c68e245";
    const JB55_NPUB: &str = "npub1xtscya34g58tk0z605fvr788k263gsu6cy9x0mhnm87echrgufzsevkk5s";

    /// Parse `args` (program name included) with every env fallback
    /// disabled, so tests are independent of the process environment.
    fn parse(args: &[&str]) -> Result<Config, String> {
        let cmd = Cli::command().mut_args(|a| a.env(None));
        let matches = cmd.try_get_matches_from(args).map_err(|e| e.to_string())?;
        let cli = Cli::from_arg_matches(&matches).map_err(|e| e.to_string())?;
        Config::from_cli(cli).map_err(|e| e.to_string())
    }

    fn jb55_bytes() -> [u8; 32] {
        hex::decode(JB55_HEX).unwrap().try_into().unwrap()
    }

    #[test]
    fn default_config_matches_previous_hardcoded_values() {
        let cfg = parse(&["notecrumbs"]).unwrap();
        assert_eq!(
            cfg,
            Config {
                mode: Mode::Gateway,
                base_url: "https://damus.io".to_string(),
                bind: "0.0.0.0:3000".parse().unwrap(),
                db_dir: PathBuf::from("."),
                relays: vec![
                    "wss://relay.damus.io".to_string(),
                    "wss://nostr.wine".to_string(),
                    "wss://nos.lol".to_string(),
                ],
                users: vec![],
            }
        );
        assert!(cfg.fetch_on_demand());
        assert!(cfg.owner().is_none());
    }

    #[test]
    fn flags_override_defaults() {
        let cfg = parse(&[
            "notecrumbs",
            "--bind",
            "127.0.0.1:8080",
            "--db-dir",
            "/tmp/nc",
            "--base-url",
            "https://jb55.com",
            "--relay",
            "wss://a.example",
            "--relay",
            "wss://b.example,wss://c.example",
        ])
        .unwrap();
        assert_eq!(cfg.bind, "127.0.0.1:8080".parse().unwrap());
        assert_eq!(cfg.db_dir, PathBuf::from("/tmp/nc"));
        assert_eq!(cfg.base_url, "https://jb55.com");
        assert_eq!(
            cfg.relays,
            ["wss://a.example", "wss://b.example", "wss://c.example"]
        );
    }

    #[test]
    fn base_url_trailing_slash_is_trimmed() {
        let cfg = parse(&["notecrumbs", "--base-url", "https://jb55.com/"]).unwrap();
        assert_eq!(cfg.base_url, "https://jb55.com");
    }

    #[test]
    fn personal_mode_requires_npub() {
        let e = parse(&["notecrumbs", "--mode", "personal"]).unwrap_err();
        assert!(e.contains("--npub"), "{e}");
    }

    #[test]
    fn personal_mode_accepts_npub_and_hex() {
        for key in [JB55_NPUB, JB55_HEX] {
            let cfg = parse(&["notecrumbs", "--mode", "personal", "--npub", key]).unwrap();
            assert_eq!(cfg.mode, Mode::Personal);
            assert!(!cfg.fetch_on_demand());
            let owner = IndexedUser {
                name: None,
                pubkey: jb55_bytes(),
            };
            assert_eq!(cfg.users, vec![owner.clone()]);
            assert_eq!(cfg.owner(), Some(&owner));
            assert_eq!(cfg.user_by_prefix(None), Some(&owner));
            assert_eq!(cfg.user_by_pubkey(&jb55_bytes()), Some(&owner));
        }
    }

    #[test]
    fn personal_mode_rejects_bad_npub_and_users_file() {
        assert!(parse(&["notecrumbs", "--mode", "personal", "--npub", "nope"]).is_err());
        let e = parse(&[
            "notecrumbs",
            "--mode",
            "personal",
            "--npub",
            JB55_HEX,
            "--users",
            "users.json",
        ])
        .unwrap_err();
        assert!(e.contains("gateway"), "{e}");
    }

    #[test]
    fn gateway_mode_rejects_npub() {
        let e = parse(&["notecrumbs", "--npub", JB55_HEX]).unwrap_err();
        assert!(e.contains("personal"), "{e}");
    }

    #[test]
    fn gateway_mode_loads_users_file() {
        let dir = std::env::temp_dir().join(format!("notecrumbs-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("nostr.json");
        std::fs::write(&path, format!(r#"{{"names": {{"jb55": "{JB55_HEX}"}}}}"#)).unwrap();

        let cfg = parse(&["notecrumbs", "--users", path.to_str().unwrap()]).unwrap();
        std::fs::remove_dir_all(&dir).ok();

        assert_eq!(cfg.mode, Mode::Gateway);
        assert!(cfg.owner().is_none());
        let jb55 = cfg.user_by_prefix(Some("jb55")).unwrap();
        assert_eq!(jb55.pubkey, jb55_bytes());
        assert_eq!(cfg.user_by_pubkey(&jb55_bytes()), Some(jb55));
        assert!(cfg.user_by_prefix(None).is_none());
    }

    #[test]
    fn missing_users_file_is_an_error() {
        let e = parse(&["notecrumbs", "--users", "/nonexistent/nostr.json"]).unwrap_err();
        assert!(e.contains("/nonexistent/nostr.json"), "{e}");
    }

    #[test]
    fn users_json_parses_hex_keys_and_ignores_relays() {
        let other = "a".repeat(64);
        let json = format!(
            r#"{{"names": {{"zed": "{other}", "jb55": "{JB55_HEX}"}},
                "relays": {{"{JB55_HEX}": ["wss://relay.damus.io"]}}}}"#
        );
        let users = parse_users_json(&json).unwrap();
        assert_eq!(
            users,
            vec![
                IndexedUser {
                    name: Some("jb55".to_string()),
                    pubkey: jb55_bytes(),
                },
                IndexedUser {
                    name: Some("zed".to_string()),
                    pubkey: [0xaa; 32],
                },
            ]
        );
    }

    #[test]
    fn users_json_rejects_bad_entries() {
        let short = r#"{"names": {"jb55": "abcd"}}"#;
        assert!(parse_users_json(short).is_err());
        let not_hex = format!(r#"{{"names": {{"jb55": "{}"}}}}"#, "z".repeat(64));
        assert!(parse_users_json(&not_hex).is_err());
        let not_string = r#"{"names": {"jb55": 5}}"#;
        assert!(parse_users_json(not_string).is_err());
        assert!(parse_users_json(r#"{"relays": {}}"#).is_err());
        assert!(parse_users_json("not json").is_err());

        let bad_name = format!(r#"{{"names": {{"npub1abc": "{JB55_HEX}"}}}}"#);
        let e = parse_users_json(&bad_name).unwrap_err().to_string();
        assert!(e.contains("npub1abc"), "error should name the entry: {e}");
    }

    #[test]
    fn noindex_only_strangers_in_personal_mode() {
        let owner = parse(&["nc", "--mode", "personal", "--npub", JB55_NPUB]).unwrap();
        let jb55 = owner.users[0].pubkey;
        let stranger = [7u8; 32];
        assert!(!owner.noindex(&jb55));
        assert!(owner.noindex(&stranger));

        let gateway = Config {
            mode: Mode::Gateway,
            users: vec![IndexedUser {
                name: Some("jb55".to_string()),
                pubkey: jb55,
            }],
            ..owner
        };
        assert!(!gateway.noindex(&jb55));
        assert!(!gateway.noindex(&stranger));
    }

    #[test]
    fn validate_username_accepts() {
        for name in ["jb55", "alice.b", "a_b-c", "abc", "fifteen-chars-x"] {
            assert!(validate_username(name).is_ok(), "{name}");
        }
    }

    #[test]
    fn validate_username_rejects() {
        for name in [
            "ab",
            "sixteen-chars-xx",
            "Alice",
            "al ice",
            "alicé",
            "alice.png",
            "alice.json",
            "npub1abc",
            "nevent1x",
            "sitemap.xml",
            "robots.txt",
            "metrics",
            "fonts",
            "2024",
        ] {
            assert!(validate_username(name).is_err(), "{name}");
        }
    }
}

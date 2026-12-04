//! The `[server]` table: how this machine exposes its sessions over HTTP.
//!
//! This lives in core rather than in `claude-commander-server` for two reasons,
//! both of which are about *who writes the file* rather than who serves the
//! requests:
//!
//! 1. [`ConfigStore::mutate`](super::ConfigStore::mutate) persists by
//!    re-serialising the whole [`Config`](super::Config), so a table core does
//!    not model is **deleted** on the next write. While `[server]` lived only in
//!    the server crate, any settings-modal edit (or a `PATCH /config`) silently
//!    wiped the operator's bind address and bearer token.
//! 2. The settings UI that edits these values lives in `claude-commander-tui`,
//!    which must not depend on the server crate (that would pull axum/tower into
//!    the terminal frontend).
//!
//! Nothing about the *server* moved: the router, auth middleware, handlers and
//! the `check_no_auth_bind` policy all stay in `claude-commander-server`, and the
//! dependency direction is still server → core. What core owns is the persisted
//! data, its defaults and the `CC_SERVER_*` environment layer over them
//! ([`ServerConfig::with_env_overrides`]); the server binary layers its own CLI
//! flags on top.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;

use figment::{
    Figment, Provider,
    providers::{Env, Serialized},
};
use serde::{Deserialize, Serialize};

/// The default loopback bind address.
fn default_bind() -> IpAddr {
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

/// The default listen port.
fn default_port() -> u16 {
    7878
}

/// Server settings, persisted as the `[server]` table of `config.toml`:
///
/// ```toml
/// [server]
/// auto_start = true
/// bind = "127.0.0.1"
/// port = 7878
/// token = "..."
/// ```
///
/// `Debug` is hand-written to redact `token`, matching
/// [`RemoteServerConfig`](super::RemoteServerConfig). This is prophylactic
/// rather than a fix for a known leak — no `{:?}` of the enclosing `Config` was
/// found in core when this was written — and that is the point: redacting at the
/// value means the next `{:?}` anyone adds, anywhere, is safe without their
/// having to know.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    /// Start the HTTP server in-process when the TUI launches, and take it down
    /// when the TUI exits. Off by default — a listening socket is opt-in.
    ///
    /// Overridable per-run by the `claude-commander` binary's `--serve` /
    /// `--no-serve` flags. Read once at startup, so a change needs a restart.
    pub auto_start: bool,
    /// Interface to bind. Defaults to `127.0.0.1` (loopback only), so the
    /// default configuration is not reachable from the network.
    pub bind: IpAddr,
    /// Port to listen on. Defaults to `7878`.
    pub port: u16,
    /// Pre-shared bearer token. `None` means "no token configured": the
    /// standalone server then generates a one-time token and logs it, while the
    /// TUI's embedded server generates one and persists it back here, so a
    /// client only has to be paired once.
    pub token: Option<String>,
    /// TLS certificate path (PEM). Only used when the server crate's `tls`
    /// feature is built.
    pub tls_cert_path: Option<PathBuf>,
    /// TLS private-key path (PEM). Only used when the server crate's `tls`
    /// feature is built.
    pub tls_key_path: Option<PathBuf>,
    /// CORS allowlist of permitted origins. Empty means same-origin/deny
    /// (browsers can't call `/api` cross-origin unless listed here).
    pub cors_allowed_origins: Vec<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            auto_start: false,
            bind: default_bind(),
            port: default_port(),
            token: None,
            tls_cert_path: None,
            tls_key_path: None,
            cors_allowed_origins: Vec::new(),
        }
    }
}

impl ServerConfig {
    /// This table as a server started now would run it: the `CC_SERVER_*`
    /// environment overrides layered over the file's values.
    ///
    /// Core's own loader is file-only (no env provider), so this is the one
    /// place the environment gets a say. It lives here rather than in the
    /// server crate so that everything that must agree with the server about
    /// what it will run with — the standalone binary and the TUI's embedded
    /// server — applies one rule.
    /// The server binary's CLI flags layer on top of this, in that crate.
    ///
    /// Also returns which keys the environment replaced, and with which
    /// variable, so a refusal over a value the operator will not find in
    /// config.toml can say where it came from ([`McpConflict::attributed`]).
    ///
    /// [`McpConflict::attributed`]: super::McpConflict::attributed
    pub fn with_env_overrides(self) -> Result<(Self, ServerOverrides), Box<figment::Error>> {
        self.overlaid(Env::prefixed(ENV_PREFIX))
    }

    /// `self` with `overrides` merged over it, and the keys `overrides` named
    /// attributed to their `CC_SERVER_*` variables — the seam
    /// [`Self::with_env_overrides`] is tested through, since `Env` reads the
    /// process-global environment.
    fn overlaid(
        self,
        overrides: impl Provider,
    ) -> Result<(Self, ServerOverrides), Box<figment::Error>> {
        let named = overrides.data().map_err(Box::new)?;
        let mut sources = ServerOverrides::default();
        for key in named.values().flat_map(|dict| dict.keys()) {
            // An unknown `CC_SERVER_*` key sets nothing, so attributes nothing.
            if let Some(&(key, var)) = ENV_VARIABLES.iter().find(|(k, _)| k == key) {
                sources.set(key, var);
            }
        }
        let resolved = Figment::from(Serialized::defaults(self))
            .merge(overrides)
            .extract()
            .map_err(Box::new)?;
        Ok((resolved, sources))
    }
}

/// The prefix of the environment variables that override `[server]` keys.
const ENV_PREFIX: &str = "CC_SERVER_";

/// Each `[server]` key and the variable that overrides it, spelled as
/// `Env::prefixed(ENV_PREFIX)` reads it (figment lowercases the remainder into
/// the key). Static rather than formatted so an attribution is a
/// `&'static str`; a test pins it to the struct's fields and the prefix.
const ENV_VARIABLES: &[(&str, &str)] = &[
    ("auto_start", "CC_SERVER_AUTO_START"),
    ("bind", "CC_SERVER_BIND"),
    ("port", "CC_SERVER_PORT"),
    ("token", "CC_SERVER_TOKEN"),
    ("tls_cert_path", "CC_SERVER_TLS_CERT_PATH"),
    ("tls_key_path", "CC_SERVER_TLS_KEY_PATH"),
    ("cors_allowed_origins", "CC_SERVER_CORS_ALLOWED_ORIGINS"),
];

/// Which `[server]` keys a layer above config.toml replaced, and what
/// replaced each — a `CC_SERVER_*` variable ([`ServerConfig::with_env_overrides`])
/// or a frontend's own flag (the server binary's `--port`, recorded with
/// [`Self::set`]). Keyed by the config.toml key name. Empty means every value
/// is the file's (or its default).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerOverrides(BTreeMap<&'static str, &'static str>);

impl ServerOverrides {
    /// What supplied `key`'s value, when something other than the file did.
    pub fn source(&self, key: &str) -> Option<&'static str> {
        self.0.get(key).copied()
    }

    /// Record that `source` supplied `key`'s value, replacing any earlier
    /// attribution (a later layer wins, as it does for the value).
    pub fn set(&mut self, key: &'static str, source: &'static str) {
        self.0.insert(key, source);
    }
}

/// Whether a CORS allowlist entry can never match a browser's `Origin` header.
///
/// The server turns each entry into a `HeaderValue` and `tower-http`'s
/// `AllowOrigin::list` compares it byte-for-byte with the request's `Origin`
/// (`claude-commander-server` `router.rs`, `cors_layer`). A browser serialises
/// that header as `scheme://host[:port]` — no userinfo, path, query or
/// fragment, scheme and host in lower case (WHATWG HTML "ASCII serialization
/// of an origin"). So `https://cc.example.com/` or `HTTPS://cc.example.com` is
/// accepted by the server and silently never matches.
///
/// Valid here: a lower-case scheme, `://`, and an authority that passes the
/// same host rule as MCP Allowed Hosts ([`super::invalid_allowed_host`]) and
/// parses as a URI authority (so an IPv6 host must be bracketed), with no
/// explicit default port for the scheme (`https://x:443` is sent as
/// `https://x`). Surrounding whitespace is ignored, as `cors_layer` trims each
/// entry before building its header value. The opaque
/// origin `null` is refused: it matches every sandboxed iframe and `file://`
/// page, which is never what an allowlist means.
pub fn invalid_cors_origin(entry: &str) -> bool {
    let entry = entry.trim();
    let Some((scheme, authority)) = entry.split_once("://") else {
        return true;
    };
    let scheme_ok = scheme.starts_with(|c: char| c.is_ascii_lowercase())
        && scheme
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '+' | '-' | '.'));
    if !scheme_ok
        || authority.chars().any(|c| c.is_ascii_uppercase())
        || super::invalid_allowed_host(authority)
    {
        return true;
    }
    let Ok(parsed) = http::uri::Authority::try_from(authority) else {
        return true;
    };
    // A browser omits the scheme's default port from `Origin`, so an entry
    // spelling it out is one byte-comparison can never equal.
    parsed
        .port_u16()
        .is_some_and(|port| Some(port) == scheme_default_port(scheme))
}

/// The default port of a WHATWG "special" scheme, which an origin's
/// serialisation leaves out (URL Standard, "special scheme" table).
fn scheme_default_port(scheme: &str) -> Option<u16> {
    match scheme {
        "http" | "ws" => Some(80),
        "https" | "wss" => Some(443),
        "ftp" => Some(21),
        _ => None,
    }
}

impl std::fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the token — redact its presence, not its value.
        f.debug_struct("ServerConfig")
            .field("auto_start", &self.auto_start)
            .field("bind", &self.bind)
            .field("port", &self.port)
            .field("token", &super::redacted_token(&self.token))
            .field("tls_cert_path", &self.tls_cert_path)
            .field("tls_key_path", &self.tls_key_path)
            .field("cors_allowed_origins", &self.cors_allowed_origins)
            .finish()
    }
}

/// Write `token` into the `[server]` table of the `config.toml` at
/// `config_path`, leaving the rest of the file — including comments and
/// formatting — exactly as it was. See
/// [`persist_table_token`](super::persist_table_token) for why this is a
/// surgical edit rather than a whole-config re-serialise.
pub fn persist_token(config_path: &std::path::Path, token: &str) -> crate::error::Result<()> {
    super::persist_table_token(config_path, "server", token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cors_origins_must_be_what_a_browser_sends() {
        for ok in [
            "http://localhost:3000",
            "https://cc.example.com",
            "http://127.0.0.1:5173",
            "http://[::1]:5173",
            " https://cc.example.com ",
            "chrome-extension://abcdef",
            // Only the scheme's *own* default port is dropped.
            "http://cc.example.com:443",
            "https://cc.example.com:80",
            "https://cc.example.com:8443",
        ] {
            assert!(!invalid_cors_origin(ok), "{ok:?} should be accepted");
        }
        for bad in [
            "",
            "(none)",
            "localhost:3000",
            "http://",
            "http://localhost:3000/",
            "https://cc.example.com/app",
            "https://cc.example.com?x",
            "https://cc.example.com#x",
            "HTTPS://cc.example.com",
            "https://CC.example.com",
            "http://user@cc.example.com",
            "http://cc.example.com:",
            "http://cc.example.com:port",
            "http://::1",
            "http://bad host",
            "null",
            // A browser leaves a scheme's default port out of `Origin`.
            "http://cc.example.com:80",
            "https://cc.example.com:443",
            " https://cc.example.com:443 ",
            "ws://cc.example.com:80",
            "wss://cc.example.com:443",
        ] {
            assert!(invalid_cors_origin(bad), "{bad:?} should be refused");
        }
    }

    #[test]
    fn defaults_are_off_loopback_7878_no_token() {
        let cfg = ServerConfig::default();
        assert!(!cfg.auto_start, "a listening socket must be opt-in");
        assert_eq!(cfg.bind, IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(cfg.port, 7878);
        assert!(cfg.token.is_none());
        assert!(cfg.cors_allowed_origins.is_empty());
    }

    #[test]
    fn debug_redacts_the_token() {
        let cfg = ServerConfig {
            token: Some("sekret".into()),
            ..Default::default()
        };
        let rendered = format!("{cfg:?}");
        assert!(
            !rendered.contains("sekret"),
            "token leaked through Debug: {rendered}"
        );
        assert!(rendered.contains("<redacted>"), "{rendered}");

        // Absence is reported as absence, not as a redacted value.
        let empty = format!("{:?}", ServerConfig::default());
        assert!(empty.contains("None"), "{empty}");
    }

    /// Persisting a generated token happens on a launch where the operator did
    /// nothing but start the TUI, so it must not strip their comments or reorder
    /// their file.
    #[test]
    fn persist_token_preserves_comments_and_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = "\
# My carefully commented config.
branch_prefix = \"wt/\"  # trailing comment

[[programs]]
label = \"Claude\"
command = \"claude\"

[server]
# Reachable from the LAN so my phone can connect.
bind = \"0.0.0.0\"
port = 7878
";
        std::fs::write(&path, original).unwrap();

        persist_token(&path, "generated-token").unwrap();

        let after = std::fs::read_to_string(&path).unwrap();
        assert!(
            after.contains("# My carefully commented config."),
            "{after}"
        );
        assert!(after.contains("# trailing comment"), "{after}");
        assert!(
            after.contains("# Reachable from the LAN so my phone can connect."),
            "{after}"
        );
        assert!(after.contains("token = \"generated-token\""), "{after}");
        // And the existing values are untouched.
        let cfg: super::super::Config = super::super::Config::load_from_path(&path).unwrap();
        assert_eq!(cfg.server.bind.to_string(), "0.0.0.0");
        assert_eq!(cfg.branch_prefix, "wt/");
        assert_eq!(cfg.server.token.as_deref(), Some("generated-token"));
    }

    /// With no `CC_SERVER_*` variables set, the env layer is the identity —
    /// including an absent token, which must stay absent. It is deliberately
    /// not tested *with* them set: `Env` reads the real process environment,
    /// which is global to the test binary, so a mutating test would make its
    /// neighbours order-dependent. [`ServerConfig::overlaid`] is tested instead.
    #[test]
    fn env_overrides_pass_the_file_values_through_untouched() {
        let base = ServerConfig {
            auto_start: true,
            port: 9999,
            token: Some("sekret".into()),
            ..Default::default()
        };
        assert_eq!(base.clone().with_env_overrides().unwrap().0, base);
        let bare = ServerConfig::default();
        assert_eq!(bare.clone().with_env_overrides().unwrap().0, bare);
    }

    /// An override replaces exactly the keys it names, in the flat shape
    /// `Env::prefixed("CC_SERVER_")` produces (`CC_SERVER_PORT` → `port`).
    #[test]
    fn overrides_replace_only_the_keys_they_name() {
        use figment::providers::{Format, Toml};
        let base = ServerConfig {
            bind: "0.0.0.0".parse().unwrap(),
            token: Some("file".into()),
            ..Default::default()
        };
        let (overlaid, _) = base
            .clone()
            .overlaid(Toml::string("port = 9001\ntoken = \"env\""))
            .unwrap();
        assert_eq!(
            overlaid,
            ServerConfig {
                port: 9001,
                token: Some("env".into()),
                ..base
            }
        );
    }

    /// Each overridden key reports the `CC_SERVER_*` variable that set it, so a
    /// refusal can say where a value the operator cannot find in config.toml
    /// came from; a key the layer left alone reports nothing.
    #[test]
    fn overrides_report_the_variable_each_key_came_from() {
        use figment::providers::{Format, Toml};
        let (_, overrides) = ServerConfig::default()
            .overlaid(Toml::string("port = 9001\ntoken = \"env\""))
            .unwrap();
        assert_eq!(overrides.source("port"), Some("CC_SERVER_PORT"));
        assert_eq!(overrides.source("token"), Some("CC_SERVER_TOKEN"));
        assert_eq!(overrides.source("bind"), None);

        let (_, none) = ServerConfig::default().overlaid(Toml::string("")).unwrap();
        assert_eq!(none, ServerOverrides::default());
    }

    /// A later layer (the server binary's `--port`) replaces the earlier
    /// attribution rather than sitting beside it.
    #[test]
    fn a_later_override_replaces_the_attribution() {
        let mut overrides = ServerOverrides::default();
        overrides.set("port", "CC_SERVER_PORT");
        overrides.set("port", "--port");
        assert_eq!(overrides.source("port"), Some("--port"));
    }

    /// The variable table names every `[server]` key, each as
    /// `Env::prefixed(ENV_PREFIX)` spells it — so adding a field without a row
    /// fails here rather than leaving its override unattributed.
    #[test]
    fn every_server_key_has_its_env_variable() {
        let serde_json::Value::Object(fields) =
            serde_json::to_value(ServerConfig::default()).unwrap()
        else {
            panic!("ServerConfig serialises as a table");
        };
        let mut keys: Vec<&str> = ENV_VARIABLES.iter().map(|(key, _)| *key).collect();
        keys.sort_unstable();
        let mut expected: Vec<&str> = fields.keys().map(String::as_str).collect();
        expected.sort_unstable();
        assert_eq!(keys, expected);
        for (key, var) in ENV_VARIABLES {
            assert_eq!(*var, format!("{ENV_PREFIX}{}", key.to_uppercase()));
        }
    }

    /// A config file with no `[server]` table yet gains one.
    #[test]
    fn persist_token_creates_a_missing_server_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "branch_prefix = \"wt/\"\n").unwrap();

        persist_token(&path, "generated-token").unwrap();

        let cfg = super::super::Config::load_from_path(&path).unwrap();
        assert_eq!(cfg.server.token.as_deref(), Some("generated-token"));
        assert_eq!(cfg.branch_prefix, "wt/");
    }

    /// An inline `server = { … }` table must be edited in place, not replaced.
    ///
    /// Regression test: `contains_table` is false for the inline spelling, so a
    /// "create it if missing" check written against that predicate silently
    /// deleted the operator's bind address and port — while writing a `[server ]`
    /// header in their place.
    #[test]
    fn persist_token_preserves_an_inline_server_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "branch_prefix = \"wt/\"\nserver = { bind = \"0.0.0.0\", port = 9999 }\n",
        )
        .unwrap();

        persist_token(&path, "generated").unwrap();

        let after = super::super::Config::load_from_path(&path).unwrap();
        assert_eq!(after.server.port, 9999, "port must survive");
        assert_eq!(
            after.server.bind.to_string(),
            "0.0.0.0",
            "bind must survive"
        );
        assert_eq!(after.server.token.as_deref(), Some("generated"));
        assert_eq!(after.branch_prefix, "wt/");
    }

    #[test]
    fn persist_token_rewrites_an_existing_token() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[server]\ntoken = \"old\"\n").unwrap();

        persist_token(&path, "new").unwrap();

        let cfg = super::super::Config::load_from_path(&path).unwrap();
        assert_eq!(cfg.server.token.as_deref(), Some("new"));
    }

    /// The file carries a bearer token, so it must not be group/world-readable.
    #[cfg(unix)]
    #[test]
    fn persist_token_keeps_the_file_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        persist_token(&path, "generated-token").unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "config.toml must stay owner-only, got {mode:o}"
        );
    }
}

//! The `[mcp]` table: how this machine exposes its sessions to an MCP client.
//!
//! The MCP listener itself lives in `claude-commander-server` (its `mcp`
//! module); this is only the persisted data, and it is in core for the same
//! reason `[server]` is (see [`super::ServerConfig`]):
//! [`ConfigStore::mutate`](super::ConfigStore::mutate) re-serialises the whole
//! [`Config`](super::Config), so a table core does not model is deleted by the
//! next settings edit — which here would mean the MCP bearer token, and with it
//! every connector configured against it.
//!
//! The MCP token is deliberately a *separate* credential from `[server] token`.
//! The admin token drives the whole HTTP API (create, delete, attach, send
//! keys); the MCP token is handed to a third party (an MCP portal, a chat
//! connector), so it must only ever unlock what the MCP listener exposes.

use std::net::{IpAddr, Ipv4Addr};

use serde::{Deserialize, Serialize};

/// The default loopback bind address.
fn default_bind() -> IpAddr {
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

/// The default MCP listen port: near the API's 7878, but its own.
fn default_port() -> u16 {
    7880
}

/// The loopback `Host` values a local MCP client sends. An entry without a
/// port matches any port (rmcp-3.12.1 `host_is_allowed`,
/// `src/transport/streamable_http_server/tower.rs:1100-1113`: a `None` port
/// matches unconditionally).
pub fn default_allowed_hosts() -> Vec<String> {
    ["localhost", "127.0.0.1", "::1"]
        .into_iter()
        .map(String::from)
        .collect()
}

/// Whether an Allowed Hosts entry can never match a request's `Host`.
///
/// rmcp parses each entry with `http::uri::Authority::try_from` and, when that
/// fails, falls back to comparing the raw (lower-cased, bracket-trimmed) string
/// against the request's host (rmcp-3.12.1 `parse_allowed_authority`,
/// `src/transport/streamable_http_server/tower.rs:1087-1098`). So a URL-shaped
/// entry — `https://cc.example.com`, `cc.example.com/mcp` — is not refused
/// there; it is kept as a literal that no `Host` header ever equals, and the
/// operator's intended host is rejected with no hint why.
///
/// Valid here: a bare IP literal (`::1`, which `Authority` cannot parse but
/// the raw fallback matches), or an authority with no userinfo whose host is an
/// IP literal or a DNS-shaped name, with an optional numeric port.
pub fn invalid_allowed_host(entry: &str) -> bool {
    let entry = entry.trim();
    if entry.parse::<IpAddr>().is_ok() {
        return false;
    }
    let Ok(authority) = http::uri::Authority::try_from(entry) else {
        return true;
    };
    if authority.as_str().contains('@') {
        return true;
    }
    let host = authority.host();
    // `Authority` admits an empty or non-numeric port, which `port_u16` then
    // reads as no port at all (http-1.4.2 `Authority::port`,
    // `src/uri/authority.rs:180-185`, drops one that fails to parse) — so rmcp
    // would match the host on *any* port. Whatever follows the host must be
    // nothing or `:` and a real port.
    let port_ok = match &authority.as_str()[host.len()..] {
        "" => true,
        rest => rest
            .strip_prefix(':')
            .is_some_and(|p| p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok()),
    };
    if !port_ok {
        return true;
    }
    let ip_literal = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host)
        .parse::<IpAddr>()
        .is_ok();
    let dns_name = !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'));
    !(ip_literal || dns_name)
}

/// What the MCP listener lets a client do: `[mcp] access`.
///
/// One switch for every tool that changes something (sending a session a
/// message, creating, restarting or stopping a session). At [`Self::Read`]
/// those tools are not registered at all, so a client never sees them listed
/// and a call to one is an unknown tool. Anything other than `"read"` or
/// `"write"` fails the config load rather than being read as either.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpAccess {
    /// Questions only: the read tools.
    #[default]
    Read,
    /// The read tools plus `send_message`, `create_session`,
    /// `restart_session` and `kill_session`.
    Write,
}

impl McpAccess {
    /// Whether the write tools are served.
    pub fn allows_write(self) -> bool {
        self == Self::Write
    }
}

/// MCP settings, persisted as the `[mcp]` table of `config.toml`:
///
/// ```toml
/// [mcp]
/// enabled = true
/// bind = "127.0.0.1"
/// port = 7880
/// token = "..."
/// allowed_hosts = ["localhost", "127.0.0.1", "::1", "commander.example.com"]
/// access = "read"
/// include_remote_servers = false
/// ```
///
/// Unknown keys are ignored rather than rejected, so a config written for a
/// build with more `[mcp]` settings still loads.
///
/// `Debug` is hand-written to redact `token`, like [`super::ServerConfig`].
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpConfig {
    /// Run the MCP listener whenever the server runs (the TUI's `--serve` /
    /// `[server] auto_start`, or the standalone server binary). Off by default;
    /// with no server running, nothing listens regardless.
    pub enabled: bool,
    /// Interface to bind. Defaults to loopback.
    pub bind: IpAddr,
    /// Port to listen on. Defaults to `7880` — a separate port from the API, so
    /// a tunnel routed to it cannot reach `/api`, `/ws/attach` or the web UI.
    pub port: u16,
    /// Bearer token MCP clients must present. `None` means one is generated and
    /// written back here on the first run with `enabled = true`. Never the same
    /// value as `[server] token`.
    pub token: Option<String>,
    /// `Host` header values the listener accepts (DNS-rebinding protection).
    /// Defaults to loopback; a reverse proxy or tunnel that forwards its own
    /// hostname must be added here (`"commander.example.com"`, or with a port,
    /// `"commander.example.com:443"`). An empty list falls back to the loopback
    /// default rather than accepting every host.
    pub allowed_hosts: Vec<String>,
    /// Whether the tools that change things are served ([`McpAccess`]).
    /// Defaults to read-only.
    pub access: McpAccess,
    /// Also answer about the sessions on every `[[remote_servers]]` entry, not
    /// only this machine's. Off by default: it extends the MCP token's reach to
    /// every remote server this config holds a token for.
    pub include_remote_servers: bool,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: default_bind(),
            port: default_port(),
            token: None,
            allowed_hosts: default_allowed_hosts(),
            access: McpAccess::Read,
            include_remote_servers: false,
        }
    }
}

impl McpConfig {
    /// The `Host` allow-list to enforce: the configured one, or the loopback
    /// default when it is empty. Never "allow every host", which is what an
    /// empty list means to the MCP transport (rmcp-3.12.1 `host_is_allowed`,
    /// `src/transport/streamable_http_server/tower.rs:1101-1104`, returns `true`
    /// for an empty list).
    pub fn effective_allowed_hosts(&self) -> Vec<String> {
        if self.allowed_hosts.is_empty() {
            default_allowed_hosts()
        } else {
            self.allowed_hosts.clone()
        }
    }

    /// The configured Allowed Hosts entries that can never match a request
    /// (see [`invalid_allowed_host`]), in order.
    pub fn invalid_allowed_hosts(&self) -> impl Iterator<Item = &str> {
        self.allowed_hosts
            .iter()
            .map(String::as_str)
            .filter(|h| invalid_allowed_host(h))
    }

    /// Every way this table, enabled, conflicts with the server beside it —
    /// the rule the server's start-up refusal (`mcp_preflight`) and the
    /// settings modal share, so the two cannot disagree about what is refused.
    /// `admin` is the token the API actually enforces (`[server] token`, or
    /// one given on the command line). A disabled table binds and serves
    /// nothing, so it conflicts with nothing. Token conflicts come first.
    pub fn conflicts(&self, server: &super::ServerConfig, admin: Option<&str>) -> Vec<McpConflict> {
        if !self.enabled {
            return Vec::new();
        }
        let mut conflicts = Vec::new();
        // An absent or empty token on either side is no token and reuses
        // nothing.
        if matches!(
            (self.token.as_deref(), admin),
            (Some(mcp), Some(admin)) if !mcp.is_empty() && mcp == admin
        ) {
            conflicts.push(McpConflict::token());
        }
        // Port 0 (ephemeral) on both sides binds two different ports.
        if self.port != 0 && self.port == server.port {
            conflicts.push(McpConflict::port(self.port));
        }
        conflicts
    }
}

/// A rule an enabled `[mcp]` breaks against `[server]`
/// ([`McpConfig::conflicts`]), and where the `[server]` side's value came from.
/// Its `Display` is the refusal both the server and the settings modal show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McpConflict {
    /// Which rule is broken.
    pub kind: McpConflictKind,
    /// What supplied the conflicting `[server]` value, when config.toml did
    /// not: a `CC_SERVER_*` variable or a server flag. `None` from
    /// [`McpConfig::conflicts`], which sees values only; the server fills it
    /// in with [`Self::attributed`].
    pub server_source: Option<&'static str>,
}

/// The rules [`McpConflict`] reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpConflictKind {
    /// `[mcp] token` is the admin token. The MCP token is handed to third
    /// parties, so sharing it would hand them the whole API.
    Token,
    /// `[mcp] port` is the `[server] port`. The MCP listener exists to be a
    /// separate port, one a tunnel can be pointed at without reaching the API.
    Port(u16),
}

impl McpConflict {
    /// The token rule, with the `[server]` side read from config.toml.
    pub fn token() -> Self {
        McpConflictKind::Token.into()
    }

    /// The port rule (both sides on `port`), with the `[server]` side read
    /// from config.toml.
    pub fn port(port: u16) -> Self {
        McpConflictKind::Port(port).into()
    }

    /// The fixed opening of the refusal, without the specifics `Display` adds
    /// (`docs/mcp.md`'s troubleshooting table quotes it).
    pub fn rule(self) -> &'static str {
        match self.kind {
            McpConflictKind::Token => "[mcp] token must differ from [server] token",
            McpConflictKind::Port(_) => "[mcp] port must differ from [server] port",
        }
    }

    /// The `[server]` key whose value this conflict is about.
    fn server_key(self) -> &'static str {
        match self.kind {
            McpConflictKind::Token => "token",
            McpConflictKind::Port(_) => "port",
        }
    }

    /// This conflict with its `[server]` value attributed to whatever in
    /// `overrides` supplied it, so the refusal names the variable or flag an
    /// operator will not find in config.toml. Unchanged when the file did.
    pub fn attributed(self, overrides: &super::ServerOverrides) -> Self {
        Self {
            server_source: overrides.source(self.server_key()),
            ..self
        }
    }
}

impl From<McpConflictKind> for McpConflict {
    fn from(kind: McpConflictKind) -> Self {
        Self {
            kind,
            server_source: None,
        }
    }
}

impl std::fmt::Display for McpConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.rule())?;
        let key = self.server_key();
        match (self.kind, self.server_source) {
            (McpConflictKind::Token, None) => Ok(()),
            (McpConflictKind::Token, Some(source)) => {
                write!(f, " (server {key} from {source})")
            }
            (McpConflictKind::Port(port), None) => write!(f, " (both are {port})"),
            (McpConflictKind::Port(port), Some(source)) => {
                write!(f, " (both are {port}; server {key} from {source})")
            }
        }
    }
}

impl std::fmt::Debug for McpConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpConfig")
            .field("enabled", &self.enabled)
            .field("bind", &self.bind)
            .field("port", &self.port)
            .field("token", &super::redacted_token(&self.token))
            .field("allowed_hosts", &self.allowed_hosts)
            .field("access", &self.access)
            .field("include_remote_servers", &self.include_remote_servers)
            .finish()
    }
}

/// Write `token` into the `[mcp]` table of the `config.toml` at `config_path`,
/// preserving the rest of the file. See
/// [`persist_table_token`](super::persist_table_token).
pub fn persist_token(config_path: &std::path::Path, token: &str) -> crate::error::Result<()> {
    super::persist_table_token(config_path, "mcp", token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_off_loopback_7880() {
        let cfg = McpConfig::default();
        assert!(!cfg.enabled, "the MCP listener must be opt-in");
        assert_eq!(cfg.bind, IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(cfg.port, 7880);
        assert!(cfg.token.is_none());
        assert_eq!(cfg.allowed_hosts, ["localhost", "127.0.0.1", "::1"]);
        assert!(
            !cfg.include_remote_servers,
            "extending the MCP token's reach to remote servers must be opt-in"
        );
    }

    #[test]
    fn debug_redacts_the_token() {
        let cfg = McpConfig {
            token: Some("sekret".into()),
            ..Default::default()
        };
        let rendered = format!("{cfg:?}");
        assert!(!rendered.contains("sekret"), "{rendered}");
        assert!(rendered.contains("<redacted>"), "{rendered}");
        assert!(format!("{:?}", McpConfig::default()).contains("None"));
    }

    #[test]
    fn the_table_parses_with_its_documented_key_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[mcp]\nenabled = true\nbind = \"0.0.0.0\"\nport = 9001\ntoken = \"t\"\n\
             allowed_hosts = [\"cc.example.com\"]\ninclude_remote_servers = true\n",
        )
        .unwrap();
        let cfg = super::super::Config::load_from_path(&path).unwrap().mcp;
        assert!(cfg.enabled);
        assert!(cfg.include_remote_servers);
        assert_eq!(cfg.bind.to_string(), "0.0.0.0");
        assert_eq!(cfg.port, 9001);
        assert_eq!(cfg.token.as_deref(), Some("t"));
        assert_eq!(cfg.allowed_hosts, ["cc.example.com"]);
    }

    /// `access` defaults to read, so a config written before the key existed
    /// keeps every write tool off.
    #[test]
    fn access_defaults_to_read() {
        assert_eq!(McpConfig::default().access, McpAccess::Read);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[mcp]\nenabled = true\n").unwrap();
        let cfg = super::super::Config::load_from_path(&path).unwrap().mcp;
        assert_eq!(cfg.access, McpAccess::Read);
    }

    #[test]
    fn access_parses_read_and_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for (word, access) in [("read", McpAccess::Read), ("write", McpAccess::Write)] {
            std::fs::write(&path, format!("[mcp]\naccess = \"{word}\"\n")).unwrap();
            let cfg = super::super::Config::load_from_path(&path).unwrap().mcp;
            assert_eq!(cfg.access, access, "{word}");
        }
    }

    /// Anything else is refused rather than read as some level: a typo must
    /// not grant (or silently withhold) write access. That includes `create`
    /// and `admin`, the values of an unreleased earlier draft of this key.
    #[test]
    fn an_unknown_access_value_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for word in ["Write", "admin", "create", "rw", ""] {
            std::fs::write(&path, format!("[mcp]\naccess = \"{word}\"\n")).unwrap();
            assert!(
                super::super::Config::load_from_path(&path).is_err(),
                "{word:?} must not load"
            );
        }
    }

    /// The level is written back lowercase, so a settings edit round-trips.
    #[test]
    fn access_serialises_lowercase() {
        let cfg = McpConfig {
            access: McpAccess::Write,
            ..Default::default()
        };
        let toml = toml::to_string(&cfg).unwrap();
        assert!(toml.contains("access = \"write\""), "{toml}");
    }

    /// An empty list means "allow every Host" to the transport (rmcp-3.12.1
    /// `tower.rs:1101-1104`); ours must fail closed instead.
    #[test]
    fn an_empty_host_list_falls_back_to_loopback() {
        let cfg = McpConfig {
            allowed_hosts: Vec::new(),
            ..Default::default()
        };
        assert_eq!(cfg.effective_allowed_hosts(), default_allowed_hosts());
        let custom = McpConfig {
            allowed_hosts: vec!["cc.example.com".into()],
            ..Default::default()
        };
        assert_eq!(custom.effective_allowed_hosts(), ["cc.example.com"]);
    }

    /// Allowed Hosts entries are matched against a request's `Host`, which is
    /// a bare authority: a URL-shaped entry (scheme, path) or placeholder text
    /// can never match, so it is refused rather than silently ignored.
    #[test]
    fn allowed_host_entries_must_be_authorities() {
        for ok in [
            "cc.example.com",
            "localhost",
            "127.0.0.1",
            "::1",
            "[::1]:8080",
            "a.example:7880",
            "CC.Example.Com",
        ] {
            assert!(!invalid_allowed_host(ok), "{ok} should be accepted");
        }
        for bad in [
            "https://cc.example.com",
            "cc.example.com/mcp",
            "(none)",
            "a b",
            "",
            "user@cc.example.com",
            "cc.example.com:notaport",
            "cc.example.com:",
        ] {
            assert!(invalid_allowed_host(bad), "{bad} should be refused");
        }
    }

    #[test]
    fn invalid_allowed_hosts_names_each_bad_entry() {
        let cfg = McpConfig {
            allowed_hosts: vec![
                "cc.example.com".into(),
                "https://cc.example.com".into(),
                "cc.example.com/mcp".into(),
            ],
            ..Default::default()
        };
        assert_eq!(
            cfg.invalid_allowed_hosts().collect::<Vec<_>>(),
            ["https://cc.example.com", "cc.example.com/mcp"]
        );
        assert_eq!(McpConfig::default().invalid_allowed_hosts().count(), 0);
    }

    /// The rule the server's start-up refusal and the settings modal share: an
    /// *enabled* `[mcp]` may not take the API's port, and port 0 (an
    /// ephemeral bind on each side) never collides.
    #[test]
    fn a_port_conflict_is_an_enabled_mcp_on_the_server_port() {
        let server = |port| super::super::ServerConfig {
            port,
            ..Default::default()
        };
        let mcp = |enabled, port| McpConfig {
            enabled,
            port,
            ..Default::default()
        };
        let conflicts = |mcp: McpConfig, port| mcp.conflicts(&server(port), None);
        assert_eq!(conflicts(mcp(true, 7878), 7878), [McpConflict::port(7878)]);
        assert_eq!(conflicts(mcp(true, 7880), 7878), []);
        assert_eq!(
            conflicts(mcp(false, 7878), 7878),
            [],
            "a disabled [mcp] binds nothing, so it conflicts with nothing"
        );
        assert_eq!(conflicts(mcp(true, 0), 0), []);
    }

    /// The token half of the shared rule: an *enabled* `[mcp]` may not carry
    /// the admin token. An empty or absent token on either side is no token,
    /// so it reuses nothing.
    #[test]
    fn a_token_conflict_is_an_enabled_mcp_holding_the_admin_token() {
        let server = super::super::ServerConfig::default();
        let reuses = |enabled, token: Option<&str>, admin| {
            let mcp = McpConfig {
                enabled,
                token: token.map(String::from),
                ..Default::default()
            };
            mcp.conflicts(&server, admin) == [McpConflict::token()]
        };
        assert!(reuses(true, Some("t"), Some("t")));
        assert!(!reuses(true, Some("t"), Some("u")));
        assert!(!reuses(true, Some("t"), None));
        assert!(!reuses(true, None, Some("t")));
        assert!(!reuses(true, Some(""), Some("")));
        assert!(
            !reuses(false, Some("t"), Some("t")),
            "a disabled [mcp] serves nothing, so its token unlocks nothing"
        );
    }

    /// Both conflicts are reported, token first, worded as the refusals the
    /// server and the settings modal show.
    #[test]
    fn conflicts_report_both_rules_in_their_own_words() {
        let server = super::super::ServerConfig {
            port: 7878,
            ..Default::default()
        };
        let mcp = McpConfig {
            enabled: true,
            port: 7878,
            token: Some("admin".into()),
            ..Default::default()
        };
        let words: Vec<String> = mcp
            .conflicts(&server, Some("admin"))
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            words,
            [
                "[mcp] token must differ from [server] token",
                "[mcp] port must differ from [server] port (both are 7878)",
            ]
        );
    }

    /// A conflict whose server-side value came from a `CC_SERVER_*` variable
    /// names it, since config.toml shows the operator a different value.
    #[test]
    fn an_env_sourced_conflict_names_its_variable() {
        let server = super::super::ServerConfig {
            port: 7878,
            ..Default::default()
        };
        let mcp = McpConfig {
            enabled: true,
            port: 7878,
            token: Some("admin".into()),
            ..Default::default()
        };
        let mut overrides = super::super::ServerOverrides::default();
        overrides.set("port", "CC_SERVER_PORT");
        overrides.set("token", "CC_SERVER_TOKEN");
        let words: Vec<String> = mcp
            .conflicts(&server, Some("admin"))
            .into_iter()
            .map(|c| c.attributed(&overrides).to_string())
            .collect();
        assert_eq!(
            words,
            [
                "[mcp] token must differ from [server] token \
                 (server token from CC_SERVER_TOKEN)",
                "[mcp] port must differ from [server] port \
                 (both are 7878; server port from CC_SERVER_PORT)",
            ]
        );
    }

    /// With no override of the conflicting key, attribution changes nothing:
    /// the message is the file-sourced one the settings modal shows.
    #[test]
    fn a_file_sourced_conflict_reads_as_before() {
        let none = super::super::ServerOverrides::default();
        let mut only_bind = super::super::ServerOverrides::default();
        only_bind.set("bind", "CC_SERVER_BIND");
        for overrides in [none, only_bind] {
            assert_eq!(
                McpConflict::port(7878).attributed(&overrides).to_string(),
                "[mcp] port must differ from [server] port (both are 7878)"
            );
            assert_eq!(
                McpConflict::token().attributed(&overrides).to_string(),
                "[mcp] token must differ from [server] token"
            );
        }
    }

    #[test]
    fn persist_token_writes_the_mcp_table_and_leaves_server_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "# keep me\n[server]\ntoken = \"admin\"\n\n[mcp]\nenabled = true\n",
        )
        .unwrap();

        persist_token(&path, "mcp-token").unwrap();

        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.contains("# keep me"), "{after}");
        let cfg = super::super::Config::load_from_path(&path).unwrap();
        assert_eq!(cfg.mcp.token.as_deref(), Some("mcp-token"));
        assert!(cfg.mcp.enabled);
        assert_eq!(cfg.server.token.as_deref(), Some("admin"));
    }
}

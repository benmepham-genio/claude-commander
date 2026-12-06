//! Starting the server from inside another process.
//!
//! The TUI runs the HTTP server in-process rather than shelling out to the
//! `claude-commander-server` binary, and shares its own [`CommanderService`]
//! with it. That sharing is the whole point: one set of background loops, one
//! `state.json` writer and one telemetry stream, with teardown falling out of
//! process exit instead of needing orphan cleanup.
//!
//! The standalone binary uses this module too, so there is exactly one
//! implementation of "bind a listener and serve the router" and one token
//! policy, rather than a second copy in `main.rs` that drifts.

use std::net::SocketAddr;
use std::path::Path;

use claude_commander_core::api::CommanderService;
use claude_commander_core::backend::{RemoteBackendFactory, no_remote_backends};
use claude_commander_core::config::{
    McpConfig, McpConflict, McpConflictKind, RemoteServerConfig, ServerConfig, ServerOverrides,
};
use tokio::task::JoinHandle;

use crate::auth::AuthConfig;
use crate::config::check_no_auth_bind;
use crate::router::build_router;
use crate::state::AppState;

/// Where the bearer token for this run came from.
///
/// The distinction matters to the caller, not to the server: a `Generated` token
/// is one the operator has never seen, so a frontend has to either log it (the
/// standalone binary) or persist it so a paired client keeps working across
/// restarts (the TUI). Returning the decision instead of acting on it keeps this
/// function pure and testable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenDecision {
    /// A token was configured; use it and never log it.
    Existing(String),
    /// No token was configured, so this one was freshly generated.
    Generated(String),
}

impl TokenDecision {
    /// The token itself, however it was obtained.
    pub fn token(&self) -> &str {
        match self {
            Self::Existing(t) | Self::Generated(t) => t,
        }
    }

    /// Consume the decision, yielding the token.
    pub fn into_token(self) -> String {
        match self {
            Self::Existing(t) | Self::Generated(t) => t,
        }
    }
}

/// Decide this run's bearer token: the configured one, or a fresh random one.
///
/// Secure-by-default — a fresh install gets authentication without the operator
/// opting in. Generating (rather than disabling auth) is deliberate: an
/// unauthenticated port is reachable by anything else running on the machine,
/// which is not the same trust boundary as the operator's own shell.
///
/// Takes the configured token rather than a whole config table, because the
/// same policy settles both `[server] token` and `[mcp] token`.
pub fn token_decision(configured: Option<&str>) -> TokenDecision {
    match configured {
        Some(token) if !token.is_empty() => TokenDecision::Existing(token.to_string()),
        // An empty string is a hand-edited `token = ""`, which is an absent
        // token rather than a zero-length secret that would authenticate anyone.
        _ => TokenDecision::Generated(generate_token()),
    }
}

/// Generate a random bearer token: two v4 UUIDs (256 bits of OS-RNG entropy)
/// rendered as hex without separators.
fn generate_token() -> String {
    let a = uuid::Uuid::new_v4().simple().to_string();
    let b = uuid::Uuid::new_v4().simple().to_string();
    format!("{a}{b}")
}

/// Why the server could not be started — or, for the `Mcp*` variants and a
/// `Bind` of the MCP address, why the MCP listener beside it was not (see
/// [`mcp_preflight`] and [`EmbeddedServer::mcp_error`]).
///
/// Self-contained with a hand-written `Display`, and deliberately carries no
/// `#[from]` into `claude_commander_core::Error`: a crate that can be embedded
/// owes its host nothing, and every crossing should be spelled out at the call
/// site (the `protocol::paste::ImageRejection` precedent).
#[derive(Debug)]
pub enum StartError {
    /// `--allow-no-auth` was requested on a routable bind address.
    UnauthenticatedBind(String),
    /// The listener could not be bound — most often the port is already taken,
    /// which usually means a server is already running. Covers the MCP
    /// listener too; `addr` says which.
    Bind {
        addr: SocketAddr,
        source: std::io::Error,
    },
    /// `[mcp]` is enabled with no `[mcp] token`: in practice one
    /// [`settle_mcp_token`] generated but could not save. A per-run token
    /// nobody was shown is useless to a connector, and off loopback it would
    /// guard a LAN-reachable port with a secret the operator cannot read, so
    /// the listener is refused rather than started with one.
    McpTokenMissing,
    /// `[mcp]` breaks a rule against `[server]` (core's
    /// [`McpConfig::conflicts`]): it reuses the admin token or the API's port.
    McpConflict(McpConflict),
}

/// The fixed opening of the missing-token refusal, which `docs/mcp.md`'s
/// troubleshooting table quotes (pinned by a test, so the two cannot drift;
/// the conflicts' openings are [`McpConflict::rule`]).
const MCP_TOKEN_MISSING: &str =
    "[mcp] is enabled but [mcp] token is not set, so the MCP listener was not started";

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnauthenticatedBind(msg) => write!(f, "{msg}"),
            Self::Bind { addr, source } => {
                write!(f, "could not bind {addr}: {source}")
            }
            Self::McpTokenMissing => write!(
                f,
                "{MCP_TOKEN_MISSING}. Set [mcp] token, or make config.toml writable and \
                 restart so one is generated and saved."
            ),
            Self::McpConflict(conflict) => match conflict.kind {
                McpConflictKind::Token => write!(
                    f,
                    "{conflict}: the MCP token is given to third-party connectors and \
                     must not unlock the full API"
                ),
                McpConflictKind::Port(_) => write!(f, "{conflict}"),
            },
        }
    }
}

impl std::error::Error for StartError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::UnauthenticatedBind(_) | Self::McpTokenMissing | Self::McpConflict(_) => None,
            Self::Bind { source, .. } => Some(source),
        }
    }
}

/// A running server, owned by whoever started it.
///
/// Dropping it aborts the serving tasks, so an embedder gets teardown for free
/// and cannot leak a listener by forgetting to stop it. The standalone binary
/// instead [`join`](Self::join)s, since serving *is* its job.
pub struct EmbeddedServer {
    addr: SocketAddr,
    task: JoinHandle<()>,
    mcp: McpState,
}

/// What became of the MCP listener beside the API.
enum McpState {
    /// `[mcp]` is disabled, or this build cannot serve it.
    Off,
    /// Listening. Aborted with the API.
    Serving(Listener),
    /// Enabled, but refused or unable to bind.
    Failed(StartError),
}

/// A bound listener and the task serving it.
struct Listener {
    addr: SocketAddr,
    task: JoinHandle<()>,
}

impl EmbeddedServer {
    /// The address actually bound. Worth reading rather than assuming: a
    /// configured port of 0 resolves to a real one here, which is how the tests
    /// avoid fighting over a fixed port.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// A base URL a client can be pointed at. See [`server_url`].
    pub fn url(&self) -> String {
        server_url(self.addr)
    }

    /// The MCP listener's bound address, when one is running.
    pub fn mcp_addr(&self) -> Option<SocketAddr> {
        match &self.mcp {
            McpState::Serving(listener) => Some(listener.addr),
            McpState::Off | McpState::Failed(_) => None,
        }
    }

    /// The URL an MCP client is pointed at, when the MCP listener is running.
    #[cfg(test)]
    fn mcp_url(&self) -> Option<String> {
        self.mcp_addr().map(mcp_url)
    }

    /// Why an enabled MCP listener did not start, when it did not. [`start`]
    /// leaves the API serving regardless, since MCP is optional.
    pub fn mcp_error(&self) -> Option<&StartError> {
        match &self.mcp {
            McpState::Failed(e) => Some(e),
            McpState::Off | McpState::Serving(_) => None,
        }
    }

    /// Serve until a listener stops (i.e. forever, absent an error).
    ///
    /// Returns as soon as *either* the API or the MCP listener ends, so a
    /// standalone server never carries on silently without half of what it was
    /// configured to serve. Both handles are awaited by reference, so `self`
    /// still owns them on return and its `Drop` aborts the survivor (aborting
    /// the finished one is a no-op).
    pub async fn join(mut self) {
        match &mut self.mcp {
            McpState::Serving(mcp) => {
                tokio::select! {
                    _ = &mut self.task => tracing::error!("the API listener stopped"),
                    _ = &mut mcp.task => tracing::error!("the MCP listener stopped"),
                }
            }
            McpState::Off | McpState::Failed(_) => {
                let _ = (&mut self.task).await;
            }
        }
    }
}

impl Drop for EmbeddedServer {
    fn drop(&mut self) {
        self.task.abort();
        if let McpState::Serving(mcp) = &self.mcp {
            mcp.task.abort();
        }
    }
}

impl std::fmt::Debug for EmbeddedServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmbeddedServer")
            .field("addr", &self.addr)
            .field("mcp_addr", &self.mcp_addr())
            .finish_non_exhaustive()
    }
}

/// Render a bound address as a base URL for a client.
///
/// An unspecified bind (`0.0.0.0` / `::`) is not a dialable host, so it renders
/// as `localhost` — correct from this machine, and a client on another one has
/// to be given this host's own address either way (which this process cannot
/// discover without enumerating interfaces).
pub fn server_url(addr: SocketAddr) -> String {
    if addr.ip().is_unspecified() {
        return format!("http://localhost:{}", addr.port());
    }
    // `SocketAddr`'s Display already brackets an IPv6 host for URL use.
    format!("http://{addr}")
}

/// The one path the MCP listener serves.
pub const MCP_PATH: &str = "/mcp";

/// The URL an MCP client is pointed at for a bound MCP listener address.
pub fn mcp_url(addr: SocketAddr) -> String {
    format!("{}{MCP_PATH}", server_url(addr))
}

/// The remote servers the MCP listener may also answer about, and how to
/// reach them.
///
/// `factory` is the binary's remote client (`claude_commander_remote`),
/// injected exactly as the TUI's `App` gets its own, so neither this crate's
/// library nor core depends on the client stack. The listener consults
/// `servers` only when `[mcp] include_remote_servers` is on.
#[derive(Clone)]
pub struct McpRemotes {
    /// The `[[remote_servers]]` entries.
    pub servers: Vec<RemoteServerConfig>,
    pub factory: RemoteBackendFactory,
}

impl McpRemotes {
    /// No remote servers: MCP answers about this machine only.
    pub fn none() -> Self {
        Self {
            servers: Vec::new(),
            factory: no_remote_backends(),
        }
    }
}

/// Bind the configured address and serve the API on a background task — and,
/// when `mcp.enabled`, the MCP listener on its own address beside it, covering
/// `remotes` too when `[mcp] include_remote_servers` is on.
///
/// The `service` is shared with the caller, so this deliberately does **not**
/// start background loops or the hibernation loop — a frontend that already runs
/// them (the TUI) would end up with two of each. The standalone binary starts
/// them itself before calling this.
///
/// A problem with the API fails the start. MCP is optional, so a problem with
/// it (a taken port, a missing or reused token, the API's own port) does not:
/// the API serves anyway and the problem is reported by
/// [`EmbeddedServer::mcp_error`], which the TUI shows the operator. The
/// standalone binary, for which MCP is not optional, runs [`mcp_preflight`]
/// first and treats an `mcp_error` as fatal.
///
/// Logs the line each listener serves on, once, here — so both frontends print
/// the `serving MCP on …` line docs/mcp.md quotes.
///
/// `overrides` says which of `cfg`'s values did not come from config.toml
/// (see [`mcp_preflight`]).
pub async fn start(
    service: CommanderService,
    cfg: &ServerConfig,
    auth: AuthConfig,
    mcp: &McpConfig,
    overrides: &ServerOverrides,
    remotes: McpRemotes,
) -> Result<EmbeddedServer, StartError> {
    check_no_auth_bind(cfg.bind, matches!(auth, AuthConfig::Disabled))
        .map_err(StartError::UnauthenticatedBind)?;
    let (listener, addr) = bind(SocketAddr::new(cfg.bind, cfg.port)).await?;
    let mcp_auth = mcp_preflight(mcp, &auth, cfg, overrides);

    let state = AppState::new(service.clone(), auth).with_cors(cfg.cors_allowed_origins.clone());
    let app = build_router(state);
    let task = tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            tracing::error!("server stopped: {e}");
        }
    });
    tracing::info!("serving the commander API on {}", server_url(addr));

    if mcp.enabled && !mcp_will_serve(mcp) {
        tracing::warn!(
            "[mcp] enabled = true, but this build has no MCP support (the `mcp` feature)"
        );
    }
    let mcp = match mcp_auth {
        Ok(None) => McpState::Off,
        Ok(Some(auth)) => match serve_mcp(service, mcp, auth, &remotes).await {
            Ok(listener) => McpState::Serving(listener),
            Err(e) => McpState::Failed(e),
        },
        Err(e) => McpState::Failed(e),
    };

    Ok(EmbeddedServer { addr, task, mcp })
}

/// Bind `requested`, reporting the address actually bound (a configured port
/// of 0 resolves to a real one, and that is what a client has to be told).
async fn bind(requested: SocketAddr) -> Result<(tokio::net::TcpListener, SocketAddr), StartError> {
    let listener = tokio::net::TcpListener::bind(requested)
        .await
        .map_err(|source| StartError::Bind {
            addr: requested,
            source,
        })?;
    let addr = listener.local_addr().unwrap_or(requested);
    Ok((listener, addr))
}

/// Whether this build will serve `[mcp]`: it is enabled, and the `mcp` feature
/// is compiled in. Silent; [`start`] is what warns about an `enabled = true`
/// this build cannot honour, so the warning appears once.
fn mcp_will_serve(mcp: &McpConfig) -> bool {
    mcp.enabled && cfg!(feature = "mcp")
}

/// The MCP checks that need no socket, like [`check_no_auth_bind`] for the
/// API: the MCP listener's auth, or `None` when it should not run, or why an
/// enabled `[mcp]` is refused.
///
/// [`start`] runs this and records a refusal beside a serving API. The
/// standalone binary runs it first, before anything binds, so a misconfigured
/// `[mcp]` stops it without the API ever having listened.
///
/// The MCP listener **always** requires its token — there is no MCP equivalent
/// of `--allow-no-auth`, even on loopback, and even when the API itself runs
/// without auth. Deciding the token (generate and persist) is
/// [`settle_mcp_token`]'s job alone, and the frontends run it first; this only
/// checks the result. So an enabled `[mcp]` arriving here without a token is
/// one `settle_mcp_token` could not save, and it is refused rather than served.
///
/// `server` is the effective `[server]` table and `overrides` says which of
/// its values a `CC_SERVER_*` variable or a flag supplied, so a conflict over
/// one names it — config.toml would show the operator a different value.
pub fn mcp_preflight(
    mcp: &McpConfig,
    admin: &AuthConfig,
    server: &ServerConfig,
    overrides: &ServerOverrides,
) -> Result<Option<AuthConfig>, StartError> {
    if !mcp_will_serve(mcp) {
        return Ok(None);
    }
    let Some(token) = mcp.token.as_deref().filter(|t| !t.is_empty()) else {
        return Err(StartError::McpTokenMissing);
    };
    let admin = match admin {
        AuthConfig::Token(admin) => Some(admin.as_str()),
        AuthConfig::Disabled => None,
    };
    if let Some(&conflict) = mcp.conflicts(server, admin).first() {
        return Err(StartError::McpConflict(conflict.attributed(overrides)));
    }
    Ok(Some(AuthConfig::Token(token.to_string())))
}

/// Bind the MCP listener and serve it on a background task.
#[cfg(feature = "mcp")]
async fn serve_mcp(
    service: CommanderService,
    cfg: &McpConfig,
    auth: AuthConfig,
    remotes: &McpRemotes,
) -> Result<Listener, StartError> {
    let (listener, addr) = bind(SocketAddr::new(cfg.bind, cfg.port)).await?;
    for bad in cfg.invalid_allowed_hosts() {
        tracing::warn!(
            "[mcp] allowed_hosts entry {bad:?} is not a host (no scheme or path) \
             and will never match a request"
        );
    }
    let app = crate::mcp::router(service, cfg, auth, remotes);
    let task = tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            tracing::error!("MCP listener stopped: {e}");
        }
    });
    tracing::info!("serving MCP on {}", mcp_url(addr));
    Ok(Listener { addr, task })
}

#[cfg(not(feature = "mcp"))]
async fn serve_mcp(
    _service: CommanderService,
    _cfg: &McpConfig,
    _auth: AuthConfig,
    _remotes: &McpRemotes,
) -> Result<Listener, StartError> {
    unreachable!("mcp_preflight returns None without the `mcp` feature")
}

/// What [`settle_mcp_token`] did.
#[derive(Debug)]
pub enum McpTokenOutcome {
    /// Nothing: `[mcp]` will not be served, or already has a token.
    Unchanged,
    /// A token was generated and written to `config.toml`.
    Persisted,
    /// A token was generated but could not be saved, so it was discarded and
    /// the MCP listener will not start. Carries the write error.
    Unsaved(claude_commander_core::Error),
}

/// Make sure an enabled `[mcp]` table has a token, generating and persisting
/// one if it has none, and mirroring it into `mcp` so the in-memory config
/// agrees with the file.
///
/// Unlike the admin token (which the standalone binary deliberately does not
/// persist), an MCP token is pasted into a third party's configuration — a
/// portal, a connector — so a per-run token would be useless. Both frontends
/// therefore call this before [`start`], and before any `ConfigStore` is built
/// over `config_path` (whose mtime cache would otherwise read this write as an
/// external edit).
///
/// A token that could not be saved is never kept, on any bind: the operator
/// was never shown it, so no connector could be configured with it, and off
/// loopback it would guard a LAN-reachable port with an unreadable secret.
/// `mcp.token` stays unset and [`start`] reports
/// [`StartError::McpTokenMissing`] instead of serving MCP.
pub fn settle_mcp_token(mcp: &mut McpConfig, config_path: &Path) -> McpTokenOutcome {
    if !mcp_will_serve(mcp) {
        return McpTokenOutcome::Unchanged;
    }
    match token_decision(mcp.token.as_deref()) {
        TokenDecision::Existing(_) => McpTokenOutcome::Unchanged,
        TokenDecision::Generated(token) => {
            match claude_commander_core::config::persist_mcp_token(config_path, &token) {
                Ok(()) => {
                    mcp.token = Some(token);
                    McpTokenOutcome::Persisted
                }
                Err(e) => McpTokenOutcome::Unsaved(e),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [`start`] with no remote servers.
    async fn start_local(
        service: CommanderService,
        cfg: &ServerConfig,
        auth: AuthConfig,
        mcp: &McpConfig,
        overrides: &ServerOverrides,
    ) -> Result<EmbeddedServer, StartError> {
        start(service, cfg, auth, mcp, overrides, McpRemotes::none()).await
    }
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    #[test]
    fn a_configured_token_is_used_as_is() {
        assert_eq!(
            token_decision(Some("configured")),
            TokenDecision::Existing("configured".into())
        );
    }

    #[test]
    fn a_missing_token_is_generated() {
        let decision = token_decision(None);
        assert!(
            matches!(decision, TokenDecision::Generated(_)),
            "{decision:?}"
        );
        // Two v4 UUIDs, hex, no separators.
        assert_eq!(decision.token().len(), 64);
        assert!(decision.token().chars().all(|c| c.is_ascii_hexdigit()));
    }

    /// A hand-edited `token = ""` must not authenticate every caller.
    #[test]
    fn an_empty_token_counts_as_missing() {
        assert!(matches!(
            token_decision(Some("")),
            TokenDecision::Generated(_)
        ));
    }

    #[test]
    fn generated_tokens_do_not_repeat() {
        assert_ne!(
            token_decision(None).into_token(),
            token_decision(None).into_token()
        );
    }

    #[test]
    fn url_renders_a_dialable_host() {
        let port = 7878;
        assert_eq!(
            server_url(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)),
            "http://127.0.0.1:7878"
        );
        assert_eq!(
            server_url(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)),
                port
            )),
            "http://192.168.1.10:7878"
        );
        // An unspecified bind is not a host a client can dial.
        assert_eq!(
            server_url(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port)),
            "http://localhost:7878"
        );
        assert_eq!(
            server_url(SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port)),
            "http://localhost:7878"
        );
        // IPv6 keeps the brackets a URL needs.
        assert_eq!(
            server_url(SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port)),
            "http://[::1]:7878"
        );
    }

    /// The no-auth guard runs before the listener is bound, so an
    /// unauthenticated routable bind never reaches the network even for an
    /// instant.
    #[tokio::test]
    async fn start_refuses_to_serve_unauthenticated_off_loopback() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::handlers::test_support::test_state(&dir);
        let cfg = ServerConfig {
            bind: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            port: 0,
            ..Default::default()
        };

        let err = start_local(
            state.service.clone(),
            &cfg,
            AuthConfig::Disabled,
            &McpConfig::default(),
            &ServerOverrides::default(),
        )
        .await
        .expect_err("0.0.0.0 with auth disabled must be refused");
        assert!(matches!(err, StartError::UnauthenticatedBind(_)), "{err:?}");
    }

    /// Port 0 must be resolved to the port actually bound — a client cannot be
    /// pointed at port 0.
    #[tokio::test]
    async fn start_reports_the_port_it_actually_bound() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::handlers::test_support::test_state(&dir);
        let cfg = ServerConfig {
            port: 0,
            ..Default::default()
        };

        let server = start_local(
            state.service.clone(),
            &cfg,
            AuthConfig::Disabled,
            &McpConfig::default(),
            &ServerOverrides::default(),
        )
        .await
        .expect("loopback bind on an ephemeral port");
        assert_ne!(server.addr().port(), 0);
        assert_eq!(
            server.url(),
            format!("http://127.0.0.1:{}", server.addr().port())
        );
    }

    /// End to end over a real socket: the embedded server enforces its bearer
    /// token. This is the property the TUI's `--serve` rests on — the port is
    /// reachable by anything else on the machine, so an unauthenticated request
    /// must be refused.
    #[tokio::test]
    async fn a_served_request_needs_the_token() {
        let dir = tempfile::tempdir().unwrap();
        // The auth under test is the one handed to `start`; the fixture's own
        // `AppState` is discarded, since `start` builds its own.
        let state = crate::handlers::test_support::test_state(&dir);
        let cfg = ServerConfig {
            port: 0,
            ..Default::default()
        };
        let server = start_local(
            state.service.clone(),
            &cfg,
            AuthConfig::Token("sekret".into()),
            &McpConfig::default(),
            &ServerOverrides::default(),
        )
        .await
        .expect("loopback bind");
        let url = format!("{}/api/config", server.url());

        let client = reqwest::Client::new();
        let anon = client.get(&url).send().await.expect("request sent");
        assert_eq!(
            anon.status(),
            401,
            "an unauthenticated request must be refused"
        );

        let authed = client
            .get(&url)
            .bearer_auth("sekret")
            .send()
            .await
            .expect("request sent");
        assert_eq!(authed.status(), 200);
    }

    /// Dropping the handle must stop the server and free the port.
    ///
    /// Not *instantly*, though: `JoinHandle::abort` requests cancellation and the
    /// listener is only closed once the runtime drops the task, so this polls
    /// rather than asserting an immediate rebind. In production the teardown path
    /// is process exit, where the OS closes the socket regardless — the guarantee
    /// under test here is that the listener is released at all rather than leaked
    /// for the life of the runtime.
    #[tokio::test]
    async fn dropping_the_handle_releases_the_port() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::handlers::test_support::test_state(&dir);
        let cfg = ServerConfig {
            port: 0,
            ..Default::default()
        };

        let first = start_local(
            state.service.clone(),
            &cfg,
            AuthConfig::Disabled,
            &McpConfig::default(),
            &ServerOverrides::default(),
        )
        .await
        .expect("first bind");
        let port = first.addr().port();
        drop(first);

        // Re-binding the same port is the observable proof the listener is gone.
        let mut last = None;
        for _ in 0..100 {
            tokio::task::yield_now().await;
            match start_local(
                state.service.clone(),
                &ServerConfig {
                    port,
                    ..Default::default()
                },
                AuthConfig::Disabled,
                &McpConfig::default(),
                &ServerOverrides::default(),
            )
            .await
            {
                Ok(_) => return,
                Err(e) => last = Some(e),
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("port {port} was never released: {last:?}");
    }

    /// A taken port must surface as `Bind`, not a panic: the TUI treats it as
    /// "a server is already running" and carries on without one.
    #[tokio::test]
    async fn start_reports_a_taken_port() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::handlers::test_support::test_state(&dir);

        let first = start_local(
            state.service.clone(),
            &ServerConfig {
                port: 0,
                ..Default::default()
            },
            AuthConfig::Disabled,
            &McpConfig::default(),
            &ServerOverrides::default(),
        )
        .await
        .expect("first bind");

        let err = start_local(
            state.service.clone(),
            &ServerConfig {
                port: first.addr().port(),
                ..Default::default()
            },
            AuthConfig::Disabled,
            &McpConfig::default(),
            &ServerOverrides::default(),
        )
        .await
        .expect_err("the port is already held by `first`");
        assert!(matches!(err, StartError::Bind { .. }), "{err:?}");
        assert!(err.to_string().contains("could not bind"), "{err}");
    }

    // --- MCP listener -----------------------------------------------------

    #[cfg(feature = "mcp")]
    const INIT: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1.0"}}}"#;

    fn mcp_cfg(token: &str) -> McpConfig {
        McpConfig {
            enabled: true,
            port: 0,
            token: Some(token.into()),
            ..Default::default()
        }
    }

    fn api_cfg() -> ServerConfig {
        ServerConfig {
            port: 0,
            ..Default::default()
        }
    }

    /// POST a JSON-RPC body to `url` the way an MCP client does.
    #[cfg(feature = "mcp")]
    fn mcp_post(
        client: &reqwest::Client,
        url: &str,
        body: &'static str,
    ) -> reqwest::RequestBuilder {
        client
            .post(url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .body(body)
    }

    #[tokio::test]
    async fn mcp_does_not_listen_unless_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::handlers::test_support::test_state(&dir);
        let mut mcp = mcp_cfg("mcp-token");
        mcp.enabled = false;
        let server = start_local(
            state.service.clone(),
            &api_cfg(),
            AuthConfig::Token("admin".into()),
            &mcp,
            &ServerOverrides::default(),
        )
        .await
        .unwrap();
        assert!(server.mcp_addr().is_none());
        assert!(server.mcp_url().is_none());
    }

    /// The MCP port answers only to the MCP token: not to nothing, and not to
    /// the admin token, which unlocks the full API and must never be what a
    /// third-party connector holds.
    #[cfg(feature = "mcp")]
    #[tokio::test]
    async fn mcp_requires_its_own_token_and_not_the_admin_one() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::handlers::test_support::test_state(&dir);
        let server = start_local(
            state.service.clone(),
            &api_cfg(),
            AuthConfig::Token("admin".into()),
            &mcp_cfg("mcp-token"),
            &ServerOverrides::default(),
        )
        .await
        .unwrap();
        let url = server.mcp_url().expect("enabled MCP listens");
        assert_ne!(server.mcp_addr().unwrap().port(), server.addr().port());
        let client = reqwest::Client::new();

        let anon = mcp_post(&client, &url, INIT).send().await.unwrap();
        assert_eq!(anon.status(), 401);
        let admin = mcp_post(&client, &url, INIT)
            .bearer_auth("admin")
            .send()
            .await
            .unwrap();
        assert_eq!(admin.status(), 401, "the admin token must not open MCP");
        let ok = mcp_post(&client, &url, INIT)
            .bearer_auth("mcp-token")
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status(), 200);

        // And the converse: the MCP token opens nothing on the API.
        let api = client
            .get(format!("{}/api/config", server.url()))
            .bearer_auth("mcp-token")
            .send()
            .await
            .unwrap();
        assert_eq!(api.status(), 401);
    }

    /// Only `/mcp` is routed on the MCP port, so a tunnel pointed at it cannot
    /// reach the API or the web UI.
    #[cfg(feature = "mcp")]
    #[tokio::test]
    async fn the_mcp_port_serves_nothing_but_mcp() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::handlers::test_support::test_state(&dir);
        let server = start_local(
            state.service.clone(),
            &api_cfg(),
            AuthConfig::Token("admin".into()),
            &mcp_cfg("mcp-token"),
            &ServerOverrides::default(),
        )
        .await
        .unwrap();
        let base = server_url(server.mcp_addr().unwrap());
        let client = reqwest::Client::new();
        for path in ["/api/workspace", "/api/config", "/", "/ws/attach"] {
            let resp = client
                .get(format!("{base}{path}"))
                .bearer_auth("mcp-token")
                .send()
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                404,
                "{path} must not be served on the MCP port"
            );
            // Without the token every path is the same 401, so a probe learns
            // nothing about what is listening.
            let anon = client.get(format!("{base}{path}")).send().await.unwrap();
            assert_eq!(anon.status(), 401, "{path}");
        }
    }

    /// DNS-rebinding protection: a `Host` outside the allow-list is refused even
    /// with the right token, and a hostname added to `allowed_hosts` (what a
    /// tunnel forwards) is accepted.
    #[cfg(feature = "mcp")]
    #[tokio::test]
    async fn mcp_checks_the_host_header() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::handlers::test_support::test_state(&dir);
        let mut mcp = mcp_cfg("mcp-token");
        mcp.allowed_hosts.push("cc.example.com".into());
        let server = start_local(
            state.service.clone(),
            &api_cfg(),
            AuthConfig::Token("admin".into()),
            &mcp,
            &ServerOverrides::default(),
        )
        .await
        .unwrap();
        let url = server.mcp_url().unwrap();
        let client = reqwest::Client::new();

        let evil = mcp_post(&client, &url, INIT)
            .bearer_auth("mcp-token")
            .header("Host", "evil.example.com")
            .send()
            .await
            .unwrap();
        assert_eq!(evil.status(), 403);

        let tunnel = mcp_post(&client, &url, INIT)
            .bearer_auth("mcp-token")
            .header("Host", "cc.example.com")
            .send()
            .await
            .unwrap();
        assert_eq!(tunnel.status(), 200);
    }

    /// There is no unauthenticated MCP: even when the API runs with auth
    /// disabled on loopback, the MCP listener demands its token — so a
    /// non-loopback MCP bind can never be open.
    #[cfg(feature = "mcp")]
    #[tokio::test]
    async fn mcp_needs_its_token_even_when_the_api_has_no_auth() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::handlers::test_support::test_state(&dir);
        let server = start_local(
            state.service.clone(),
            &api_cfg(),
            AuthConfig::Disabled,
            &mcp_cfg("mcp-token"),
            &ServerOverrides::default(),
        )
        .await
        .unwrap();
        let anon = mcp_post(&reqwest::Client::new(), &server.mcp_url().unwrap(), INIT)
            .send()
            .await
            .unwrap();
        assert_eq!(anon.status(), 401);
    }

    /// Start `mcp` beside an API guarded by `admin`, asserting the API serves
    /// whatever became of MCP, and return why MCP did not start.
    #[cfg(feature = "mcp")]
    async fn mcp_refusal(
        service: CommanderService,
        api: &ServerConfig,
        mcp: &McpConfig,
    ) -> StartError {
        let mut server = start_local(
            service,
            api,
            AuthConfig::Token("admin".into()),
            mcp,
            &ServerOverrides::default(),
        )
        .await
        .expect("an MCP problem must not stop the API");
        assert!(server.mcp_addr().is_none(), "MCP must not be listening");
        let api = reqwest::Client::new()
            .get(format!("{}/api/config", server.url()))
            .bearer_auth("admin")
            .send()
            .await
            .unwrap();
        assert_eq!(api.status(), 200, "the API serves without MCP");
        match std::mem::replace(&mut server.mcp, McpState::Off) {
            McpState::Failed(e) => e,
            McpState::Off | McpState::Serving(_) => panic!("MCP must report why it did not start"),
        }
    }

    /// The standalone binary refuses a misconfigured `[mcp]` before anything
    /// binds: `mcp_preflight` is synchronous, so it cannot have touched a
    /// socket, and it names each refusal `start` would record.
    #[cfg(feature = "mcp")]
    #[test]
    fn the_mcp_preflight_refuses_without_binding() {
        let admin = AuthConfig::Token("admin".into());
        let api = ServerConfig {
            port: 7878,
            ..Default::default()
        };
        let preflight =
            |mcp: &McpConfig| mcp_preflight(mcp, &admin, &api, &ServerOverrides::default());

        let mut missing = mcp_cfg("");
        missing.token = None;
        assert!(matches!(
            preflight(&missing),
            Err(StartError::McpTokenMissing)
        ));
        assert!(matches!(
            preflight(&mcp_cfg("admin")),
            Err(StartError::McpConflict(c)) if c == McpConflict::token()
        ));
        let mut same_port = mcp_cfg("mcp-token");
        same_port.port = 7878;
        assert!(matches!(
            preflight(&same_port),
            Err(StartError::McpConflict(c)) if c == McpConflict::port(7878)
        ));

        assert!(matches!(
            preflight(&mcp_cfg("mcp-token")),
            Ok(Some(AuthConfig::Token(t))) if t == "mcp-token"
        ));
        let mut disabled = same_port;
        disabled.enabled = false;
        assert!(matches!(preflight(&disabled), Ok(None)));
    }

    /// A conflict over a `[server]` value config.toml does not hold names the
    /// variable that supplied it, so the operator is not sent to a file that
    /// shows something else.
    #[cfg(feature = "mcp")]
    #[test]
    fn the_mcp_preflight_names_an_env_sourced_server_value() {
        let admin = AuthConfig::Token("admin".into());
        let api = ServerConfig {
            port: 7878,
            ..Default::default()
        };
        let mut overrides = ServerOverrides::default();
        overrides.set("port", "CC_SERVER_PORT");
        overrides.set("token", "CC_SERVER_TOKEN");
        let refusal = |mcp: &McpConfig| {
            mcp_preflight(mcp, &admin, &api, &overrides)
                .expect_err("a conflicting [mcp] is refused")
                .to_string()
        };

        let mut same_port = mcp_cfg("mcp-token");
        same_port.port = 7878;
        assert_eq!(
            refusal(&same_port),
            "[mcp] port must differ from [server] port \
             (both are 7878; server port from CC_SERVER_PORT)"
        );
        assert_eq!(
            refusal(&mcp_cfg("admin")),
            "[mcp] token must differ from [server] token \
             (server token from CC_SERVER_TOKEN): the MCP token is given to \
             third-party connectors and must not unlock the full API"
        );
    }

    #[cfg(feature = "mcp")]
    #[tokio::test]
    async fn an_mcp_token_equal_to_the_admin_token_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::handlers::test_support::test_state(&dir);
        let err = mcp_refusal(state.service.clone(), &api_cfg(), &mcp_cfg("admin")).await;
        assert!(
            matches!(err, StartError::McpConflict(c) if c == McpConflict::token()),
            "{err:?}"
        );
    }

    /// MCP is optional: a taken MCP port leaves the API serving (the TUI tells
    /// the operator), and `require_mcp` reports it as the `Bind` of that port.
    #[cfg(feature = "mcp")]
    #[tokio::test]
    async fn a_taken_mcp_port_leaves_the_api_serving() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::handlers::test_support::test_state(&dir);
        let blocker = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut mcp = mcp_cfg("mcp-token");
        mcp.port = blocker.local_addr().unwrap().port();
        match mcp_refusal(state.service.clone(), &api_cfg(), &mcp).await {
            StartError::Bind { addr, .. } => assert_eq!(addr.port(), mcp.port),
            other => panic!("{other:?}"),
        }
    }

    /// `[mcp] port` equal to `[server] port` is refused by name, rather than
    /// surfacing as a confusing "address in use" from the second bind.
    #[cfg(feature = "mcp")]
    #[tokio::test]
    async fn an_mcp_port_equal_to_the_server_port_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::handlers::test_support::test_state(&dir);
        let port = {
            let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            probe.local_addr().unwrap().port()
        };
        let api = ServerConfig {
            port,
            ..Default::default()
        };
        let mut mcp = mcp_cfg("mcp-token");
        mcp.port = port;
        let err = mcp_refusal(state.service.clone(), &api, &mcp).await;
        assert!(
            matches!(err, StartError::McpConflict(c) if c == McpConflict::port(port)),
            "{err:?}"
        );
        assert!(
            err.to_string().starts_with(McpConflict::port(port).rule()),
            "{err}"
        );
    }

    /// End to end over real HTTP, as a client would: initialize, then call the
    /// `overview` tool and read its text answer.
    #[cfg(feature = "mcp")]
    #[tokio::test]
    async fn initialize_then_call_overview_over_http() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::handlers::test_support::test_state(&dir);
        let server = start_local(
            state.service.clone(),
            &api_cfg(),
            AuthConfig::Token("admin".into()),
            &mcp_cfg("mcp-token"),
            &ServerOverrides::default(),
        )
        .await
        .unwrap();
        let url = server.mcp_url().unwrap();
        let client = reqwest::Client::new();

        let init: serde_json::Value = mcp_post(&client, &url, INIT)
            .bearer_auth("mcp-token")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        // The embedding frontend's identity (the test fixture's), not the crate's.
        assert_eq!(
            init["result"]["serverInfo"]["name"],
            "claude-commander-server-test"
        );
        assert!(
            init["result"]["instructions"]
                .as_str()
                .is_some_and(|i| i.contains("overview")),
            "{init}"
        );

        let call = mcp_post(
            &client,
            &url,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"overview","arguments":{}}}"#,
        )
        .bearer_auth("mcp-token")
        .send()
        .await
        .unwrap();
        assert_eq!(call.status(), 200);
        let call: serde_json::Value = call.json().await.unwrap();
        assert_eq!(
            call["result"]["content"][0]["text"], "There are no sessions.",
            "{call}"
        );
    }

    /// `[mcp] access` decides what `tools/list` offers over the wire: at the
    /// default "read" no write tool is listed and calling one is a JSON-RPC
    /// error (an unknown tool), never a session acted on; at "write" all four
    /// are listed.
    #[cfg(feature = "mcp")]
    #[tokio::test]
    async fn access_decides_whether_the_write_tools_are_served() {
        use claude_commander_core::config::McpAccess;
        const LIST: &str = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#;
        const SEND: &str = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"send_message","arguments":{"session":"x","message":"hi"}}}"#;
        const WRITE_TOOLS: [&str; 4] = [
            "send_message",
            "create_session",
            "restart_session",
            "kill_session",
        ];
        for access in [McpAccess::Read, McpAccess::Write] {
            let dir = tempfile::tempdir().unwrap();
            let state = crate::handlers::test_support::test_state(&dir);
            let mcp = McpConfig {
                access,
                ..mcp_cfg("mcp-token")
            };
            let server = start_local(
                state.service.clone(),
                &api_cfg(),
                AuthConfig::Token("admin".into()),
                &mcp,
                &ServerOverrides::default(),
            )
            .await
            .unwrap();
            let url = server.mcp_url().unwrap();
            let client = reqwest::Client::new();
            let rpc = async |body: &'static str| -> serde_json::Value {
                mcp_post(&client, &url, body)
                    .bearer_auth("mcp-token")
                    .send()
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap()
            };
            rpc(INIT).await;
            let list = rpc(LIST).await;
            let names: Vec<&str> = list["result"]["tools"]
                .as_array()
                .unwrap_or_else(|| panic!("{list}"))
                .iter()
                .filter_map(|t| t["name"].as_str())
                .collect();
            let call = rpc(SEND).await;
            match access {
                McpAccess::Read => {
                    for tool in WRITE_TOOLS {
                        assert!(!names.contains(&tool), "{tool} listed at read: {names:?}");
                    }
                    assert!(names.contains(&"overview"), "{names:?}");
                    assert!(call["error"].is_object(), "{call}");
                    assert!(call["result"].is_null(), "{call}");
                }
                McpAccess::Write => {
                    for tool in WRITE_TOOLS {
                        assert!(names.contains(&tool), "{tool} missing at write: {names:?}");
                    }
                    // Served: the call is answered (no such session), not refused.
                    assert!(call["error"].is_null(), "{call}");
                    assert!(
                        call["result"]["content"][0]["text"]
                            .as_str()
                            .is_some_and(|t| t.starts_with("No session matches")),
                        "{call}"
                    );
                }
            }
        }
    }

    /// The MCP listener never runs without its token, on any bind — off
    /// loopback it is the only gate, since the tunnel's hop is plain HTTP from
    /// another machine — and `start` never invents one: settling it is
    /// `settle_mcp_token`'s job. The refusal says what to set.
    #[cfg(feature = "mcp")]
    #[tokio::test]
    async fn an_mcp_listener_without_a_token_is_refused_on_any_bind() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::handlers::test_support::test_state(&dir);
        for bind in [
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        ] {
            for token in [None, Some(String::new())] {
                let mcp = McpConfig {
                    enabled: true,
                    bind,
                    port: 0,
                    token,
                    ..Default::default()
                };
                let err = mcp_refusal(state.service.clone(), &api_cfg(), &mcp).await;
                assert!(matches!(err, StartError::McpTokenMissing), "{err:?}");
                assert!(err.to_string().contains("Set [mcp] token"), "{err}");
            }
        }
    }

    #[cfg(feature = "mcp")]
    #[tokio::test]
    async fn a_routable_mcp_bind_with_a_token_serves() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::handlers::test_support::test_state(&dir);
        let mut mcp = mcp_cfg("mcp-token");
        mcp.bind = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
        let server = start_local(
            state.service.clone(),
            &api_cfg(),
            AuthConfig::Token("admin".into()),
            &mcp,
            &ServerOverrides::default(),
        )
        .await
        .unwrap();
        let port = server.mcp_addr().unwrap().port();
        let url = format!("http://127.0.0.1:{port}/mcp");
        let client = reqwest::Client::new();
        let anon = mcp_post(&client, &url, INIT).send().await.unwrap();
        assert_eq!(anon.status(), 401);
        let ok = mcp_post(&client, &url, INIT)
            .bearer_auth("mcp-token")
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status(), 200);
    }

    /// Every method on `/mcp` — not just POST — is refused before rmcp sees
    /// it, since anyone on the LAN can reach the port directly.
    #[cfg(feature = "mcp")]
    #[tokio::test]
    async fn every_mcp_method_needs_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::handlers::test_support::test_state(&dir);
        let server = start_local(
            state.service.clone(),
            &api_cfg(),
            AuthConfig::Token("admin".into()),
            &mcp_cfg("mcp-token"),
            &ServerOverrides::default(),
        )
        .await
        .unwrap();
        let url = server.mcp_url().unwrap();
        let client = reqwest::Client::new();
        for method in [
            reqwest::Method::GET,
            reqwest::Method::POST,
            reqwest::Method::DELETE,
            reqwest::Method::PUT,
            reqwest::Method::OPTIONS,
        ] {
            let resp = client
                .request(method.clone(), &url)
                .header("Accept", "application/json, text/event-stream")
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 401, "{method} /mcp without a token");
            let wrong = client
                .request(method.clone(), &url)
                .bearer_auth("admin")
                .send()
                .await
                .unwrap();
            assert_eq!(wrong.status(), 401, "{method} /mcp with the admin token");
        }
    }

    /// A build without the `mcp` feature never listens, whatever the config says.
    #[cfg(not(feature = "mcp"))]
    #[tokio::test]
    async fn without_the_feature_enabled_mcp_does_not_listen() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::handlers::test_support::test_state(&dir);
        let server = start_local(
            state.service.clone(),
            &api_cfg(),
            AuthConfig::Token("admin".into()),
            &mcp_cfg("mcp-token"),
            &ServerOverrides::default(),
        )
        .await
        .unwrap();
        assert!(server.mcp_addr().is_none());
    }

    // --- settle_mcp_token -------------------------------------------------

    #[test]
    fn settling_a_disabled_mcp_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "branch_prefix = \"wt/\"\n").unwrap();
        let mut mcp = McpConfig::default();
        assert!(matches!(
            settle_mcp_token(&mut mcp, &path),
            McpTokenOutcome::Unchanged
        ));
        assert!(mcp.token.is_none());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "branch_prefix = \"wt/\"\n"
        );
    }

    #[cfg(feature = "mcp")]
    #[test]
    fn settling_generates_persists_and_mirrors_a_token() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[mcp]\nenabled = true\n").unwrap();
        let mut mcp = McpConfig {
            enabled: true,
            ..Default::default()
        };
        assert!(matches!(
            settle_mcp_token(&mut mcp, &path),
            McpTokenOutcome::Persisted
        ));
        let token = mcp.token.clone().expect("mirrored into the config");
        assert_eq!(token.len(), 64);
        let on_disk = claude_commander_core::Config::load_from_path(&path).unwrap();
        assert_eq!(on_disk.mcp.token.as_deref(), Some(token.as_str()));
        assert!(on_disk.mcp.enabled);
    }

    #[cfg(feature = "mcp")]
    #[test]
    fn settling_leaves_an_existing_token_and_the_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = "[mcp]\nenabled = true\ntoken = \"configured\"\n";
        std::fs::write(&path, original).unwrap();
        let mut mcp = mcp_cfg("configured");
        assert!(matches!(
            settle_mcp_token(&mut mcp, &path),
            McpTokenOutcome::Unchanged
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    /// A token that could not be saved is one nobody can read, so it is never
    /// kept, on loopback or off: left unset, `start` serves the API without MCP
    /// and says why, rather than guarding MCP with an invisible secret.
    #[cfg(feature = "mcp")]
    #[tokio::test]
    async fn an_unsaveable_token_is_never_kept() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("not-a-dir");
        std::fs::write(&blocker, "").unwrap();
        let state = crate::handlers::test_support::test_state(&dir);
        for bind in [
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        ] {
            let mut mcp = McpConfig {
                enabled: true,
                bind,
                port: 0,
                ..Default::default()
            };
            assert!(matches!(
                settle_mcp_token(&mut mcp, &blocker.join("config.toml")),
                McpTokenOutcome::Unsaved(_)
            ));
            assert!(
                mcp.token.is_none(),
                "{bind}: an unseen token must not be kept"
            );
            let err = mcp_refusal(state.service.clone(), &api_cfg(), &mcp).await;
            assert!(matches!(err, StartError::McpTokenMissing), "{err:?}");
        }
    }

    /// The troubleshooting table in docs/mcp.md quotes the refusals; it must
    /// quote what the code actually prints. Skipped where the crate is built
    /// without the repository's docs beside it.
    #[test]
    fn the_docs_quote_the_real_refusals() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/mcp.md");
        let Ok(docs) = std::fs::read_to_string(path) else {
            // Test output, not logging, so `eprintln!`. `tracing::warn!`
            // would likely print nothing: until a subscriber is installed,
            // events go to `NoSubscriber`, which discards them
            // (tracing-core-0.1.36 `src/dispatcher.rs:202-208`), and this
            // crate's tests appear to install none (only `main.rs` does).
            eprintln!("{path} is not present; skipping");
            return;
        };
        let mut from_env = ServerOverrides::default();
        from_env.set("port", "CC_SERVER_PORT");
        let attributed = McpConflict::port(7878).attributed(&from_env).to_string();
        for quoted in [
            MCP_TOKEN_MISSING,
            McpConflict::token().rule(),
            McpConflict::port(0).rule(),
            &attributed,
            "serving MCP on",
            "MCP request refused: Host",
        ] {
            assert!(
                docs.contains(quoted),
                "docs/mcp.md does not quote {quoted:?}"
            );
        }
    }

    /// A build that cannot serve MCP must not generate or write a token for it.
    #[cfg(not(feature = "mcp"))]
    #[test]
    fn without_the_feature_settling_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[mcp]\nenabled = true\n").unwrap();
        let mut mcp = McpConfig {
            enabled: true,
            ..Default::default()
        };
        assert!(matches!(
            settle_mcp_token(&mut mcp, &path),
            McpTokenOutcome::Unchanged
        ));
        assert!(mcp.token.is_none());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "[mcp]\nenabled = true\n"
        );
    }

    /// The standalone binary serves by `join`ing; if the MCP listener dies,
    /// `join` must return rather than leave a server that silently stopped
    /// serving what the operator enabled — and the API listener must stop too
    /// rather than run on detached from any owner.
    #[tokio::test]
    async fn join_returns_and_stops_the_api_when_the_mcp_listener_stops() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::handlers::test_support::test_state(&dir);
        let mut server = start_local(
            state.service.clone(),
            &api_cfg(),
            AuthConfig::Disabled,
            &McpConfig::default(),
            &ServerOverrides::default(),
        )
        .await
        .unwrap();
        let api = server.addr();
        server.mcp = McpState::Serving(Listener {
            addr: api,
            task: tokio::spawn(async {}),
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), server.join())
            .await
            .expect("join must return once the MCP listener has stopped");

        for _ in 0..200 {
            if tokio::net::TcpStream::connect(api).await.is_err() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the API listener on {api} still accepts after join returned");
    }
}

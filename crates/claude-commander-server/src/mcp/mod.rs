//! The MCP listener: Commander's sessions as tools for an MCP client.
//!
//! The primary client is Claude (the app, including voice) through a custom
//! connector, usually behind an MCP portal and a tunnel — see `docs/mcp.md`.
//! Claude Code over HTTP works too.
//!
//! Deliberately a **separate listener** from the API, serving nothing but
//! `/mcp`: a tunnel routed to this port cannot reach `/api`, `/ws/attach` or the
//! web UI however its paths are rewritten. It has its own bearer token (`[mcp]
//! token`, never the admin one), checked by the same constant-time middleware as
//! `/api` ([`crate::auth::require_bearer`]) in front of the rmcp service.
//!
//! The transport is rmcp's Streamable HTTP in stateless JSON mode: no session
//! ids, no SSE keep-alive, one JSON response per POST. Nothing is held open
//! between requests, so a proxy's idle-connection timeout has nothing to cut,
//! and no sticky routing is needed.
//!
//! Started and stopped by [`crate::embed::start`] alongside the API, never on
//! its own: with no server running, nothing listens.

pub mod format;
pub mod resolve;
pub mod tools;

use std::sync::Arc;

use axum::{
    Router,
    extract::Request,
    http::{StatusCode, header::HOST},
    middleware::{Next, from_fn, from_fn_with_state},
    response::Response,
};
use claude_commander_core::api::CommanderService;
use claude_commander_core::config::McpConfig;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::never::NeverSessionManager,
};

use crate::auth::{AuthConfig, require_bearer};
use crate::embed::MCP_PATH;
use tools::CommanderMcp;

/// Build the MCP listener's router: `/mcp` behind bearer auth, nothing else.
///
/// `Router::layer` (not `route_layer`) on purpose, so an unauthenticated probe
/// of any other path gets the same 401 as `/mcp` rather than a 404 that
/// confirms what is listening.
///
/// Layer order matters: the bearer check is the outermost layer, so every
/// method and path — GET/DELETE on `/mcp` included — is authenticated before
/// rmcp parses anything. The Host-rejection logger sits inside it, so only an
/// authenticated client's misconfiguration is logged, not a LAN scanner's.
pub fn router(service: CommanderService, cfg: &McpConfig, auth: AuthConfig) -> Router {
    let handler = CommanderMcp::new(service);
    let allowed_hosts = cfg.effective_allowed_hosts();
    let transport = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_sse_keep_alive(None)
        .with_allowed_hosts(allowed_hosts.clone());
    let mcp = StreamableHttpService::new(
        move || Ok(handler.clone()),
        Arc::new(NeverSessionManager::default()),
        transport,
    );
    let allowed_hosts = Arc::new(allowed_hosts);
    Router::new()
        .route_service(MCP_PATH, mcp)
        .layer(from_fn(move |req: Request, next: Next| {
            let allowed_hosts = allowed_hosts.clone();
            log_host_rejection(req, next, allowed_hosts)
        }))
        .layer(from_fn_with_state(Arc::new(auth), require_bearer))
}

/// Warn, in Commander's own words, when rmcp refuses a request for its `Host`.
///
/// rmcp logs the rejection too (rmcp-3.12.1 `tower.rs:1347-1350`), but as a
/// DNS-rebinding event that names no config key. Behind a tunnel or reverse
/// proxy the overwhelmingly likely cause is an `allowed_hosts` that lacks the
/// forwarded hostname, so say exactly that.
///
/// Keying on 403 alone is sound for this configuration. rmcp-3.12.1 builds a
/// 403 in exactly one helper (`forbidden_response`,
/// `src/transport/streamable_http_server/tower.rs:1061-1066`), used by the Host
/// check (`:1346-1351`) and the Origin check (`:1372-1385`); the Origin check
/// is skipped outright when `allowed_origins` is empty and
/// `validate_empty_origin_allowlist` is false (`:1361-1363`), which is the
/// default (`:345-346`) and this router never changes either. Auth failures
/// are 401s answered by the outer layer, before this one runs. Pinned end to
/// end by `embed::tests::mcp_checks_the_host_header`.
async fn log_host_rejection(req: Request, next: Next, allowed_hosts: Arc<Vec<String>>) -> Response {
    let host = req
        .headers()
        .get(HOST)
        .and_then(|h| h.to_str().ok())
        .map(str::to_owned);
    let response = next.run(req).await;
    if response.status() == StatusCode::FORBIDDEN {
        tracing::warn!(
            "{}",
            host_rejection_message(host.as_deref(), &allowed_hosts)
        );
    }
    response
}

/// The operator-facing explanation for a refused `Host`.
pub fn host_rejection_message(host: Option<&str>, allowed_hosts: &[String]) -> String {
    let host = host.unwrap_or("<none>");
    format!(
        "MCP request refused: Host `{host}` is not in [mcp] allowed_hosts ({}). \
         If it came through a tunnel or proxy, add that hostname to allowed_hosts and restart.",
        allowed_hosts.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_rejection_names_the_host_and_the_config_key() {
        let msg = host_rejection_message(
            Some("commander-mcp.example.com"),
            &["localhost".into(), "127.0.0.1".into()],
        );
        assert!(msg.contains("`commander-mcp.example.com`"), "{msg}");
        assert!(
            msg.contains("[mcp] allowed_hosts (localhost, 127.0.0.1)"),
            "{msg}"
        );
        assert!(host_rejection_message(None, &[]).contains("`<none>`"));
    }
}

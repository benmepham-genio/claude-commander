//! Server configuration *policy*: the no-auth bind guard.
//!
//! The persisted shape — the `[server]` table of `config.toml` — is
//! [`claude_commander_core::config::ServerConfig`], not a type of this crate's.
//! It moved into core so that `ConfigStore`, which persists by re-serialising the
//! whole `Config`, stops deleting a table it does not model, and so the TUI's
//! settings UI can edit it without depending on this crate. See that type's
//! module docs for the full reasoning.
//!
//! The dependency direction is unchanged (server → core, never the reverse).
//! The `CC_SERVER_*` environment layer is core's too
//! ([`ServerConfig::with_env_overrides`]), so the standalone server and the
//! TUI's embedded one apply the same overrides. What
//! stays here is the refusal to run unauthenticated on a routable address
//! ([`check_no_auth_bind`]), and the binary's flag layer over the env one
//! ([`resolve_config`]).
//!
//! [`ServerConfig::with_env_overrides`]: claude_commander_core::config::ServerConfig::with_env_overrides

use std::net::IpAddr;

use claude_commander_core::config::{ServerConfig, ServerOverrides};

/// Layer the server binary's `--bind`/`--port`/`--token` flags over the
/// `[server]` table core loaded from `config.toml` and the `CC_SERVER_*`
/// environment overrides ([`ServerConfig::with_env_overrides`]), recording
/// which flag supplied each value it replaced so a refusal can name it.
pub fn resolve_config(
    base: ServerConfig,
    bind: Option<IpAddr>,
    port: Option<u16>,
    token: Option<String>,
) -> Result<(ServerConfig, ServerOverrides), Box<dyn std::error::Error>> {
    let (cfg, overrides) = base.with_env_overrides()?;
    Ok(apply_flags(cfg, overrides, bind, port, token))
}

/// The flag half of [`resolve_config`]: each flag given replaces both the
/// value and its attribution, since the flag is the layer the operator typed
/// last. Split out because the env half reads the process environment.
fn apply_flags(
    mut cfg: ServerConfig,
    mut overrides: ServerOverrides,
    bind: Option<IpAddr>,
    port: Option<u16>,
    token: Option<String>,
) -> (ServerConfig, ServerOverrides) {
    if let Some(bind) = bind {
        cfg.bind = bind;
        overrides.set("bind", "--bind");
    }
    if let Some(port) = port {
        cfg.port = port;
        overrides.set("port", "--port");
    }
    if let Some(token) = token {
        cfg.token = Some(token);
        overrides.set("token", "--token");
    }
    (cfg, overrides)
}

/// Reject the dangerous `--allow-no-auth` on a non-loopback bind.
///
/// Disabling authentication is only ever safe on a loopback interface; on any
/// routable address it would expose an unauthenticated session-control API to
/// the network. Returns `Err` with an operator-facing message when
/// `allow_no_auth` is set against a non-loopback `bind`; `Ok` otherwise
/// (loopback + no-auth, or any bind with a token).
pub fn check_no_auth_bind(bind: IpAddr, allow_no_auth: bool) -> Result<(), String> {
    if allow_no_auth && !bind.is_loopback() {
        Err(format!(
            "--allow-no-auth refuses to run on non-loopback bind {bind}: an unauthenticated \
             API would be exposed to the network. Bind to a loopback address (127.0.0.1 / ::1) \
             or configure a token instead."
        ))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    /// A flag replaces the value an env variable set *and* its attribution,
    /// so a refusal names the flag the operator typed, not the variable.
    #[test]
    fn a_flag_replaces_the_env_attribution() {
        let mut env = ServerOverrides::default();
        env.set("port", "CC_SERVER_PORT");
        env.set("token", "CC_SERVER_TOKEN");
        let base = ServerConfig {
            port: 9001,
            ..ServerConfig::default()
        };
        let (cfg, overrides) = apply_flags(base, env, None, Some(9100), None);
        assert_eq!(cfg.port, 9100);
        assert_eq!(overrides.source("port"), Some("--port"));
        assert_eq!(
            overrides.source("token"),
            Some("CC_SERVER_TOKEN"),
            "a flag not given leaves the env attribution alone"
        );
        assert_eq!(overrides.source("bind"), None);
    }

    #[test]
    fn every_flag_records_itself() {
        let bind = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        let (cfg, overrides) = apply_flags(
            ServerConfig::default(),
            ServerOverrides::default(),
            Some(bind),
            Some(1),
            Some("t".into()),
        );
        assert_eq!(
            (cfg.bind, cfg.port, cfg.token.as_deref()),
            (bind, 1, Some("t"))
        );
        assert_eq!(overrides.source("bind"), Some("--bind"));
        assert_eq!(overrides.source("port"), Some("--port"));
        assert_eq!(overrides.source("token"), Some("--token"));
    }

    #[test]
    fn no_auth_on_loopback_is_ok() {
        assert!(check_no_auth_bind(IpAddr::V4(Ipv4Addr::LOCALHOST), true).is_ok());
        assert!(check_no_auth_bind(IpAddr::V6(Ipv6Addr::LOCALHOST), true).is_ok());
    }

    #[test]
    fn no_auth_on_non_loopback_is_rejected() {
        let err = check_no_auth_bind(IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)), true)
            .expect_err("0.0.0.0 + --allow-no-auth must be rejected");
        assert!(
            err.contains("loopback"),
            "message should explain why: {err}"
        );
    }

    #[test]
    fn token_on_non_loopback_is_ok() {
        // No `--allow-no-auth` → a token is in force, so any bind is allowed.
        assert!(check_no_auth_bind(IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)), false).is_ok());
    }
}

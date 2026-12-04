# MCP: asking Claude about your sessions

Claude Commander can expose its sessions to any [Model Context
Protocol](https://modelcontextprotocol.io) client, so you can ask Claude — in the
app, by voice, or in Claude Code — "does anything need me?" or "what is the login
fix doing?" and get a short spoken-style answer.

It is an extra listener inside the Commander server. It runs only while the server
runs, on its own port, serves nothing but `/mcp`, and has its own bearer token.

## Tools

Every tool is read-only and answers in a few plain sentences (session titles, not
ids), with the details a model needs for a follow-up call alongside as structured
JSON.

| Tool | What it answers |
|---|---|
| `overview` | How many sessions need input, are working, idle or stopped; who needs you; open PRs. Start here. |
| `list_sessions` | One line per session, newest first. Optional `project` filter. |
| `get_session` | One session's state, branch, PR and change summary. |
| `read_session_output` | The last lines of a session's terminal (`lines`: default 20, max 200). |
| `get_session_diff` | A session's diffstat, or with `full = true` the diff itself (truncated past 400 lines). |
| `list_projects` | Projects and their session counts. |

Sessions are named loosely: an exact title or id, an id prefix, a title or branch
with different punctuation ("mcp-server" for "MCP server"), all the words of a
title, or a fuzzy match. A name that fits several sessions gets a "did you mean …?"
answer listing them rather than a guess.

## Enabling it

Add to `config.toml` (see [configuration.md](configuration.md) for its location):

```toml
[mcp]
enabled = true
```

Then run the server: `claude-commander --serve`, `[server] auto_start = true`, or
the standalone `claude-commander-server`. With no server running, nothing listens.
On the first run with `enabled = true` a token is generated and written back as
`[mcp] token`; copy it from the file. If it cannot be written, the token is
discarded and MCP does not start — a per-run token nobody was shown could not be
given to a connector anyway. Like everything under `[server]`, `[mcp]` is read
once at startup, so changes need a restart.

MCP is optional. When it cannot start (a missing or reused token, a taken port,
the API's own port), the TUI keeps serving the API and says why in a status
message and the log; the standalone `claude-commander-server` refuses to start
instead, so a supervisor sees the failure.

| Key | Default | |
|---|---|---|
| `enabled` | `false` | Run the MCP listener beside the server. |
| `bind` | `127.0.0.1` | Interface to listen on. |
| `port` | `7880` | Its own port — never the API's: MCP is not started on `[server] port`, and while MCP is enabled the settings modal will not save one. |
| `token` | generated | Bearer token clients must send. Must differ from `[server] token`: MCP is not started if they match, and while MCP is enabled the settings modal will not save a `[server] token` equal to it. |
| `allowed_hosts` | `["localhost", "127.0.0.1", "::1"]` | `Host` header values accepted (DNS-rebinding protection). An entry without a port matches any port. An empty list means the loopback default, never "any host". |

The settings modal's **Server** tab edits everything except the token. Its
port and token checks use the values in `config.toml`; `CC_SERVER_*`
overrides are checked when the server starts.

Builds that don't want MCP at all can drop it (and its `rmcp` dependency) with
the server crate's `mcp` feature: `default-features = false`.

## Claude Code

```sh
claude mcp add --transport http commander http://127.0.0.1:7880/mcp \
  --header "Authorization: Bearer <token>"
```

## Security model

- **Separate token.** The `[server]` token unlocks the whole API — creating
  sessions runs programs on this machine. The MCP token is meant to be handed to a
  third party (a connector, a portal), so it opens only `/mcp`, and the API never
  accepts it.
- **Separate port, one path.** The MCP port serves only `/mcp`; every other path is
  a 401 without the token and a 404 with it. A tunnel routed to it cannot reach
  `/api`, `/ws/attach` or the web UI.
- **Always authenticated.** There is no unauthenticated MCP mode, even on loopback
  and even when the API runs with `--allow-no-auth`. Every method and path is
  checked before the MCP transport sees the request, and a non-loopback bind
  without a configured token refuses to start.
- **Host allow-list.** Requests whose `Host` is not in `allowed_hosts` are refused
  with 403, which defeats DNS rebinding against a loopback listener.

## Behind a Cloudflare tunnel and MCP portal

The deployment this was built for: Claude (web, mobile, voice) reaches Commander
on a home machine with no inbound ports open, through a Cloudflare MCP portal for
user sign-in and a Cloudflare Tunnel for transport — with `cloudflared` running
on a **different machine on the LAN** from Commander. Hostnames and addresses
below are placeholders.

```
Claude ──▶ MCP portal (OAuth) ──▶ Cloudflare edge ──▶ cloudflared (LAN host A)
                                                         │ plain HTTP across the LAN
                                                         ▼
                                       Commander MCP listener (LAN host B, :7880)
```

1. **Bind to Commander's LAN address.** `cloudflared` is on another machine, so
   loopback is out of reach:

   ```toml
   [mcp]
   enabled = true
   bind = "192.168.1.50"     # Commander's LAN address (or "0.0.0.0")
   ```

   The MCP listener **requires** `[mcp] token`, on this bind as on any other.
   Normally it is generated and saved on the first run; if it cannot be saved
   (or was removed by hand) MCP does not start and the server says why, rather
   than guarding a LAN-reachable port with a per-run token nobody can read.
2. **Route the tunnel to the MCP port.** In the tunnel's configuration, add a
   public hostname, e.g. `commander-mcp.example.com`, whose service is
   `http://192.168.1.50:7880` — Commander's LAN address and the MCP port, **not**
   the API's 7878. Routing it to the API would expose the full session-control
   surface.
3. **Allow the hostnames clients will send.** By default `cloudflared` passes the
   public hostname through as the `Host` header, and a LAN client (Claude Code on
   another machine) sends the address it dialled, e.g. `192.168.1.50:7880`. List
   both — an entry without a port matches any port — keeping loopback for local
   clients:

   ```toml
   [mcp]
   allowed_hosts = [
     "localhost", "127.0.0.1", "::1",
     "commander-mcp.example.com",   # forwarded by cloudflared
     "192.168.1.50",                # LAN clients dialling Commander directly
   ]
   ```

   A request with any other `Host` is a 403, and the server logs a warning naming
   the refused host and the `allowed_hosts` key, so a missing entry is easy to
   spot.
4. **Protect the hostname with Cloudflare Access** — an Access application on
   `commander-mcp.example.com` whose policy admits only the portal (a service-auth
   policy), so the public hostname is not usable by anyone who learns it.
5. **Put an MCP portal in front.** Add `https://commander-mcp.example.com/mcp` as a
   server in a Cloudflare MCP portal, configured to send
   `Authorization: Bearer <[mcp] token>` to it. The portal handles OAuth sign-in
   for Claude and prefixes tool names with the server's name (so `overview`
   appears as something like `commander_overview`).
6. **Connect Claude** to the portal's URL as a custom connector.

**The LAN hop is the weak link.** Cloudflare Access protects the public hostname,
not Commander's port: anything on the LAN can connect to `192.168.1.50:7880`
directly and bypass Cloudflare entirely. There the MCP bearer token is the only
gate — every method and path on the port is checked against it before anything
else runs — and it crosses the LAN **in plaintext**, readable by anything that
can observe that traffic. So:

- firewall the MCP port to accept connections only from the `cloudflared` host
  (and any LAN machine you run Claude Code on), e.g. with `nftables`/`ufw` on
  Commander's machine;
- treat the MCP token as a secret, distinct from `[server] token` (the server
  will not start MCP if they match), and rotate it by deleting it and restarting
  if you suspect it leaked.

Cloudflare's dashboards and APIs change; treat steps 2, 4 and 5 as the shape of
the setup rather than click-by-click instructions, and check Cloudflare's own
documentation for the current way to configure each. That `cloudflared` forwards
the public hostname as `Host` is its default as observed in this deployment; a
tunnel configured with an origin `httpHostHeader` override sends that value
instead, which is then what `allowed_hosts` must contain.

The transport is stateless and answers each request with a single JSON response
(no long-lived event streams), so a proxy's idle-connection timeout does not cut
it off mid-session.

## Troubleshooting

| Symptom | Cause |
|---|---|
| Connection refused | The server isn't running, `[mcp] enabled` is false, MCP was refused at startup (see the rows below), or the port differs. The server logs `serving MCP on http://…/mcp` when it starts the listener. |
| 401 | Missing or wrong token — or the `[server]` token was sent instead of `[mcp] token`. |
| 403 `Forbidden: Host header is not allowed` | The request's `Host` (a tunnel hostname, or the LAN address a client dialled) is not in `allowed_hosts`. The server logs a warning starting `MCP request refused: Host` that names the refused host and the `allowed_hosts` it was checked against. |
| MCP not started: "[mcp] is enabled but [mcp] token is not set, so the MCP listener was not started" | No token: one was generated but could not be saved (an earlier log line says why — usually an unwritable `config.toml`). Set one, or fix the file and restart so one is generated and saved. |
| MCP not started: "[mcp] token must differ from [server] token" | Set a different `[mcp] token`, or delete it to have one generated. While MCP is enabled, the settings modal refuses an edit that would cause this. |
| MCP not started: "[mcp] port must differ from [server] port" | Give `[mcp] port` its own port (the default is 7880). While MCP is enabled, the settings modal refuses an edit that would cause this. |
| MCP not started: "could not bind …" | Something else holds the MCP port — often another Commander server already running. |

In the TUI "MCP not started" is a status message, and the API keeps serving; the
standalone server prints the same reason and exits.

When the conflicting `[server]` value did not come from `config.toml`, the
refusal says where it did come from — a `CC_SERVER_*` variable, or one of the
standalone server's `--port` / `--token` flags — for example
`[mcp] port must differ from [server] port (both are 7878; server port from CC_SERVER_PORT)`.
The settings modal checks only the file's values, so its refusals never name one.

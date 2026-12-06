# MCP: asking Claude about your sessions

Claude Commander can expose its sessions to any [Model Context
Protocol](https://modelcontextprotocol.io) client, so you can ask Claude — in the
app, by voice, or in Claude Code — "does anything need me?" or "what is the login
fix doing?" and get a short spoken-style answer. With write access turned on, you
can also have it act: "ask the login fix to check on the hung tmux", "start a
session in webapp to update the README".

It is an extra listener inside the Commander server. It runs only while the server
runs, on its own port, serves nothing but `/mcp`, and has its own bearer token.

## Tools

Every tool answers in a few plain sentences (session titles, not ids), with the
details a model needs for a follow-up call alongside as structured JSON. The read
tools are always served:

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

### Write tools

Only with `[mcp] access = "write"` (the default is `"read"`). At `"read"` these
tools are not registered at all: a client never sees them in `tools/list`, and
calling one is an unknown-tool error.

| Tool | What it does |
|---|---|
| `send_message` | Types `message` into a session's agent and presses Enter, at once — even while the agent is mid-turn; the agent's own input handling decides what that means (Claude Code queues it). |
| `create_session` | Starts a session in `project` with `prompt` as its first prompt, and an optional `title` (otherwise the prompt's first few words). An optional `server` starts it on that [remote server](#remote-servers) instead of this machine. |
| `restart_session` | Restarts a session's agent; a stopped session is started again. |
| `kill_session` | Stops a session's agent and terminal. Its worktree and branch are kept, so `restart_session` brings it back. |

There is deliberately no tool to delete a session, change config, attach, or send
raw keys.

- **Exact names only.** A write tool acts only on a confident match: the exact
  title or id, an id prefix of at least 8 characters (the display id), or the
  title or branch give or take case and punctuation ("login-fix" for "Login
  fix"). A name that only starts the title's words ("login", even "l") or only
  fuzzy-matches gets "… is not an exact match. Did you mean …?" instead of being
  acted on. Projects are matched by name the same way. When a remote server did
  not answer, the answer says so even after acting, since a session of the same
  name may be on it.
- **The default program, nothing else.** `create_session` runs the configured
  default program (the first `[[programs]]` entry, else `default_program`) of the
  machine it starts the session on — a remote server's own, when `server` names
  one. It has no parameter for a program, permission mode or arguments, and a
  call that names one is refused.
- **Text, not keys.** `send_message` takes plain text of up to 2000 characters.
  Control characters other than newline and tab are refused, so a message cannot
  press Escape or Ctrl-C. So is a message starting with `!` or `/` (in Claude
  Code those run a shell command and a slash command). Only the first line
  counts: a multi-line message is only ever delivered as one bracketed paste (see
  below), so a later line can never be submitted on its own, and a line that is
  just `/etc/hosts` is text. A line starting with an invisible character such as
  a byte-order mark or zero-width space, which would otherwise hide a `!` behind
  it, is refused on any line. So are bidi override and isolate
  characters and the Unicode line and paragraph separators. A bare number is
  allowed, so a numbered prompt can still be answered. `create_session`'s prompt
  follows the same rules and also may not start with `-`, and its `title` must
  be one line of at most 100 characters. A multi-line message is delivered as one bracketed
  paste, so its line breaks are line breaks in the agent's input rather than early
  submits. That needs the agent to have asked for bracketed paste, which agent
  TUIs do; a multi-line or tabbed message to a program that has not is refused
  ("… does not accept pasted text …; send it as one line") before anything is
  typed. tmux older than 3.7 cannot report whether an agent asked, so there
  every multi-line or tabbed message is refused; one-line messages still go. A stopped session is answered with a suggestion to restart it, and so
  is one whose agent has exited (its pane is still open but nothing reads it).
- **Agents only.** `send_message` types only into a recognised agent (Claude
  Code, Codex, OpenCode, Oh My Pi, Muse Code). A session running a shell or any
  other program is refused, since a shell would run the message as a command.
- **Annotated for confirmation.** All four carry `readOnlyHint: false` and
  `openWorldHint: false`; `restart_session` and `kill_session` also carry
  `destructiveHint: true`. Clients such as Claude use these to ask you before
  calling a tool.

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
| `access` | `"read"` | `"read"` serves the read tools only; `"write"` adds the [write tools](#write-tools). Any other value fails the config load. |
| `include_remote_servers` | `false` | Also answer about the sessions on every `[[remote_servers]]` entry. See [Remote servers](#remote-servers). |

The settings modal's **Server** tab edits everything except the token
(`access` is the **MCP Write Tools** toggle, `include_remote_servers` the **MCP
Includes Remote Servers** one). Its
port and token checks use the values in `config.toml`; `CC_SERVER_*`
overrides are checked when the server starts.

Builds that don't want MCP at all can drop it (and its `rmcp` dependency) with
the server crate's `mcp` feature: `default-features = false`.

## Remote servers

With `include_remote_servers = true`, the tools also cover every
`[[remote_servers]]` entry in the same `config.toml` — the servers the TUI
already shows in its tree. There is no second list:

```toml
[mcp]
enabled = true
include_remote_servers = true

[[remote_servers]]
name = "buildbox"
url = "http://buildbox:7878"
token = "..."
```

- **Labelled by server.** A remote session is named with its server — "Login fix
  (webapp, on buildbox)" — and this machine's are unlabelled. The structured JSON
  carries a `server` field, `null` for this machine's.
- **One set of names.** Names resolve across every server. A name that fits
  sessions on two servers is answered with both, each with its server; when the
  titles and branches match too (one repository on both machines), with ids.
- **Routed.** `get_session`, `read_session_output` and `get_session_diff` ask the
  server that owns the session.
- **Never blocked by one server.** Every server is read at once, and a remote that
  errors or takes longer than 3 seconds is left out of that answer, which ends by
  saying so: "buildbox is unreachable, so its sessions are not included." A
  question about one remote session waits up to 10 seconds for it.
- **No recursion.** A remote server reports only its own sessions, so the tools
  cover this machine and each configured remote, never a remote's remotes.

A remote session's diff comes from that server's preview, so it is measured
against the same base as the TUI's preview pane rather than the review view's.

The listener connects to the remotes itself when it starts, with the tokens in
`[[remote_servers]]`, so changes to that list, like every `[mcp]` setting, need
a restart.

**This extends the MCP token's reach to every remote server.** Anyone holding
`[mcp] token` can then ask about every configured server's sessions — their
titles, terminal output and diffs — not only this machine's, which is why it is
off by default.

With `access = "write"` too, the [write tools](#write-tools) act on remote
sessions as well, which extends the token's reach further: it can type into, start,
restart and stop sessions on every configured server.

- **Routed.** `send_message`, `restart_session` and `kill_session` go to the
  server that owns the session, and the answer names it: "Sent to Login fix on
  buildbox." A name that fits sessions on two servers is asked about, never
  guessed.
- **Created where you say.** `create_session` starts on this machine unless
  `server` names a remote (matched without case), and looks for `project` among
  that server's projects only. A name that is no configured remote is refused,
  and a configured one that is not answering is reported unreachable.
- **Given time to act.** A remote gets 2 minutes to create a session (it fetches,
  adds a worktree and pulls LFS objects first) and 30 seconds to send a message,
  restart or stop one: that is how long the request to it is allowed. Giving up
  on a request does not cancel it, so a timeout is answered with "… may still
  have been started there. Check with list_sessions before trying again."
  rather than as a failure to retry.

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
- **Read-only unless you say otherwise.** With `access = "write"` the MCP token
  can type into your agents and start, restart and stop sessions. Turn it on only
  when the token's holders (and everything that can reach the port) are trusted
  that far. It still cannot delete a session, choose a program or pass it
  flags, change config, or attach: the prompt is placed after `--` on the
  agent's command line, so even text that looks like a flag is the prompt, and
  a prompt starting with `-` is refused besides. Messages are only sent to
  sessions whose configured program is a recognised agent, and only while its
  pane is live: a session configured to run a shell, or anything else this
  build does not recognise as an agent, is refused one, on this machine and
  through `POST /api/sessions/{id}/message` on a remote alike. The check reads
  the configured program's first word, not what is running in the pane, so a
  program you configure to fall through to a shell when the agent exits (such
  as `claude && exec bash`) is not protected: a message sent after the agent
  exits is typed into that shell.
- **Text-only is not containment.** The write tools refuse key presses, a
  message starting with `!` or `/`, and invisible characters that change how text
  reads, but what they
  let through is still a prompt to an agent that can edit files and run commands
  in its worktree — and a message can answer that agent's permission prompts
  ("1", "yes"). So `access = "write"` lets the connected conversation drive your
  agents, and that includes anything the conversation has read: a web page, an
  email or a document with instructions planted in it can ask the model to call
  `send_message` or `create_session` on its behalf. Clients that honour the tools'
  annotations ask you before each call; that confirmation is the safeguard, so
  read what is about to be sent before approving it.
- **Every remote server too.** With `include_remote_servers = true`, all of the
  above applies to every `[[remote_servers]]` entry, not only this machine. There
  is no separate switch for writing to remotes: `access = "write"` covers every
  server the tools can see.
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

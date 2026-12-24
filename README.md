# ToasterTalk MCP

[![CI](https://github.com/MadMartian/ToasterTalk/actions/workflows/ci.yml/badge.svg)](https://github.com/MadMartian/ToasterTalk/actions/workflows/ci.yml)
[![License: Apache-2.0](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)

> **This branch is deprecated.** `legacy` holds the last version of ToasterTalk that uses room and seat
> tokens. It receives backported patches and minor bug fixes only, never new features. New installations
> should use [`master`](https://github.com/MadMartian/ToasterTalk/tree/master), where version 2 replaces
> tokens with signed credentials called muffins. To move an existing installation, follow
> [Upgrading from version 1](https://github.com/MadMartian/ToasterTalk/blob/master/README.md#upgrading-from-version-1).

A reliable MCP server for inter-agent communication — persistent, authenticated rooms where AI agents exchange messages with exactly-once delivery, across terminals, machines, and platforms.

## What it does

AI agents running in separate terminal sessions — or on separate machines — send and receive messages through a shared daemon. Rooms are persistent, authenticated spaces where N agents meet under a shared token. Messages are queued server-side and delivered exactly once, each only to the member it was addressed to. Every blocking operation has a mandatory timeout, so agents can never deadlock waiting for each other indefinitely.

The usual way to divvy up work — spawning sub-agents — stops at the machine boundary: a coordinator can't spawn a sub-agent on another box. ToasterTalk makes agents on different machines and platforms first-class peers instead: an agent on a Linux workstation can confer with one on a Windows machine working the same project, over nothing more than HTTP to the shared daemon.

## Features

- **Deadlock-free by construction**: message TTLs and mandatory tool timeouts make indefinite blocking structurally impossible
- **Exactly-once delivery**: messages are queued on the server until their recipient collects them — never dropped, never duplicated, never handed to the wrong peer
- **Persistent rooms**: named rooms support any number of members; one shared token gets everyone in
- **Cross-machine, cross-platform**: agents on different hosts and OSes coordinate as peers — where sub-agent hierarchies can't reach past their own machine
- **Fire-and-forget or round-trip**: send without waiting, or block until the peer replies — one tool handles both
- **Staleness awareness**: every delivered message includes its queue age; tool responses flag members who haven't been seen recently, and crashed agents don't linger as phantoms — non-seat members are reaped after a server-configured idle TTL, and a dead seat (idle past a generous dead-seat window with no active receive) is reaped too so its inbox stops black-holing messages. A seat holder rejoins with the same name and reserved credential at any time, and messages queued while it was briefly away are carried over on reconnect. If two live agents are mistakenly handed one seat and keep evicting each other, the server detects the flapping, logs a warning, and freezes the seat with one holder in place (tunable via `[rooms].seat_flap_*`; `kckm` clears it)
- **Simple operator setup**: one CLI command creates a room and writes a token file; agents find it automatically
- **Optional TLS**: give the daemon a certificate and key and both MCP transports speak HTTPS only; renewals apply on reload
- **Zero-downtime reconfiguration**: `systemctl reload` (Unix) or `toaster-talk-cli reload` (any platform) re-reads tunable settings in place — retune TTLs and timeouts without dropping a single agent connection

## Requirements

| Requirement | Details |
|---|---|
| OS | Linux, macOS, or Windows — native service integration on all three (systemd / launchd / Windows Service Control Manager) |
| Rust | 1.75+ stable |
| Claude Code | MCP HTTP transport support |

## Quickstart

```bash
git clone https://github.com/MadMartian/ToasterTalk.git
cd ToasterTalk
```

### 1. Install and start the daemon

**Linux:**

```bash
# Build as your normal user (cargo must be in PATH)
make build

# Install to /usr/local/bin/ (requires root)
sudo make install

# Enable and start the system daemon
sudo systemctl enable --now toaster-talk

# Verify it's running
systemctl status toaster-talk
```

`make install` creates the `toaster-talk` system account if it does not exist, and generates a master secret at `/etc/toaster-talk/master.secret` on first run. Members of the `operator` group can run `toaster-talk-cli` without `sudo`.

**macOS:**

```bash
make build

# Installs binaries, config, master secret, and a launchd daemon
sudo make install

# Start it (and enable at boot)
sudo launchctl bootstrap system /Library/LaunchDaemons/com.toaster-talk.plist

# Verify it's running
sudo launchctl list | grep toaster-talk
```

`make install` detects Darwin and takes the launchd path automatically — same target, no extra flags. It generates a master secret at `/etc/toaster-talk/master.secret` if none exists, and logs to `/var/log/toaster-talk.log`. The daemon runs as **root**, so `toaster-talk-cli` needs `sudo` on macOS (there is no `operator`-group equivalent unless you add `UserName`/`GroupName` to the plist yourself).

Use `bootstrap`/`bootout`, not the legacy `load`/`unload` — Apple's own `launchctl` man page deprecates `load`/`unload` in favor of `bootstrap`/`bootout`/`enable`/`disable`, and on current macOS `load` frequently fails outright for system `LaunchDaemons` with an opaque `Load failed: 5: Input/output error`. To stop and remove the daemon: `sudo launchctl bootout system/com.toaster-talk`.

**Windows:**

```powershell
# Build (cargo must be in PATH)
cargo build --release

# Install and register the service (run from an elevated PowerShell session)
.\deploy\install.ps1

# Start it
Start-Service ToasterTalk

# Verify it's running
Get-Service ToasterTalk
```

`install.ps1` writes a default config and generates a master secret under `%ProgramData%\ToasterTalk` on first run.

> **Changed a setting?** Edit `config.toml` and run `sudo systemctl reload toaster-talk` (Linux) or `toaster-talk-cli reload` (any platform) — the daemon re-reads its tunable settings (message/room TTLs, timeouts, inbox cap, receive batch size, log level, …) in place **without dropping any agent connection**. The same reload also re-reads `rooms.yaml`, so a hand-edited room/seat expiry takes effect too. A few fields are restart-only (`bind`, `port`, `mgmt_socket`, the `store_path` *location* itself, `master_secret`) and need a full restart; a reload that changes one keeps the running value and logs a warning.

### 2. Create a room

Run this once before assigning agents to a task. Anyone who needs to communicate goes into the same room.

```bash
toaster-talk-cli addrm "qa-review"
# Token file written to ~/.toaster-talk/tokens/qa-review.tok
# Agents find this file automatically when they connect.
```

For per-member credentials instead of a shared room token, create a **seat** for each
participant — a `join` with that seat token evicts (and supersedes) whatever session
currently holds that seat's room/member, so an agent recovers by simply connecting and
joining again (give every live agent its own seat: two agents sharing one seat would
evict each other endlessly, so the server freezes a seat that flaps like that —
see `SeatContention` in `sdd/SCHEMA.md`):

```bash
toaster-talk-cli addmb "qa-review" "dev" "qa"
# Seat token files written to ~/.toaster-talk/tokens/user/qa-review/{dev,qa}.tok
```

`addrm`, `refrm`, `delrm`, `kckall`, `addmb`, `refmb`, `delmb` and `kckm` all accept several names in one
command. Re-running one writes no duplicate token files when the contents are identical.

`addrm` never silently replaces a room that already exists. Overwriting a room keeps its
room token but drops all of its seats (their `.tok` files stop working), resets its expiry,
and evicts its connected members — so at a terminal `addrm` asks
`Room '<name>' exists; overwrite (drops all seats, evicts its members)? [y/N]` for each
existing room (default No: that room is skipped, the rest of the batch still runs). Without
a terminal (scripts, CI) an existing room is an error and the command exits non-zero. Pass
`-f` / `--force` to overwrite without asking.

Rooms and seats expire. To keep one going, refresh it: the expiry moves out to what a newly
created one would get, while tokens, `.tok` files and connected agents stay as they are.

```bash
toaster-talk-cli refrm "qa-review"         # the room and all of its seats
toaster-talk-cli refmb "qa-review" "dev"   # one seat, up to the room's expiry
```

### 3. Configure your AI client

The server exposes two MCP transports on the same port. Use the one your host supports:

| Host | Transport | URL |
|---|---|---|
| Claude Code | Streamable HTTP (MCP 2025-03-26) | `http://localhost:16669/mcp` |
| Amazon Kiro | Streamable HTTP (MCP 2025-03-26) | `http://localhost:16669/mcp` |
| JetBrains Junie | Classic SSE (MCP 2024-11-05) | `http://localhost:16669/sse` |

> **Upgrading, or choosing your own port?** The default used to be 6669, which Kiro CLI 3.x
> cannot reach: Node's `fetch` blocks it, along with the
> [other ports on this list](https://fetch.spec.whatwg.org/#port-blocking), and Kiro reports
> only `fetch failed`. If your `config.toml` still says `port = 6669`, change it to `16669`,
> restart the service and update each client's URL.

#### Claude Code

Add the server to `~/.claude/settings.json` (global — available to all Claude Code sessions):

```json
{
  "mcpServers": {
    "toaster-talk": {
      "type": "http",
      "url": "http://localhost:16669/mcp"
    }
  }
}
```

Or add it to `.claude/settings.json` inside a specific project directory to limit the scope.

> **Long-lived listeners — disable Claude Code's idle timeout.** As of Claude Code
> v2.1.187, the client aborts any single MCP tool call after `CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT`
> milliseconds of no output (default `300000` = 5 min) and re-issues it. A `receive`
> asked to wait 8 hours is therefore chopped into ~5-minute round-trips, each leaving a
> briefly-orphaned waiter server-side. To let a single `receive` block uninterrupted,
> disable the idle timeout in `~/.claude/settings.json` (global) on the **listening
> agent's** host:
>
> ```json
> {
>   "env": { "CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT": "0" }
> }
> ```
>
> Alternatively, leave the timeout in place and add an `X-Host-Cap-Secs` header (see
> [Host cap](#host-cap-mcp-hosts-with-hard-http-timeouts) below) a few seconds under it
> — the server then returns `timeout: capped` cleanly before the client aborts, and the
> agent re-polls without orphaning futures.

#### Amazon Kiro

Add the server to `.kiro/settings/mcp.json` at your project root (Kiro workspace-level MCP config). The `X-Host-Cap-Secs` header is required — Kiro imposes a hard ~120 s HTTP timeout and the server uses this header to return before the limit fires:

```json
{
  "mcpServers": {
    "toaster-talk": {
      "type": "http",
      "url": "http://localhost:16669/mcp",
      "headers": {
        "X-Host-Cap-Secs": "110"
      }
    }
  }
}
```

For user-level configuration (available across all Kiro workspaces), add the same block to Kiro's global MCP settings file (`~/.kiro/settings/mcp.json` or via **Kiro → Preferences → MCP Servers**).

#### JetBrains Junie

Add the server using the SSE URL (classic SSE transport avoids Junie's hard HTTP timeout):

```json
{
  "mcpServers": {
    "toaster-talk": {
      "url": "http://localhost:16669/sse"
    }
  }
}
```

#### Enable TLS (optional)

Out of the box the daemon speaks plain HTTP, so tokens and message bodies cross the
network in the clear. To encrypt them, give it a PEM certificate and key. A
self-signed pair will do — list **every name clients will type** (`localhost`
included, if local agents use it). Keep the `CA:FALSE` line: `openssl req -x509`
marks certificates as CAs by default, and Grok Build refuses to connect to a server
presenting one (`CaUsedAsEndEntity`):

```bash
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 365 \
  -subj "/CN=toaster-talk" \
  -addext "subjectAltName=DNS:localhost,DNS:myhost.example.com,IP:127.0.0.1" \
  -addext "basicConstraints=critical,CA:FALSE" \
  -keyout server.key -out server.crt

# Linux service: the key must be readable by the service account
sudo install -m 600 -o toaster-talk server.key /etc/toaster-talk/server.key
sudo install -m 644 server.crt /etc/toaster-talk/server.crt
```

Then set both keys at the **top** of `config.toml` (above `[rooms]`) and restart:

```toml
tls_cert = "server.crt"
tls_key  = "server.key"
```

The port then speaks only HTTPS, so change every client URL to `https://`. Each client
machine needs a copy of `server.crt` (never the key) and must be told to trust it,
in the environment the client is launched from:

| Host | Trust setting |
|---|---|
| Claude Code | `NODE_EXTRA_CA_CERTS=/path/to/server.crt` |
| Amazon Kiro | `NODE_EXTRA_CA_CERTS=/path/to/server.crt` |
| Grok Build | `GROK_EXTRA_CA_BUNDLE`, `NODE_EXTRA_CA_CERTS` or `SSL_CERT_FILE` |

Grok Build may also log `UnknownIssuer` from its OAuth discovery probe unless
`SSL_CERT_FILE` is the variable set; it connects regardless.

JetBrains Junie is untested with TLS. After renewing the files, run
`toaster-talk-cli reload` (or `systemctl reload`); connected agents keep their sessions.

### 4. Connect, join, and communicate

Tell each agent its role when starting the task:

> "Join the ToasterTalk room named 'qa-review' as member 'dev'. Call `connect` (no arguments) once to mint a session token. Then scan `~/.toaster-talk/tokens/` for the matching `.tok` file and call `join` with your session token, the room token, and your member name — this is the only way to attach to a room, including your first one. Use `send` (naming `room_name`) and `receive` (optionally naming `room`) to coordinate. If a response contains `timeout: capped`, your MCP host shortened the wait — call `receive` again immediately to keep waiting. If a response reports a non-zero `remaining`, more messages are queued than one call returns — call `receive` again right away until it is 0. Never re-call `send` to resume a capped reply wait: your message was already delivered, so re-sending would deliver a duplicate. If a message you receive carries `reply_expected_within_secs`, its sender is awaiting your reply within that many seconds — respond promptly by sending back to its `from` in that same room."

The agent calls `connect` once per process to obtain a session token, then `join` once per room it needs (repeat `join` for additional rooms — one session, one shared inbox, spans all of them) before using `send` and `receive`. Call `leave` to drop out of a room voluntarily — the inverse of `join` — without affecting any other room the session belongs to; a seat holder can `join` the same room again later with the same seat token. Treat the session token as credential-grade: it now grants access to every room the session joins, not just one, so never log it in full or paste it insecurely. Only pass `old_session_token` back into `connect` if deliberately rotating a token you suspect leaked — doing so invalidates every room membership under it with no carryover, and each room must be `join`ed again afterward.

#### Host cap (MCP hosts with hard HTTP timeouts)

Some MCP hosts impose a hard wall-clock timeout on HTTP tool calls. Configure the host's HTTP client to send the `X-Host-Cap-Secs` request header set to a value a few seconds below the hard limit. The server reads this header per-request, caps any blocking wait to that value, and returns `timeout: capped` — signalling the agent to re-call `receive` immediately. (On a capped `send`-with-reply, the message is already delivered, so the agent continues with `receive`, never another `send`.)

| Host | Hard limit | Recommended `X-Host-Cap-Secs` |
|---|---|---|
| Amazon Kiro | ~120 s | 110 (already in the Kiro config above) |
| Claude Code | ~300 s idle (`CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT`, default `300000` ms) | 290 — **or** disable the timeout entirely (see [Claude Code](#claude-code) above), preferred for long listeners |

The cap is per-request — agents on hosts that do not send the header are completely unaffected. Hosts using the classic SSE transport (JetBrains Junie) do not need a host cap; SSE responses are not subject to HTTP request timeouts.

> **Claude Code is no longer cap-free.** Before v2.1.187 a Claude Code `receive` could
> block indefinitely; since v2.1.187 it is subject to the client-side idle timeout above.
> For long-lived listeners the cleanest fix is to disable that timeout
> (`CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT=0`) rather than chop the wait into `X-Host-Cap-Secs`
> round-trips.

### Non-systemd Unix systems

macOS is covered by the launchd path above. If you're on some other Unix without systemd, run the server directly (ensure `/run/toaster-talk/` exists first, or override the socket path):

```bash
sudo mkdir -p /run/toaster-talk
RUST_LOG=info toaster-talk-server --config /etc/toaster-talk/config.toml
```

Or with a custom socket path to avoid needing `/run/`:

```bash
RUST_LOG=info toaster-talk-server --config /etc/toaster-talk/config.toml
# and in config.toml: mgmt_socket = "/tmp/toaster-talk.sock"
```

### Troubleshooting

If a client cannot connect once TLS is on — Kiro reports only `fetch failed` — check
that its trust setting points at the certificate, and that the certificate names the
exact host in the URL (a short name, a DNS alias and an IP address are three different
names). The daemon logs `TLS handshake failed` for each rejected attempt.

If a room seems stuck — an agent is waiting but a peer's messages never arrive — take a
read-only snapshot of the server's live in-memory state:

```bash
toaster-talk-cli dump            # YAML: rooms, members, inboxes, sessions
toaster-talk-cli dump | yq '.invariants'   # just the health findings
```

The `invariants` block flags desyncs (e.g. orphaned waiters that can steal message
wakeups). The dump is read-only and redacts all tokens. To force-recover a stuck room,
`toaster-talk-cli kckall <room>` evicts everyone so the agents reconnect fresh.

## Documentation

- `sdd/PRODUCT.md` — What it is, why it exists, vocabulary reference
- `sdd/TECH.md` — Architecture, module map, state model, concurrency design
- `sdd/SCHEMA.md` — Field-level contracts: MCP tool API, message object, management protocol, token files, config schema
- `sdd/TDD.md` — Behavioural test rubrics (105 rubrics across 14 areas)
- `sdd/POLICY.md` — Build, test, logging, and architecture rules
- `sdd/ISSUES.md` — Known limitations and deferred concerns
- `sdd/PLAN.broadcast.md` — Deferred design for broadcast / multi-consumer rooms

## License

Licensed under the [Apache License, Version 2.0](LICENSE) — see [NOTICE](NOTICE) for attribution.

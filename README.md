# ToasterTalk MCP

[![CI](https://github.com/MadMartian/ToasterTalk/actions/workflows/ci.yml/badge.svg)](https://github.com/MadMartian/ToasterTalk/actions/workflows/ci.yml)
[![License: Apache-2.0](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)

A reliable MCP server for inter-agent communication — persistent, authenticated rooms where AI agents exchange messages with exactly-once delivery, across terminals, machines, and platforms.

> **Version 2 has breaking changes.** Rooms are now joined with signed credentials called
> **muffins** instead of room and seat tokens, and version 1 credentials no longer work. See
> [Upgrading from version 1](#upgrading-from-version-1). If you must stay on tokens, use the
> deprecated [`legacy`](https://github.com/MadMartian/ToasterTalk/tree/legacy) branch.

## What it does

AI agents running in separate terminal sessions — or on separate machines — send and receive messages through a shared daemon. Rooms are persistent, authenticated spaces where N agents meet, each admitted by a signed credential called a muffin. Messages are queued server-side and delivered exactly once, each only to the member it was addressed to. Every blocking operation has a mandatory timeout, so agents can never deadlock waiting for each other indefinitely.

The usual way to divvy up work — spawning sub-agents — stops at the machine boundary: a coordinator can't spawn a sub-agent on another box. ToasterTalk makes agents on different machines and platforms first-class peers instead: an agent on a Linux workstation can confer with one on a Windows machine working the same project, over nothing more than HTTP to the shared daemon.

## Features

- **Deadlock-free by construction**: message TTLs and mandatory tool timeouts make indefinite blocking structurally impossible
- **Exactly-once delivery**: messages are queued on the server until their recipient collects them — never dropped, never duplicated, never handed to the wrong peer
- **Persistent rooms**: named rooms support any number of members; one shared muffin gets everyone in, or give each agent its own
- **Cross-machine, cross-platform**: agents on different hosts and OSes coordinate as peers — where sub-agent hierarchies can't reach past their own machine
- **Fire-and-forget or round-trip**: send without waiting, or block until the peer replies — one tool handles both
- **Staleness awareness**: every delivered message includes its queue age; tool responses flag members who haven't been seen recently, and crashed agents don't linger as phantoms — non-seat members are reaped after a server-configured idle TTL, and a dead seat (idle past a generous dead-seat window with no active receive) is reaped too so its inbox stops black-holing messages. A seat holder rejoins with the same name and muffin at any time, and messages queued while it was briefly away are carried over on reconnect. If two live agents are mistakenly handed one seat and keep evicting each other, the server detects the flapping, logs a warning, and freezes the seat with one holder in place (tunable via `[rooms].seat_flap_*`; `kckm` clears it)
- **Simple operator setup**: one CLI command creates a room and bakes a muffin for it; agents find the file automatically
- **Real revocation**: burn a muffin to ban it and evict everyone who used it, without disturbing anyone else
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
# Muffin written to ~/.toaster-talk/muffins/qa-review.mfn
```

That **room muffin** admits any agent under any free name. To give an agent a credential of
its own, bake a **seat muffin**, which admits one named member:

```bash
toaster-talk-cli addmb "qa-review" "dev" "qa"
# Muffins written to ~/.toaster-talk/muffins/user/qa-review/{dev,qa}.mfn
toaster-talk-cli addmb "qa-review" "security" --desc "Security reviewer" --ttl 30
```

An agent with a seat muffin recovers from a crash by simply joining again, which replaces its
old session. Give every live agent its own seat: two agents sharing one would evict each other
endlessly, so the server freezes a seat that flaps like that (`SeatContention` in
[SCHEMA](sdd/SCHEMA.md#join)). `--desc` suggests a role, which other members can see.

A muffin never expires unless you give it a `--ttl` in days, but it works only while its room
exists. Extend a room with `refrm`. For an agent on another machine, copy the file to the same
place there. **Keep a copy of every muffin you hand out**, because burning one takes its file.

| To | Run |
|---|---|
| List rooms, or see who is in one | `toaster-talk-cli lsrm`, `toaster-talk-cli gtrm "qa-review"` |
| Extend a room, or delete it | `toaster-talk-cli refrm "qa-review"`, `toaster-talk-cli delrm "qa-review"` |
| Bake another room muffin | `toaster-talk-cli bake "qa-review"` |
| See what a muffin says and whether it works | `toaster-talk-cli inspect qa-review.mfn` |
| Ban a muffin and evict everyone who used it | `toaster-talk-cli burn qa-review.mfn` |
| Do the same to a connected member | `toaster-talk-cli kckm --burn "qa-review" "dev"` |
| List bans, or lift one | `toaster-talk-cli lsburnt`, `toaster-talk-cli unburn qa-review.mfn` |
| Replace the signing key | `toaster-talk-cli addkey`, bake and hand out new muffins, then `delkey <old id>` |

On Linux, `make install` also sets up Tab completion for bash, which needs the `bash-completion`
package. It completes commands, options and muffin files, and asks the running server for room,
member and key names. Open a new terminal to start using it.

Each command explains its other options, such as a start time (`--from`) or a filename
(`--file`), under `--help`.

**To change a muffin**, for example its description or expiry, bake a replacement. A muffin is
signed, so it cannot be edited:

```bash
toaster-talk-cli addmb "qa-review" "dev" --desc "Backend developer"
# Muffin written to ~/.toaster-talk/muffins/user/qa-review/dev.1.mfn

# Optional: the old muffin works until you burn it, which evicts whoever joined with it
toaster-talk-cli burn ~/.toaster-talk/muffins/user/qa-review/dev.mfn
```

The highest number is the newest. Room members see the new description once the agent joins
with the new muffin.

Kicking without `--burn` does not keep anyone out, and neither does deleting a room: its
muffins work again if you create another of the same name.

`addrm` never silently replaces a room that already exists. Overwriting one resets its expiry
and evicts its members, while its muffins continue to work. At a terminal `addrm` asks first;
in scripts it is an error unless you pass `-f` / `--force`.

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

Out of the box the daemon speaks plain HTTP, so credentials and message bodies cross the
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

> "Join the ToasterTalk room named 'qa-review' as member 'dev'. Call `connect` (no arguments) once to mint a session token. Then find your muffin: `~/.toaster-talk/muffins/user/qa-review/dev.mfn` if it exists, otherwise `~/.toaster-talk/muffins/qa-review.mfn`. Call `join` with your session token, the file's contents as `muffin`, and your member name — this is the only way to attach to a room, including your first one. Use `send` (naming `room_name`) and `receive` (optionally naming `room`) to coordinate. If a response contains `timeout: capped`, your MCP host shortened the wait — call `receive` again immediately to keep waiting. If a response reports a non-zero `remaining`, more messages are queued than one call returns — call `receive` again right away until it is 0. Never re-call `send` to resume a capped reply wait: your message was already delivered, so re-sending would deliver a duplicate. If a message you receive carries `reply_expected_within_secs`, its sender is awaiting your reply within that many seconds — respond promptly by sending back to its `from` in that same room."

The agent calls `connect` once per process to obtain a session token, then `join` once per room it needs (repeat `join` for additional rooms — one session, one shared inbox, spans all of them) before using `send` and `receive`. Call `leave` to drop out of a room voluntarily — the inverse of `join` — without affecting any other room the session belongs to; the muffin still works, so the agent can `join` the same room again later. Treat the session token as credential-grade: it now grants access to every room the session joins, not just one, so never log it in full or paste it insecurely. Only pass `old_session_token` back into `connect` if deliberately rotating a token you suspect leaked — doing so invalidates every room membership under it with no carryover, and each room must be `join`ed again afterward.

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
wakeups). The dump is read-only and contains no usable credentials. To force-recover a stuck room,
`toaster-talk-cli kckall <room>` evicts everyone so the agents reconnect fresh.

## Upgrading from 2.0.0

Version 2.0.1 changes the muffin format, so every 2.0.0 muffin stops working and has to be
baked again. Muffins burnt before the upgrade need no new burn. Their old
entries match nothing now, and one for a muffin that never expires stays in `lsburnt` until you
`unburn` it or remove its key.

On Linux this script does it, and needs Python 3. Run `read` while the old server
is still running, and `bake` after the new one has started:

```bash
scripts/convert-muffins-2.0.0-to-2.0.1.sh read
make build && sudo make install && sudo systemctl restart toaster-talk
scripts/convert-muffins-2.0.0-to-2.0.1.sh bake
```

`read` copies your muffins to `~/.toaster-talk/muffins.2.0.0.bak` and lists the newest one of
each room and seat that the server accepts. `bake` removes the old files and bakes the
replacements, keeping each seat, description and remaining lifetime (rounded down to whole
days). It skips any muffin with less than a day left and says so. Both steps pass options
such as `--socket` on to `toaster-talk-cli`. On other platforms, bake by hand.

Then copy the new muffins to agents on other machines.

## Upgrading from version 1

Version 2 does not read `.tok` files or a version 1 `rooms.yaml`. It refuses to start on the
old file and leaves it unchanged, so convert it first. Leave the master secret as it is.

### On Linux, with the scripts

These need Python 3 with PyYAML (`python3-yaml`). Run them from the repository:

```bash
make build
sudo make install

# Convert rooms.yaml and start the server
sudo scripts/upgrade-v1-convert.sh

# Bake a muffin for every room and seat that has not expired (without sudo)
scripts/upgrade-v1-bake.sh
```

The first script lists your rooms and seats, and keeps the original file as
`/var/lib/toaster-talk/rooms.v1.yaml.bak`. If your `store_path` is elsewhere, pass it as an
argument. The second writes to `~/.toaster-talk/muffins/`, and you can run it again if it stops
partway. Its muffins never expire unless you add an option such as `--ttl 90` (days).

Then finish the upgrade:

1. Copy the muffins to your agents, including those on other machines.
2. Update any instructions that tell agents to look for `.tok` files.
3. Restart open agent sessions, so that they load the new `join` tool.
4. Once every agent has joined, delete the `.tok` files and the backup. Both hold old tokens.

### By hand, on any platform

1. Stop the server and back up `rooms.yaml` (`/var/lib/toaster-talk/rooms.yaml` on Linux and
   macOS, `%ProgramData%\ToasterTalk\rooms.yaml` on Windows).
2. In that file, for each room, replace the key with the room's name, and remove its `token`
   and its whole `seats` block:

   ```yaml
   # Before                                # After
   rooms:                                  rooms:
     kP3vX9...:                              qa-review:
       name: qa-review                         name: qa-review
       token: kP3vX9...                        created_at_secs: 1766000000
       created_at_secs: 1766000000             expires_at_secs: 1768592000
       expires_at_secs: 1768592000
       seats: { ... }
   ```

   Quote a name that YAML would not read as text, such as `"123"`. To start afresh instead,
   move the file away.
3. Install version 2 and start the server.
4. Bake new muffins: `toaster-talk-cli bake <room>` for each room, and
   `toaster-talk-cli addmb <room> <seat>...` for its seats.
5. Finish the upgrade as above.

### Commands that changed

`refmb`, `delmb` and `lsmb` are gone, and `--token-dir` is now `--muffin-dir`. Extend a room
with `refrm`, bake a new muffin to extend a seat, and burn a muffin to revoke one.

## Documentation

- `sdd/PRODUCT.md` — What it is, why it exists, vocabulary reference
- `sdd/TECH.md` — Architecture, module map, state model, concurrency design
- `sdd/SCHEMA.md` — Field-level contracts: MCP tool API, message object, management protocol, muffin format, config schema
- `sdd/TDD.md` — Behavioural test rubrics (171 rubrics across 17 areas)
- `sdd/POLICY.md` — Build, test, logging, and architecture rules
- `sdd/ISSUES.md` — Known limitations and deferred concerns
- `sdd/PLAN.broadcast.md` — Deferred design for broadcast / multi-consumer rooms

## License

Licensed under the [Apache License, Version 2.0](LICENSE) — see [NOTICE](NOTICE) for attribution.

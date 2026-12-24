# AGENTS.md

ToasterTalk MCP: a shared daemon MCP server that provides authenticated, exactly-once inter-agent message passing via persistent named rooms.

## Documentation

This project uses Spec-Driven Development (SDD). Project documentation lives in the `sdd/` directory.

### If you are exploring this project

Read these files first:
- [`sdd/PRODUCT.md`](sdd/PRODUCT.md) — What this project is, why it exists, and the full vocabulary reference
- [`sdd/TDD.md`](sdd/TDD.md) — Behavioural contract (171 rubrics across 17 functional areas). Read the table of contents first (~15 lines), then the sections relevant to your task.

### If you are contributing to this project — or building, running, or testing it

Read all of the above, plus:
- [`sdd/POLICY.md`](sdd/POLICY.md) — Development rules, build pipeline, logging requirements, and hard architectural constraints. You must follow these.
- [`sdd/TECH.md`](sdd/TECH.md) — Architecture diagram, module responsibilities, state model, concurrency design. The map, not the field reference.
- [`sdd/SCHEMA.md`](sdd/SCHEMA.md) — Field-level contracts: the MCP tool API, the delivered-message object, the CLI↔server management protocol, the muffin and muffin file formats, and the configuration schema. Read before constructing or changing anything that crosses one of those boundaries.
- [`sdd/ANTI-PATTERNS.md`](sdd/ANTI-PATTERNS.md) — Lessons from non-obvious bugs. Read the table of contents (~10 lines) first, then load any entries relevant to your task.
- [`toaster-talk-server/tests/MANUAL-TEST.md`](toaster-talk-server/tests/MANUAL-TEST.md) — Manual multi-agent integration suite (real transport, disconnect/reconnect, concurrency) that `cargo test` cannot express. Run it after any change touching session lifecycle, the inbox/receive slot, send-with-reply, the transport, the TTL sweep, or anything that evicts members, such as burning a muffin or removing a key (see [POLICY.md](sdd/POLICY.md)).

## Important: the two-step connect → join flow

`connect` is a pure identity mint — it takes at most one optional input (`old_session_token`) and never sees a muffin or member name. It never creates a room membership, not even your first one. Call it once per agent process to obtain a `session_token`.

Every room membership — including your very first room — is created by calling `join` with that `session_token` plus a `muffin`: a signed credential, passed as the exact contents of its file. There are two kinds, under `~/.toaster-talk/muffins/`:
- **Seat muffin** (`user/<room>/<seat>.mfn`) — admits you as the one member it names, superseding any session that currently holds the seat. `member_name` is optional and, if given, must match the seat. Prefer it when you have one.
- **Room muffin** (`<room>.mfn`) — admits any unused name, so `member_name` is required.

Reissued muffins are numbered (`<seat>.1.mfn`); the highest number is the newest. Filenames are simplified, so check the exact `room` and `member_name` that `join` returns. A `description` in the response is a role the operator suggests and does not bind you; pass your own optional `description` to have `members` show that instead.

To join additional rooms later, call `join` again, once per room; one session, one shared inbox, spans all of them. `send` now requires `room_name` (which room to send in) and `receive`'s optional `room` field lets you drain one room specifically or, omitted, messages from every room you've joined. Each `receive` returns at most a server-configured batch (`max_receive_batch`, default 16), oldest first; a non-zero `remaining` field in the response means more is still queued — call `receive` again (it returns immediately, without waiting) until `remaining` is 0. Nothing past the batch is lost or reordered. A send-with-reply's reply drain is capped the same way and reports `remaining` too.

`join` never silently mints a session: a missing or invalid `session_token` is a hard error, not an implicit `connect`. `MemberNameTaken` (room-muffin collision with a different session) is a **fatal, non-retryable error** — do not append a suffix or invent a new name, and do not retry `join` with a different name; surface it to the operator instead. Joining a room your own session already belongs to is also rejected (not a silent no-op) — do not re-`join` a room you already hold. A muffin refused as burnt, expired or not authentic will not start working on a retry: ask the operator for a new one.

`leave` is the inverse of `join`: it removes only your membership in the named room, leaving your session's other room memberships (and shared inbox) completely unaffected. If it was your last remaining room, your whole session is torn down and you must `connect` + `join` fresh to use ToasterTalk again. `leave` never burns a muffin — you can `join` the same room again later with the same one.

**`old_session_token` no longer carries over room state.** Only pass it to `connect` if you are deliberately rotating a still-live session token (e.g. you suspect it leaked). Doing so invalidates that session — and *every* room membership under it — immediately, with no room or message carryover whatsoever. Recovering access afterward always means calling `join` again for each room, using the muffin you still hold. Do not use `old_session_token` as a way to "reconnect" to a room after an ordinary disconnect — if your session token is still valid, you don't need to do anything special; if it isn't (evicted, or the server restarted), just `connect` fresh (omit `old_session_token`) and `join` each room you need.

Because `session_token` now grants access to every room your session belongs to (not just one), treat it as credential-grade for as long as it lives: never log it in full, never paste it insecurely. The same goes for a muffin.

### Additional documents (read when relevant)

- [`sdd/ISSUES.md`](sdd/ISSUES.md) — Known unresolved issues (3 open). Read the table of contents first, then only the entries bearing on your task; consult it when investigating unexpected behaviour or before touching transport, auth, or receive.
- [`sdd/PLAN.muffins.md`](sdd/PLAN.muffins.md) — Implemented design for muffins, awaiting retirement. Read for the reasoning behind signing, key rotation and burning.
- [`sdd/PLAN.tls-client-auth.md`](sdd/PLAN.tls-client-auth.md) — Deferred design for client certificate authentication. Read before changing how agents authenticate over TLS.
- [`sdd/PLAN.broadcast.md`](sdd/PLAN.broadcast.md) — Deferred design for broadcast and multi-consumer rooms. Read before adding any fanout or multi-recipient capability.
- [`sdd/PLAN.harness-plugins.md`](sdd/PLAN.harness-plugins.md) — Draft design for per-harness plugins that keep agents listening between turns. Read before adding hooks, plugins, or anything meant to wake or re-arm an idle agent.

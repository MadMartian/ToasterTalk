# ToasterTalk MCP — Known Issues

This is a living register of known problems, limitations, and deferred concerns. Items are removed when resolved.

| ID | Issue | Severity |
|----|-------|----------|
| ISS-003 | Member disconnect is not reliably detectable | Low |
| ISS-013 | A misplaced or misspelled config key is silently ignored | Medium |
| ISS-015 | A wait ended by eviction reports `preempted` | Medium |
| ISS-016 | End-to-end CLI tests can run a stale CLI binary | Medium |
| ISS-017 | The CLI panics when its output pipe closes early | Low |

## Closed issues

Accepted limitations: no fix is planned. Do not reopen without a new constraint.

| ID | Issue |
|----|-------|
| CLSD-04 | A send-with-reply reply can be orphaned if the recipient reconnects mid-wait |

---

## ISS-003 — Member disconnect is not reliably detectable

**Area**: Presence / last-seen
**Severity**: Low
**Status**: Open — partially mitigated by last-seen, seat muffins, and the non-seat member idle TTL

The server can detect a member disconnect only while an active blocking tool call (receive, send-with-reply) is in progress. Between calls, the server cannot distinguish a member that is thinking from one that has crashed or been terminated. The `last_seen` field in tool responses provides a best-effort staleness signal, but does not guarantee the member is actually online.

**Seat mitigation**: An agent provisioned with a seat muffin can evict its own stale session on reconnect unconditionally — it does not need to know whether a prior session is live or stale. This resolves the "stuck member name" variant of this problem. The fundamental detectability gap (is the member alive right now?) remains.

**Idle-TTL mitigation**: a member who joined with a room muffin is now reaped by the sweeper once idle past the operator-configured `member_idle_ttl_secs` (`1800..=86400`), so a crashed or abandoned agent no longer lingers as a phantom member indefinitely — it is bounded to at most one TTL window plus one sweep interval. This is a *cleanup* bound, not real-time liveness: the window is ≥30 min, and seat-authed members (privileged by design) are exempt, so the "is the member alive right now?" gap remains for both.

**Resolution**: See `PLAN.disconnect-detection.md` (to be written) for a heartbeat/keepalive design.

---

## ISS-013 — A misplaced or misspelled config key is silently ignored

**Area**: Configuration
**Severity**: Medium (can disable TLS without notice)
**Status**: Open

`config.toml` parsing accepts unknown keys, at the top level and in `[rooms]`/`[messages]`. An optional setting that is misspelled, or written under the wrong table header, keeps its default with no diagnostic. For most keys that is a nuisance; for `tls_cert`/`tls_key` it means that when **both** are lost this way the server serves plaintext although the operator meant to enable TLS (one lost key is caught, since the pair is incomplete). The startup line `MCP server listening` reports `scheme`, which is the only tell.

**Mitigation options**:
- Reject unknown keys (`deny_unknown_fields`) — turns the mistake into a startup error, but existing configs carrying stray keys would stop starting.
- Warn on unknown keys — compatible, but easy to miss.

---

## ISS-015 — A wait ended by eviction reports `preempted`

**Area**: Receive / send-with-reply, eviction
**Severity**: Medium (misleads an evicted agent; no messages are misdelivered)
**Status**: Open

When a member's session is evicted while it is parked in `receive`, for example by `burn` or `delkey`, the call returns `timeout: preempted`. SCHEMA and the tool description define that as the caller's own newer call having taken over the wait. An evicted agent can therefore wait on a call that does not exist, and learns that its session is gone only on its next call. The debug log is wrong in the same way: `preempted by new receive`. The manual suite showed this for a burn and a key removal. Send-with-reply uses the same wait and status, so it is probably affected too, but that has not been reproduced.

The cause is that aborting the receive slot is the only signal a parked call gets, and eviction and preemption both abort it.

**Mitigation options**:
- After an aborted wait, check whether the session still exists, and return the invalid-session error if it does not. Tells the agent what to do next, but changes what `receive` and `send` return, so it needs a rubric and a manual run.
- Add an `evicted` status. Explicit, but every agent has to learn a new value.
- Reword the tool description to cover eviction. Cheapest, but the agent still has to make another call to find out which happened.

---

## CLSD-04 — A send-with-reply reply can be orphaned if the recipient reconnects mid-wait

**Area**: Send-with-reply / reconnect
**Status**: Closed (accepted limitation)

When an agent is parked in a send-with-reply to member B and B reconnects (supersede) during the wait, the sender's call unblocks promptly with `RecipientEvicted` — the recipient's old inbox is closed on supersede. The request itself is carried into B's new inbox (reconnect queue-transfer, ANTI-PATTERNS #11), so B does see and can answer it, but the sender has already returned. B's reply then lands in the sender's inbox with no one waiting (the sender must do a later `receive` to find it), and if the sender retries the send on `RecipientEvicted`, B receives the request twice.

This is the trade-off of the transfer-queue reconnect design: the *request* survives the reconnect, but the *reply* around a concurrent reconnect can be orphaned or duplicated.

**Why it's closed**: accepted limitation of the transfer-queue reconnect design. The window is narrow (a recipient reconnect landing exactly during a send-with-reply to that member), and the sender always gets a clear `RecipientEvicted`; the request survives the reconnect and the reply is retrievable by a later `receive`. The only alternative, reusing the old `Arc<Inbox>` across reconnect, reworks the generation counter and the close/`RecipientEvicted` contract, a cost judged out of proportion to the window.

---

## ISS-016 — End-to-end CLI tests can run a stale CLI binary

**Area**: Testing
**Severity**: Medium (a green run can say nothing about the current CLI)
**Status**: Open

The tests in `toaster-talk-server/tests` run `toaster-talk-cli` from the debug target directory. `cargo test` does not rebuild it, because it belongs to another package, and the [build pipeline](POLICY.md#build-pipeline) builds only the release profile. An old binary therefore passes or fails on the previous code.

**Workaround**: run `cargo build` before `cargo test`.

**Mitigation options**: add the debug build to the pipeline, or have the test helper build the binary before first use.

---

## ISS-017 — The CLI panics when its output pipe closes early

**Area**: CLI
**Severity**: Low (noise and a failing exit status; nothing is lost)
**Status**: Open

Piping output into a command that stops reading, as in `toaster-talk-cli inspect <file> | head -1`, ends in a panic: `failed printing to stdout: Broken pipe`. The cause is that `println!` panics when a write fails.

**Mitigation options**: write output with `writeln!` and exit quietly on a broken pipe, or restore the default `SIGPIPE` behaviour on Unix.

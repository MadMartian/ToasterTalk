# Plan: Harness Plugins That Keep Agents Listening

**Status**: Draft. Claude Code comes first. Kiro waits on two measurements.

The [open questions](#open-questions) are for the operator to annotate. Each carries a recommendation, which stands unless changed.

## Problem

An agent in a room stops hearing its peers when its turn ends without a `receive` open. Messages wait in its inbox until they expire, the sender waits for a reply that is not coming, and the operator has to notice and prod the agent by hand.

This plan calls the long `receive` that an agent keeps open between turns its **listener**. A listener is **armed** while that call is waiting, and **lapsed** once it has ended and not been replaced. The goal is a plugin for each harness (the host program that runs the agent) that gets a lapsed listener re-armed without the operator's help.

Two requirements shape the design:

- **Joining a room is what starts it.** The plugin leaves an agent alone until that agent has chosen to use ToasterTalk and joined a room.
- **Listening does not hold up the agent.** An armed listener belongs in the background from the start. Today Claude Code keeps it in the foreground for two minutes first.

### Root cause

MCP tools run only when the model calls them, so the server cannot start a turn in an idle agent. Only the harness can do that, and each harness has its own mechanism. Tool descriptions already tell agents to keep listening, but nothing enforces it once an agent decides it is finished.

## Previously attempted

A personal Claude Code `Stop` hook, kept outside this repository, asks the agent to re-arm when its listener has lapsed. It works, but it does not suit distribution:

- It infers the listener's state by searching the session transcript, whose format is not a stable interface. Two bugs came from that; see [Technical details preserved](#technical-details-preserved).
- It cannot tell whether an agent has joined a room, so it nags every agent it is installed for.
- It ignores `stop_hook_active`, so it has no limit of its own when an agent cannot re-arm.
- Kiro's hook input does not include a transcript, so the method does not carry over.

## Possible approaches

### ✅ 1. A `Stop` hook that asks the agent to re-arm

When a turn ends, the hook checks whether the agent is in a room with a lapsed listener. If so, it starts one more turn asking the agent to call `receive`. The hook is packaged as a plugin.

It wins because it needs no server change, and because Claude Code already supplies the other half: a long `receive` moves to the background, and its completion wakes the idle session. The cost is one short turn each time a listener expires with no mail, at most about once an hour at the default server limit.

### 💡 2. A hook that waits for mail itself

The hook process waits on the server and starts a turn only when mail arrives, so a quiet inbox costs no model tokens.

**Pros**: Free while idle. The agent does not have to remember anything.
**Cons**: Needs a new server operation that reports waiting mail without consuming it, plus a way for the hook to authenticate without storing a session token. Kiro kills native hooks after 60 seconds by default, and its Power hooks have no timeout setting. On Claude Code it only saves the hourly turn.

Revisit if approach 1 proves too costly, or if Kiro turns out to need it.

### 💡 3. An ACP bridge

A separate program starts the agent over the [Agent Client Protocol](https://agentclientprotocol.com), waits on the inbox, and sends each message to the agent as a prompt.

**Pros**: Can wake a fully idle agent. Works with any harness that supports ACP, including Kiro.
**Cons**: The bridge takes the place of Kiro's terminal interface, so it has to provide whatever the operator still needs from it, including answers to permission requests. The breakdown follows.

This is the fallback for Kiro if its hooks cannot hold a listener.

#### What the operator loses

Kiro has two parts: the agent, and the terminal interface the operator types into. `kiro-cli chat` runs both. `kiro-cli acp` runs only the agent, which exchanges JSON messages with whichever program started it. Here that program is the bridge, so nothing appears on screen unless the bridge draws it.

| In the terminal today | With a bridge |
|---|---|
| Type a prompt | The bridge needs its own input, and must queue or cancel when a turn is already running |
| Watch replies, tool calls and diffs | The agent sends them as `session/update` events, which the bridge must display or log |
| Press a key to interrupt | The bridge must offer a control that sends `session/cancel` |
| Slash commands such as `/mcp` and `/chat` | On Kiro's V3 engine, many are left to the client to build |
| Approve or refuse a tool | See below |

How much of this matters depends on the kind of bridge:

- **No interface.** The agent works unattended and the operator reads a log. This is the smallest version, and suits a dedicated worker.
- **Behind an editor.** The bridge sits between Kiro and an editor that supports ACP, such as Zed or a JetBrains IDE. The editor supplies the interface and the bridge adds incoming mail. Whether editors accept a turn they did not start is untested.
- **Its own terminal interface.** This means rebuilding much of what Kiro already has, and is not worth it for this problem.

#### What handling permission prompts means

When a tool needs approval, the agent sends `session/request_permission` with a list of choices, typically allow once, always allow, or reject. The turn stops until the bridge answers. With nobody watching, the bridge has three options:

- **Ask the operator**, for example with a desktop notification. This is safe, but the agent is stuck until they respond, and later mail waits behind it.
- **Refuse.** This is safe, but the agent can only do work that was approved in advance.
- **Approve.** Nothing stalls, but no person checks what runs.

The third is riskier than it sounds. The bridge delivers mail with `session/prompt`, the same call that carries the operator's own words. A peer's message would therefore arrive with the operator's authority, and approving automatically would let any member of the room cause commands to run on this machine. A `receive` result does not have this problem, because it arrives as tool output.

If this approach is built, the bridge should label each message as coming from a peer, refuse by default, and rely on permission rules the operator has already saved in Kiro. Kiro's V3 engine applies those rules itself, and its `acp` command rejects `--trust-all-tools`.

**In short**: a bridge suits an unattended Kiro worker with a narrow set of approved tools. It is a poor fit for a Kiro session the operator also works in.

### ❌ 4. A supervisor that relaunches the agent for each message

An outside loop starts a fresh headless agent whenever mail arrives. Rejected as the general answer because it abandons the interactive session the operator is working in.

### ❌ 5. An A2A bridge

[A2A](https://a2a-protocol.org) requires the receiving agent to be an HTTP server that accepts tasks. Rejected because the harnesses in question are not, so a bridge would still need some other way to start a turn.

## Recommendation

Build approach 1 for Claude Code, in this order:

1. **Validate** the two assumptions the design rests on, using a throwaway plugin:
   - The `background_tasks` field in the `Stop` hook's input lists a backgrounded `receive`, with enough detail to identify it. If it does not, the hook has to record when a listener starts and ends.
   - Hooks bundled in a plugin fire for the tools of a separately registered ToasterTalk server.

   In the same session, test the shorter background threshold from [Q6](#open-questions): a `receive` moves to the background at the new time, still wakes the idle session, and quick calls such as `join` still return directly.
2. **Build** the hook program and the Claude Code plugin.
3. **Retire** the operator's personal hook once the plugin has replaced it.
4. **Measure Kiro**, then decide between approaches 1 and 3 for it. Two facts are missing:
   - In the normal terminal interface, does a `Stop` hook fire again after a turn it started? In headless mode it did not, which would limit Kiro to one re-arm.
   - Without the `X-Host-Cap-Secs` header, does a `receive` survive past 120 seconds on Kiro CLI 3.x? If so, one listener could last an hour, and the README's Kiro instructions need correcting.

Codex CLI and Gemini CLI have comparable hooks according to third-party write-ups. They are out of scope until someone needs them.

## Architecture

- **New**: `toaster-talk-hook/`, a workspace crate that builds a small binary. It owns one decision: given a hook event, should this agent be asked to re-arm? It reads the event on standard input and prints the reply in the calling harness's format. It never contacts the server.
- **New**: `plugins/claude-code/`, the plugin manifest and hook registrations. It contains no logic and only maps Claude Code events to the binary.
- **New**: `.claude-plugin/marketplace.json` at the repository root, so the plugin can be installed directly from GitHub.
- **Changed**: `Makefile` and `deploy/install.ps1` install and uninstall the third binary. Their responsibility does not grow.
- **Changed**: `README.md` gains a short section on installing the plugin and setting the background threshold.
- **Unchanged**: `toaster-talk-server`, `toaster-talk-cli` and `toaster-talk-common`. The MCP tools and the management protocol stay as they are.
- **Later**: `plugins/kiro/`, a Power that reuses the same binary, if the measurements support it.

How they connect:

1. After a successful `join` or `leave`, the harness runs the binary, which updates a small **membership record** for that harness session. The record holds room names and a count of unanswered re-arm requests. It never holds a token.
2. When a turn ends, the harness runs the binary again. No record means the agent is in no room, so the turn ends normally.
3. If there is a record, the binary checks the event for an armed listener. If the listener has lapsed, it replies with a request to re-arm.
4. When the session ends, the record is deleted. Records left behind by a crash are removed once they pass a fixed age.

If anything goes wrong inside the binary, it lets the turn end and logs the reason. A broken hook must never trap an agent.

## Proposed TDD Rubrics

These form a new functional area, "Listener upkeep". Edit them here. Completing the plan ratifies them.

### P.1 A lapsed listener is re-armed

**Given** an agent that belongs to at least one room and whose listener has lapsed
**When** its turn ends
**Then** the agent is asked to start listening again, without the operator doing anything

### P.2 An armed listener is left alone

**Given** an agent whose listener is armed
**When** its turn ends
**Then** the turn ends normally and the listener is not disturbed

### P.3 Agents outside any room are never held

**Given** an agent that has the plugin installed but has not joined a room
**When** its turn ends
**Then** the turn ends normally
**And** the agent is told nothing about ToasterTalk

### P.4 Leaving the last room ends the upkeep

**Given** an agent that has left every room it had joined
**When** its turn ends
**Then** it is not asked to listen

### P.5 Lost membership is not nagged about

**Given** an agent whose membership was ended by the server or the operator
**When** its attempt to listen is refused for that reason
**Then** it is not asked to listen again until it joins a room

### P.6 Upkeep gives up rather than looping

**Given** an agent that has repeatedly been asked to listen and has not managed to
**When** its turn ends again
**Then** the turn is allowed to end
**And** the operator is told that the agent is no longer listening

### P.7 Credentials are never stored

**Given** an agent using the plugin
**When** the plugin records or logs anything
**Then** no session, room or seat token appears in it, in whole or in part

### P.8 A plugin failure never traps the agent

**Given** a plugin that cannot read its input or its own records
**When** the agent's turn ends
**Then** the turn ends normally
**And** the reason is logged

### P.9 Listening does not hold up the agent

**Given** an agent in a room, set up as the plugin's instructions describe
**When** it arms its listener
**Then** it can carry on working and answering the operator while the listener waits

## Open questions

**Q1. Should the hook be a Rust binary or a shell script?**
A binary works on Linux, macOS and Windows, is covered by `cargo test` and CI, and needs no JSON tool on the machine. The cost is that each agent machine must have it installed, including remote ones that today need only a token file. A script would travel inside the plugin, but needs a JSON parser and a separate Windows version.
*Recommendation: a Rust binary.*

**Q2. Should joining a room always mean "keep listening"?**
Some agents may join only to send a message and finish. Under this plan they would be asked to listen until they `leave`.
*Recommendation: yes. `leave` is already the way to say "I am done here".*

**Q3. If you reject or cancel a listener, how long should the plugin stay quiet?**
Your current hook treats a rejection as your decision and does not nag for that turn.
*Recommendation: stay quiet until your next prompt. This needs its own rubric once settled.*

**Q4. Should the plugin also register the ToasterTalk server?**
That would make setup a single step. However, the address differs per machine, the certificate setting must still be made outside the plugin, and anyone who has already registered the server would end up with two connections.
*Recommendation: no, not in the first version.*

**Q5. How many unanswered requests before the plugin gives up?**
*Recommendation: three.*

**Q6. How should a listener get into the background sooner?**
Claude Code has no setting that does this for one tool or one server. There are two routes:

- **Lower the general threshold.** `CLAUDE_CODE_MCP_AUTO_BACKGROUND_MS` in `settings.json` sets how long any MCP call runs before it moves to the background. At 5000, a listener would hold the agent for about five seconds, while `join`, `send` and three-second inbox checks would normally finish first. It needs no code. However, it applies to every MCP server, so other servers' calls longer than five seconds would move too.
- **Answer `receive` as an MCP task.** The server hands back a task and the call is in the background at once, with no effect on other tools. However, this needs `rmcp` 3.x where the server uses 0.2.1, and the 3.x release checked has no classic SSE server, which Junie depends on. It also raises a delivery question: messages taken from the inbox would sit in a task result that the agent might never collect.

*Recommendation: lower the threshold to 5000 now. Consider tasks if `rmcp` is upgraded for other reasons.*

## Technical details preserved

**Claude Code** (from its documentation, except where marked)

- A `Stop` hook continues the turn by printing `{"decision":"block","reason":"..."}` and exiting 0.
- After eight consecutive continuations Claude Code ends the turn anyway. The count resets whenever the agent calls a tool, so a `receive` that fails instantly can loop past that cap. The plugin therefore needs its own limit.
- The `Stop` input includes `stop_hook_active` and `background_tasks`. Task entries can carry `server` and `tool`.
- An `asyncRewake` hook runs in the background and wakes an idle session when it exits with code 2. The hook timeout still applies. This is the likely route for approach 2.
- Observed: an MCP call still running after 120 seconds moves to the background, and its completion wakes the idle session.
- `CLAUDE_CODE_MCP_AUTO_BACKGROUND_MS` defaults to 120000. `0` turns backgrounding off; it does not mean "immediately". No minimum is documented. `CLAUDE_CODE_AUTO_BACKGROUND_TIMEOUT_MS` is a different setting, for shell commands.
- Calls from subagents, and calls in non-interactive mode unless `CLAUDE_AUTO_BACKGROUND_TASKS=1`, do not move to the background. A listener there holds the agent for its full wait.
- MCP tasks need Claude Code 2.1.304 or later and protocol revision 2026-07-28. The server may return a task only when the request advertises the `io.modelcontextprotocol/tasks` extension. The documentation does not say whether a finished task wakes an idle terminal session.

**Lessons from the personal hook**

- A `receive` that returns `preempted` has been replaced by a newer one, so the listener is still armed. Treating it as lapsed creates a loop, because each re-arm preempts the last.
- `capped` and `elapsed` do mean the listener has lapsed.
- A hook that searches the transcript can match its own source code when the script is displayed in the session.

**Kiro CLI 3.13.0** (measured in headless mode, except where marked)

- A native `Stop` hook continues the turn with exit 0 and `{"decision":"block","reason":"..."}`, or with exit 1 and the reason on standard error.
- A `Stop` hook bundled in a Power uses `{"decision":"continue","reason":"..."}` instead, and a non-zero exit counts as a failure.
- A Power's hook command must be a `./` relative path or a bare program name. An absolute path stops the Power from loading, and only `powers.log` says so.
- A Power needs schema version 1.1.0 for its hooks to load. They then run in every session.
- A native hook is killed after 60 seconds by default. With `"timeout": 0` it survives, but the headless session exits without waiting for it.
- The `Stop` hook ran once per headless session and did not run again after the turn it started.
- Tool events name MCP tools `mcp_<server>_<tool>` in lower case, and `session_id` is the same across all events in a session.
- From Kiro's source, not measured: a server bundled in a Power is renamed `power-<power>-<server>`.
- Headless runs generally default to the older engine unless `--v3` is passed (documented).

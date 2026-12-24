# Plan: Muffins

**Status**: Implemented, awaiting retirement. Replaces room tokens and seat tokens with signed credentials called muffins. This is a breaking change and becomes ToasterTalk version 2.

No questions remain open.

## Problem

A room token or seat token is an opaque string that means nothing without the server's records. The server therefore has to store every seat and its expiry, and an operator holding a `.tok` file cannot tell when it expires or whether it still works.

Revocation is weak too. Tokens are derived from names alone, so deleting a seat and adding it again produces the identical token, and every leaked copy works once more.

### Root cause

A token is `HMAC(master_secret, names)`. It carries no expiry, no description and nothing unique to the occasion it was issued, so all of that has to live on the server or nowhere.

## Vocabulary

| Term | Definition |
|---|---|
| **Muffin** | A signed binary credential that states which room it opens, optionally for which seat, and optionally until when |
| **Room muffin** | A muffin with no seat name. Admits any member name, as a room token does today |
| **Seat muffin** | A muffin with a seat name. Admits that one member and supersedes the seat's current holder, as a seat token does today |
| **Bake** | Create and sign a muffin |
| **Burn / unburn** | Ban a muffin, or lift the ban. A banned muffin is **burnt** |
| **Fingerprint** | The SHA-256 of a muffin's payload. Identifies a muffin without revealing its signature, so it is safe to print and log |
| **Keyring** | The server's list of keys whose muffins it accepts. Normally one, and two while a key is being rotated |

## Muffin format

The fields run in this order with no padding. Integers are big-endian.

| Field | Bytes | Meaning |
|---|---|---|
| Key identifier | 1 | Which key signed this muffin |
| Baked at | 6 | Unix time in milliseconds. The muffin is not valid before this time |
| Expiration | 6 | Unix time in milliseconds. Zero means it never expires |
| Room name | 1 + n | Length, then UTF-8. Never empty |
| Seat name | 1 + n | Length zero makes this a room muffin |
| Description | 1 + n | Length zero means none. Must be zero on a room muffin |
| Signature | 64 | Ed25519, covering every field above |

- **One length byte is enough.** Room and seat names stop at 40, and one byte allows a 255-byte description.
- **Optional fields use zero**, which avoids a separate flags byte.
- **Parsing is strict.** Names must pass the existing name rules. A description must be UTF-8 with no control characters and no `"`, which the management protocol cannot escape. Missing or surplus bytes are refused.
- **There is no version byte.** The signature covers the text `ToasterTalk muffin v1` and a zero byte ahead of the payload. That text is not stored in the muffin. A later format changes it, so muffins of one version fail verification under another.

On disk and in `join`, a muffin is one line of base64url text. The agent can then read the file and pass its contents on as they are. A seat muffin for room `qa-review` and seat `security`, with no description, comes to 130 characters. A current token is 43.

Muffin files are `muffins/<room>.mfn` and `muffins/user/<room>/<seat>.mfn`, under `~/.toaster-talk/`. The room name is not readable in the file, so agents find a muffin by its path. Filenames are simplified versions of the names, so `join` returns the exact room and seat for the agent to check.

## Design decisions

### ✅ Sign with an Ed25519 key derived from the master secret

Authentication stays independent of TLS, so muffins work the same with TLS on, off or changed, and certificate renewals do not affect them. The private key signs and the server verifies with the matching public key, chosen by the key identifier.

The private key is derived from the master secret, the key identifier and the key's creation time. It is never written to disk.

This makes `ring` a direct dependency. `ring` is the Rust cryptography library that already does the work behind our TLS support, so it is compiled into the server today. We would add one line to `Cargo.toml` and no new code to the build. Its licence is `Apache-2.0 AND ISC`, both permissive and compatible with this project's Apache-2.0.

### ❌ Sign with the TLS private key

This ties authentication to an optional privacy feature. It also gives one private key two jobs, and that is exploitable. In a TLS 1.2 handshake the server signs, with that same private key, a message whose first 32 bytes the client chooses. A client can make those bytes read as a muffin header. The server's public key then verifies the result, because the signature is genuine. I built such a message and it verified; only the rule that a description must be UTF-8 rejected it.

A key that signs nothing but muffins removes the problem.

### ❌ HMAC from the master secret

It gives smaller muffins, but it is not a true signature: only the holder of the secret can verify.

### ✅ Rotate keys through the keyring

The keyring is a file beside the room store that holds each key's identifier, creation time and public key. The newest key signs, and every key listed verifies.

1. `addkey` adds a new key, which signs from then on. Existing muffins still work.
2. The operator bakes and distributes replacements.
3. `delkey` removes the old key, and every remaining muffin it signed stops working. Members who joined with one are evicted, and the CLI lists them.

`addkey` is refused while two keys are present, which keeps rotations short. `lskey` lists the keyring.

A changed master secret yields a different key, so the server adds one at the next start and logs a warning that the old key is still accepted. If the secret leaked, the operator must also run `delkey` on the old key.

### ✅ The server keeps rooms and forgets credentials

A room's record keeps its name, creation time and expiry. Seat records and stored tokens go away. `join` accepts a muffin when all of these hold:

1. It parses, and its signature verifies against a key on the keyring.
2. Its baked-at time has arrived and its expiration has not.
3. A live room has the name it carries.
4. It is not burnt.

As today, expiry is checked on `join` only. A connected member is not evicted because its muffin has since expired.

This has three consequences:

- **Deleting a room does not cancel its muffins.** They are refused while no such room exists, and work again if one of the same name is created. Burning is the way to keep someone out.
- **`lsmb` has nothing to list.** The server cannot say which muffins exist, only which are burnt and who is connected.
- **`refmb` cannot work.** Extending a muffin's own expiration means baking another. `refrm` still extends the room, and each muffin then works until the room's new expiry or its own, whichever comes first. Muffins have no expiration unless the operator gives one.

### ✅ The baked-at time doubles as "not before"

A muffin normally starts at the moment it is baked. The operator may give a later start instead, and the muffin is refused until then.

The time also makes reissued muffins distinct. Without it, a replacement for a burnt muffin with the same names and no expiration would be identical, and so already burnt. The server never gives two muffins that start immediately the same time. For a later start it moves the time forward by a millisecond for as long as the result would be a burnt muffin.

### ✅ Identify burnt muffins by fingerprint

With Ed25519 the signature would also be a reliable identifier. The fingerprint is preferred because the burn list, the logs and `lsburnt` then never hold a complete credential, which matters once a muffin is unburnt.

### ✅ Burns sit beside the rooms, in the same store

Each burn holds the fingerprint, room name, seat name, time burnt and the muffin's own expiration. Burns are separate from room records so that deleting and recreating a room does not lift them.

Sharing one store lets a single lock cover joins, burns and room changes. A burn is dropped once its muffin has expired or its key has left the keyring. A burn on a never-expiring muffin otherwise stays until it is unburnt, which is an exception to the policy that all stored data has a TTL.

### ✅ Burning evicts everyone who used the muffin

Each membership records the fingerprint it joined with, and burning a muffin evicts every member who joined with it. This includes `kckm --burn` on one member of a shared room muffin: the muffin is burnt and all of its users go, without a prompt. The CLI lists who was evicted.

Kick and burn is one step on the server. Joining needs shared access to the store, so holding exclusive access keeps everyone out until it finishes:

1. Take exclusive access to the store.
2. Look up the fingerprint the member joined with.
3. Write the burn to disk. If that fails, stop and report it; nobody has been evicted.
4. Evict every member who joined with that muffin, then release the store.

A burn covers only that muffin. A member who holds another valid one can return with it.

### ❌ Burn a seat by name, without its muffin

The operator is responsible for keeping a copy of every muffin they hand out. If a muffin is lost with no copy and its holder is offline, the remaining remedy is to rotate the key, which replaces every muffin.

### ✅ The description is a suggestion

`join` returns the muffin's description to the agent, and `members` shows a description beside each member's name. The tool descriptions tell agents that it suggests a role and does not bind them. Their context, task or earlier instructions from the operator may call for a different one.

`join` therefore gains an optional `description`, which any member may give, including one using a room muffin. `members` shows the agent's own description when there is one and the muffin's otherwise. The agent's text follows the same rules as a muffin's: at most 255 bytes, with no control characters and no `"`.

### ✅ No backward compatibility

ToasterTalk 2 does not read tokens, `.tok` files or the old `rooms.yaml`. The operator upgrades `rooms.yaml` by hand, following steps in the README, and bakes new muffins.

An old `rooms.yaml` must stop the server from starting, with the file left untouched. This needs care, because by default the parser ignores fields it does not know and would load the old file with tokens in place of room names.

## CLI

| Command | Effect |
|---|---|
| `addrm <room>...` | Creates the room and bakes a room muffin |
| `bake <room>` | Bakes another room muffin for an existing room. `--ttl`, `--from` |
| `addmb <room> <seat>...` | Bakes a seat muffin for each. `--ttl`, `--from`, `--desc` |
| `inspect <file>` | Shows every field and the fingerprint, then asks the server whether it would accept the muffin. Without a server it shows the fields marked *unverified*. Never prints the signature |
| `burn <file>...` | Burns each muffin and evicts its users |
| `kckm --burn <room> <member>...` | Burns the muffin each member joined with and evicts its users |
| `unburn <file>...` or `unburn --id <fingerprint>...` | Lifts a burn |
| `lsburnt [<room>]` | Lists burns |
| `lskey` | Lists the keyring: identifier, creation time and which key signs |
| `addkey` | Starts a rotation |
| `delkey <id>` | Ends one by removing a key and evicting members who joined with its muffins. Refused for the key that signs |

A muffin's `--ttl` is in days, counted from its start. Anything over the existing `max_ttl_days` setting is refused, as it is for rooms. Leaving it out bakes a muffin that never expires.

`refrm`, `delrm`, `lsrm`, `gtrm` and `kckall` keep their names and purpose. `refmb`, `delmb` and `lsmb` are retired. `addrm --force` still resets the room's dates and evicts its members, and existing muffins continue to work.

## Release

- **`legacy` branch**: created once the muffin work has landed on `master` and before anything is pushed, so both are published together. It starts at commit `7fc83fc` (*Add CLI commands to refresh room and seat tokens*), whatever `master` has reached by then.
- **Version**: the workspace goes from 0.1.0 to 2.0.0.
- **README on `master`**: states that this is version 2 with breaking changes, gives the `rooms.yaml` upgrade steps, and points anyone who must stay on tokens to `legacy`.
- **README on `legacy`**: states that the branch is deprecated and points to `master`.
- **POLICY**: gains this procedure.

> **Legacy branch.** `legacy` holds the last token-based version of ToasterTalk and is deprecated. It receives backported patches and minor bug fixes only, never new features. Make a fix on `master` first when the fault exists there, then backport it. A fault found only in `legacy` is fixed there directly. Never merge `legacy` into `master`, or `master` into `legacy`.

## Recommendation

Build muffins as laid out above, in this order. Each step leaves the tests passing, and nothing is pushed until the last is done.

1. Identify rooms by name instead of by room token throughout the server. This is the largest edit.
2. Add the muffin format, the keyring with its commands, and `inspect`.
3. Switch `join`, `addrm` and `addmb` to muffins, add `bake`, and remove tokens.
4. Add burning, unburning and `kckm --burn`.
5. Update the documents and version, then create `legacy` from `7fc83fc`.

## Architecture

**Changed**

- `toaster-talk-common/src/lib.rs`: exposes the new `muffin` module.
- `toaster-talk-server/src/rooms.rs`: `RoomStore` is keyed by room name and loses seats, tokens and token derivation. It refuses unknown fields. **Its responsibility grows** to holding burns and deciding whether a verified muffin is admissible.
- `toaster-talk-server/src/state.rs`: rooms, sessions, queued messages and seat-contention history are keyed by room name. A membership records its muffin's fingerprint, key identifier and description. Gains eviction by fingerprint and by key, through the existing `evict_one`.
- `toaster-talk-server/src/tools/join.rs`: takes one `muffin` parameter in place of `room_token` and `seat_token`. `member_name` is required with a room muffin and optional with a seat muffin, where it must match. Gains the optional `description`. The room and seat branches keep their collision rules.
- `toaster-talk-server/src/tools/` (`send`, `receive`, `leave`, `roster`): room name replaces room token. `roster` also returns descriptions.
- `toaster-talk-server/src/mgmt.rs`: adds the new commands and removes `REFMB`, `DELMB` and `LSMB`. It logs each request in full at debug level, so muffins must be redacted there.
- `toaster-talk-server/src/ttl.rs`: the expired-seat sweep becomes a sweep of burns that no longer matter.
- `toaster-talk-server/src/main.rs`: loads the keyring at startup. The reload must also read the room store while holding exclusive access. Today it reads first and locks second, so a burn landing in between would be lost.
- `toaster-talk-server/src/server.rs`: tool descriptions and server instructions.
- `toaster-talk-cli/src/main.rs`: the new commands and muffin files.
- `toaster-talk-server/tests/MANUAL-TEST.md` and the `make dev-up` setup behind it: move to muffins. POLICY requires this suite for changes to joining and eviction, so it must run before the work lands.

**New**

- `toaster-talk-common/src/muffin.rs`: the format. Converts between text, bytes and fields, enforces the parsing rules and computes the fingerprint. Knows nothing about keys. Shared by the server and `inspect`. It brings `base64` and `sha2`, both already in the workspace, into the common crate.
- `toaster-talk-server/src/keyring.rs`: owns key derivation, the keyring file and rotation. Offers `sign(payload)` and `verify(muffin)`.

**Retired**

- `RoomToken`, `SeatToken`, `MemberSeat` and the `.tok` formats.

**How they connect**: on `join`, `muffin` parses the text and `keyring` verifies it before any store lock is taken. `RoomStore` then judges admissibility under its read guard, held until `AppState` registers the membership, as today. While holding that guard, `join` also confirms that the muffin's key is still on the keyring. `delkey` holds the store exclusively while it removes the key and evicts, so a join already under way cannot slip past it. When baking, `mgmt` checks the room, `keyring` signs, and the CLI writes the file. Locks are always taken store first, then app state.

**Documents**: PRODUCT, SCHEMA, TECH, POLICY, TDD and the README all describe tokens and need revising. So does AGENTS.md, which is the operator's to write. POLICY currently forbids timestamps in tokens, calls seat tokens deterministic and requires a TTL on all data; each needs rewording. [PLAN.tls-client-auth.md](PLAN.tls-client-auth.md) derives a key from the seat token and would need rethinking.

## Proposed TDD Rubrics

These replace the token rubrics in TDD sections 1b, 10 and 12 where they conflict.

### M.1 Room muffin admits a member
- **Given** a live room and a valid room muffin for it
- **When** an agent joins with that muffin and an unused member name
- **Then** it becomes a member under that name

### M.2 Seat muffin admits its seat
- **Given** a live room and a valid seat muffin for it
- **When** an agent joins with that muffin
- **Then** it becomes the member the muffin names, superseding any current holder of the seat

### M.3 Seat muffin refuses another name
- **Given** a valid seat muffin
- **When** an agent joins with it under a different member name
- **Then** the join is refused

### M.4 Tampering is detected
- **Given** a muffin in which any field has been changed since it was baked
- **When** an agent joins with it
- **Then** the join is refused as not authentic

### M.5 Only genuine muffins are accepted
- **Given** anything that is not a muffin baked by this server, or whose signature is invalid
- **When** an agent joins with it
- **Then** the join is refused as not authentic

### M.6 Muffin that has not started
- **Given** a muffin whose baked-at time is still to come
- **When** an agent joins with it
- **Then** the join is refused, stating when the muffin becomes valid

### M.7 Expired muffin
- **Given** a muffin whose expiration has passed
- **When** an agent joins with it
- **Then** the join is refused as expired

### M.8 A muffin needs a live room
- **Given** an otherwise valid muffin whose room has been deleted or has expired
- **When** an agent joins with it
- **Then** the join is refused

### M.9 Recreating a room revives its muffins
- **Given** an otherwise valid muffin whose room was deleted or expired, and a new room of the same name
- **When** an agent joins with it
- **Then** the join succeeds

### M.10 Refreshing a room keeps its muffins useful
- **Given** a live room and a valid muffin for it
- **When** the operator refreshes the room
- **Then** the muffin works until the room's new expiry or the muffin's existing one, whichever comes first

### M.11 Muffins survive a restart
- **Given** a valid muffin
- **When** the server restarts
- **Then** the muffin still works

### M.12 Muffins survive a key rotation
- **Given** a valid muffin, and a signing key that has since been replaced but not removed
- **When** an agent joins with the muffin
- **Then** the join succeeds

### M.13 Removing a key rejects its muffins
- **Given** muffins signed by a key the operator has removed
- **When** an agent joins with one of them
- **Then** the join is refused as not authentic

### M.14 Rotations do not pile up
- **Given** a key rotation that has not been finished
- **When** the operator starts another
- **Then** the request is refused, naming the key to remove first

### M.15 Listing the keyring
- **Given** a running server
- **When** the operator lists the keyring
- **Then** the CLI shows each key's identifier and age and which one signs, and never a private key

### M.16 Inspecting a muffin
- **Given** a well-formed muffin file
- **When** the operator inspects it
- **Then** the CLI shows its room, seat, description, times and fingerprint, and whether the server would accept it
- **And** the signature is never shown

### M.17 Inspecting without a server
- **Given** a well-formed muffin file and no reachable server
- **When** the operator inspects it
- **Then** its fields are shown and clearly marked as unverified

### M.18 Description belongs to a seat
- **Given** an operator baking a room muffin
- **When** they supply a description
- **Then** the request is refused with an explanation

### M.19 Burning a muffin
- **Given** a valid muffin with which members may have joined
- **When** the operator burns it
- **Then** those members are evicted and the muffin is refused from then on

### M.20 A burn lasts
- **Given** a burnt muffin
- **When** the server restarts, or the muffin's room is deleted and created again
- **Then** the muffin is still refused

### M.21 An altered copy of a burnt muffin
- **Given** a burnt muffin
- **When** an agent joins with a copy whose signature or payload has been altered
- **Then** the join is refused

### M.22 Burning one muffin spares others
- **Given** two different muffins for the same room and seat
- **When** the operator burns one
- **Then** the other still works

### M.23 Replacing a burnt muffin
- **Given** a burnt muffin
- **When** the operator bakes another for the same room and seat
- **Then** the new muffin works

### M.24 Kick and burn is one step
- **Given** a connected member whose agent rejoins the moment it is evicted
- **When** the operator kicks and burns that member
- **Then** no rejoin with the same muffin succeeds at any point after the eviction

### M.25 Kick and burn that cannot be recorded
- **Given** a server that is unable to save the burn
- **When** the operator kicks and burns a member
- **Then** the operator is told it failed, and the member is neither kicked nor banned

### M.26 Burning a shared room muffin
- **Given** several members who joined with the same room muffin
- **When** the operator kicks and burns one of them
- **Then** all of them are evicted, and the CLI lists them

### M.27 Unburning
- **Given** a burnt muffin that is otherwise valid
- **When** the operator unburns it, from its file or from its listed fingerprint
- **Then** it is accepted again

### M.28 An agent describes itself
- **Given** an agent joining a room with any valid muffin
- **When** it gives its own description
- **Then** the room's member list shows that description in place of any the muffin carries

### M.29 Removing a key evicts its members
- **Given** members who joined with muffins signed by a key that no longer signs
- **When** the operator removes that key
- **Then** those members are evicted, and members who joined with another key's muffins are unaffected

### M.30 Muffin lifetime is capped
- **Given** a server with a maximum lifetime configured
- **When** the operator bakes a muffin with a longer one
- **Then** the request is refused, stating the maximum

## Technical details preserved

- `ring` builds the signing key from 32 bytes of seed with `Ed25519KeyPair::from_seed_unchecked`. The existing `hmac` and `sha2` crates can derive that seed, so no key-derivation crate is needed.
- Ed25519 signatures are deterministic: signing one payload twice gives the same signature.

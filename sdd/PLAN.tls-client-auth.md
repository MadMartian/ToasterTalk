# Plan: Client certificate authentication (deferred)

Deferred. It needs server TLS, which the MCP listener now offers. The operator has identified problems with the approach below; they are to be recorded here before any design resumes.

The design was also drawn up when a seat credential was a token held on the server. Seats now use muffins, which the server does not record, so approach 1 has nothing to match a public key against and needs rethinking. "Seat token" below means that former credential.

## Problem

A seat token is passed as a `join` argument, so it enters the agent's context, its transcripts and the model provider's logs. TLS does not change that. A client certificate presented by the harness could replace the token at `join`, keeping the credential out of the model's hands.

## Possible approaches

### 💡 1. Seat-derived key pair, certificate stands in for the seat token

The client key pair is derived deterministically from the seat token (ECDSA P-256, HKDF-SHA256) into a self-signed certificate. TLS proves possession of the key; `join` matches the public key against the persisted seats and grants `Seat` authentication.

**Pros**: no client CA or new server state; a remote machine can rebuild the certificate from its `.tok` file.
**Cons**: certificate and seat token are one secret, so revoking one revokes both. A harness holds one client certificate per process, so it covers only one seat of a multi-room agent.

### 💡 2. Server-run CA issuing random client keys

Independent revocation, but needs issuance records and a revocation list.

### 💡 3. Certificate as a connection gate only

Does not keep the seat token out of the model's context.

## Technical details preserved

Verified on Claude Code 2.1.354 against a local TLS server: `CLAUDE_CODE_CLIENT_CERT` and `CLAUDE_CODE_CLIENT_KEY` apply to MCP traffic on both streamable HTTP and SSE, with both P-256 and Ed25519 keys.

Kiro CLI 3.13.0 and Grok Build 1.0.116 document no client-certificate support for MCP servers: remote servers authenticate by headers or OAuth only. Grok's client-certificate settings cover model endpoints and telemetry, not MCP. Untested beyond the documentation.

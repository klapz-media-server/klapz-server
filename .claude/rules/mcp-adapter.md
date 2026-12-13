---
paths:
  - "crates/api-mcp/**"
  - "crates/core/src/oauth.rs"
  - "crates/core/src/mcp_token.rs"
  - "crates/api/src/mcp_oauth.rs"
  - "crates/api/src/mcp_token.rs"
  - "crates/api/tests/mcp_oauth.rs"
  - "crates/api/tests/mcp_token.rs"
  - "crates/server/src/graphql.rs"
---

# The MCP adapter (`crates/api-mcp`), its tokens and its OAuth

Held to the adapters' rule: depends on `api` and `core`'s types only, runs every document in
process through the schema as the token's user, never over the network, and holds no domain
rule.

## The extension

- `mcp` is a connection of `user_extension`, **switched on and off by owners only**
  (`connectExtension`, `disableExtension`), from the user's card in the web client: an
  assistant acting as a user is the owners' to allow. The user then sets its clients up in its
  own settings, with personal tokens or OAuth approvals.
- Every client is a device of the connection (`UserExtension.devices`, with `createdAt` and
  `lastUsedAt`, written at most once a minute): a personal token (`client` empty) or an OAuth
  grant (`client` the redirect host). `forgetExtensionDevice`, by the user or an owner, revokes
  one; switching the connection off revokes them all.

## Protocol

- Mounted at `/mcp`. The protocol is rmcp's (the official SDK), the repo owner's decision not to
  hand-roll it: Streamable HTTP served statelessly with JSON answers, any browser `Origin`
  refused.
- Three tools hand an assistant the schema itself:
  - `introspect_schema`: the roots' fields in brief, or one type's or one `Type.field`'s SDL,
    cut once from the schema's own SDL and kept (`catalog`).
  - `execute_query(query, variables, operationName)` (`readOnlyHint`).
  - `execute_mutation(mutation, variables, operationName)` (`destructiveHint`, so that the
    client asks first).
- **Two tools, never one `execute`**: clients grant permissions per tool, so a person can let
  reads run unconfirmed and still confirm every change. Hence the guard, a security rule: the
  document is parsed first and **every operation in it must be the tool's kind**, whichever is
  named; a mixed document, a subscription, or the other tool's kind runs nothing.
- Full parity with `/graphql`: no allowlist, the user's rights the only limit
  (`every_query_and_mutation_runs_through_mcp_as_on_graphql` runs every root field both ways).
- Variables apart, the schema's validation before anything runs (refused with a summary when
  every error is path-less), a field's errors handed back as GraphQL gives them, a document over
  32 KiB refused, and an answer over `MAX_RESULT_BYTES` (100 kB) refused rather than cut.
- **A release build refuses introspection on `/graphql`** (`server::graphql`), the repo owner's
  decision: the schema is read through MCP and `docs/schema.graphql`, whose catalog does not
  depend on introspection.

## Personal tokens

`core::mcp_token`, created by `createMcpToken`: what a client that takes a header uses.

- `klapz_mcp_` and 64 hex digits, drawn by the server, shown once, stored as a digest
  (`extension_device.token_digest`), named by the user (1 to 64 characters). Refused
  (`EXTENSION_DISABLED`) while an owner has not switched the connection on.
- Presented as `Authorization: Bearer` on `/mcp` only; looked up by digest, then as its device
  (`device_of_token`, `open_device`), which records the use. The prefix tells it from an OAuth
  access token without a lookup, and keeps it from ever being sent to plex.tv.
- Failures counted per peer socket address as `signIn`'s per login (`server::auth`): past five
  in fifteen minutes, that peer's tokens are refused unread, except one that opened `/mcp` in
  the last day, so that an attacker behind the same tunnel does not lock the clients in use out.

## OAuth 2.1, served by klapz itself

The repo owner's decision, so that Claude on the web connects. The rules are `core::oauth`; the
official API carries them as `registerMcpClient`, `mcpClient`, `approveMcpClient`,
`declineMcpClient` and `exchangeMcpToken`, which `api-mcp::oauth` binds.

- `/mcp` without a token answers `401` naming its protected resource metadata (RFC 9728); the
  authorization server metadata (RFC 8414) names the three endpoints below.
- `/oauth/register` (RFC 7591): public clients only, 1 to 8 redirect URIs, https or loopback
  http. The `client_id` is the registration signed with the session key, so nothing is stored.
- `/oauth/authorize` sends the browser to the web client's approval page,
  `/web/oauth/authorize`, which signs the user in first, then asks. PKCE with S256 is required;
  a code is good once, for a minute, kept in memory; redirects match exactly but for a loopback
  port.
- `/oauth/token`: an access token is a JWT of an hour signed with the session key, naming the
  user and the grant, which must still stand at each request. The refresh token is replaced at
  every exchange; one presented after being replaced forgets the grant, one unspent for 90 days
  expires.
- Addresses are the request's own, `https` when a proxy says so with `X-Forwarded-Proto`.
- An approval needs the user's `mcp` connection on (else `EXTENSION_DISABLED`, the client told
  `access_denied`) and opens a grant: a device of that connection (`deviceName` the client's,
  `client` its redirect host) whose token is the digest of a refresh token bound to its client
  (`client_digest`, `previous_token_digest`, migration `m0053`).
- `/mcp` takes these access tokens and personal tokens alone, as `Authorization: Bearer`:
  neither a session nor a Plex token opens it, and an MCP token opens nothing else.
- Without `KLAPZ_SESSION_SECRET`, a restart ends access tokens and registrations not yet
  approved; clients refresh and the grants stand. Without `/web`, nobody can approve.

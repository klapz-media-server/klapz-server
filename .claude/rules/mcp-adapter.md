---
paths:
  - "crates/api-mcp/**"
  - "crates/core/src/oauth.rs"
  - "crates/api/src/mcp_oauth.rs"
  - "crates/api/tests/mcp_oauth.rs"
  - "crates/server/src/graphql.rs"
---

# The MCP adapter (`crates/api-mcp`) and its OAuth

Held to the adapters' rule: depends on `api` and `core`'s types only, runs every document in
process through the schema as the token's user, never over the network, and holds no domain
rule.

## Protocol

- Mounted at `/mcp`. The protocol is rmcp's (the official SDK), the repo owner's decision not to
  hand-roll it: Streamable HTTP served statelessly with JSON answers, any browser `Origin`
  refused.
- Three tools hand an assistant the schema itself:
  - `introspect_schema`: the roots' fields in brief, or one type's or one `Type.field`'s SDL,
    cut once from the schema's own SDL and kept (`catalog`).
  - `execute_query` (`readOnlyHint`): a document holding any mutation is refused before it runs.
  - `execute_mutation` (`destructiveHint`, so that the client asks first).
- Variables apart, the schema's validation before anything runs, a document over 32 KiB refused,
  and an answer over `MAX_RESULT_BYTES` (100 kB) refused rather than cut.
- **A release build refuses introspection on `/graphql`** (`server::graphql`), the repo owner's
  decision: the schema is read through MCP and `docs/schema.graphql`, whose catalog does not
  depend on introspection.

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
- An approval switches the user's `mcp` connection on and opens a grant: a device of that
  connection (`deviceName` the client's, `client` its redirect host) whose token is the digest
  of a refresh token bound to its client (`client_digest`, `previous_token_digest`, migration
  `m0053`). Revoking is `forgetExtensionDevice`; switching the connection off revokes every
  grant.
- `/mcp` takes these access tokens alone, as `Authorization: Bearer`: neither a session nor a
  Plex token opens it, and an MCP token opens nothing else.
- Without `KLAPZ_SESSION_SECRET`, a restart ends access tokens and registrations not yet
  approved; clients refresh and the grants stand. Without `/web`, nobody can approve.

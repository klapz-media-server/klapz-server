# Security

## Contents

- [Threat model](#threat-model)
- [Path traversal](#path-traversal)
- [Executing ffmpeg](#executing-ffmpeg)
- [Fetching a URL a client names](#fetching-a-url-a-client-names)
- [Tokens and authentication](#tokens-and-authentication)
- [The MCP surface](#the-mcp-surface)
- [No unauthenticated access](#no-unauthenticated-access)
- [SQL](#sql)
- [XML](#xml)
- [Resource limits](#resource-limits)
- [Logging](#logging)
- [Data at rest](#data-at-rest)
- [Dependencies](#dependencies)

## Threat model

Three trust boundaries, worth keeping distinct while writing an endpoint.

**Authenticated but hostile client.** This is the default case and the most important: a valid
token does not make a request harmless. A legitimate shared user can ask for a `partId` they
have no access to, a file path outside any library, or a thousand transcode sessions. Every
endpoint authorizes *the requested object*, not just *the token bearer*.

**Unauthenticated local network.** Plex deliberately exposes part of its surface without a token
(`/identity`, GDM discovery) and allows exempting address ranges. klapz exempts none: anything
reachable without a credential must be treated as public.

**The internet.** A self-hosted server ends up exposed, through port forwarding or a tunnel.
Nothing may rely on the assumption that the network is trusted.

What is *not* in the model: defending against the machine's administrator. Whoever runs the
server already has the files.

## Path traversal

The project's most likely vulnerability. Several endpoints turn client input into a disk access —
serving media parts, artwork, sidecar subtitles, chapter images.

Filtering `..` by string inspection is off the table: it is bypassable through percent encoding,
alternate UTF-8 encodings, Windows separators (`\`), UNC paths (`\\?\`), and above all through
symlinks, which contain no `..` at all. The only correct approach is to resolve, then compare.

```rust
/// Resolves a client-supplied path against a library root.
///
/// Canonicalization is what makes this safe: it collapses `..`, resolves symlinks and
/// normalizes separators, so the prefix check below cannot be fooled by encoding tricks.
/// It requires the target to exist, which is fine here — a missing file is a 404 anyway.
pub fn resolve_within(root: &Path, requested: &Path) -> Result<PathBuf, PathError> {
    let root = root.canonicalize().map_err(PathError::UnreadableRoot)?;
    let candidate = root.join(requested).canonicalize().map_err(|_| PathError::NotFound)?;

    if candidate.starts_with(&root) {
        Ok(candidate)
    } else {
        Err(PathError::Escapes)
    }
}
```

Two things to know about this pattern. `Path::starts_with` compares component by component
rather than byte by byte, which is what we want — `/media/movies2` does not pass for
`/media/movies`, whereas a string comparison would let it through. And `root.join(requested)`
discards `root` entirely if `requested` is absolute: canonicalization plus the prefix check
still catch that case, but it is the check that protects, not the `join`.

Better still when possible: **never accept a path from the client**. Media parts have a database
identifier; the endpoint takes a `PartId` and the path comes from the database. The `filename`
present in some Plex URLs is cosmetic — it lets the client name its download, and must not
participate in resolution.

That the API *publishes* paths (`MediaFile.path`, `Part.file`) does not weaken this. The two
directions are unrelated: outbound, a path is a fact about the library; inbound, it is an
attacker's free choice of filesystem location. A reviewer seeing a path in a response has no
licence to add a route that takes one.

Two inbound paths exist, each by the repo owner's decision, and neither is a precedent.

- A library's roots (`createLibrary`, `updateLibrary`): owners only, resolved by
  `LibraryFiles::resolve_root` (absolute, canonical, a directory) before any comparison,
  checked for nesting on the resolved form, and walked by the scan only — no route serves a
  file by its root's name.
- Browsing for those roots (`serverDirectories(path:)`): owners only and read-only. The path is
  resolved exactly as a root is before anything is read (`LibraryFiles::list_directories`), so
  `..`, a link or another spelling lands where canonicalization says and nowhere else. The
  answer names directories and their paths: files are never listed, nothing is ever read from
  one, hidden directories are left out, and at most `MAX_LISTED_DIRECTORIES` are read from one
  directory. Without a path it lists where browsing starts, the drives or `/`. An owner already
  chooses any directory as a root; this tells them which exist, and nothing more.

## Executing ffmpeg

Plex does not encode in-process, it executes `ffmpeg`. Transcode parameters come from the client:
resolution, bitrate, codecs, offsets, track selection. That is a command line built from
untrusted input.

```rust
// NO — a shell, and interpolated client values: arbitrary command execution
Command::new("sh").arg("-c").arg(format!("ffmpeg -i {input} -b:v {bitrate} ..."))

// YES — no shell, one argument per call, values validated upstream
let mut cmd = Command::new(&self.transcoder_path);
cmd.arg("-i").arg(&input_path)          // OsStr, never interpreted
   .arg("-b:v").arg(bitrate.as_ffmpeg_arg())
   .arg("-c:v").arg(video_codec.as_ffmpeg_arg());
```

`Command::arg` hands arguments straight to `execve`/`CreateProcess`: there is no shell to
interpret `;`, `|` or `$()`. So the rule is simple: **never `sh -c`, never `format!` to merge
several arguments into one**.

That alone is not enough, because a single argument can still be dangerous if ffmpeg gives it
meaning:

- A value starting with `-` is read as an option. Validate numeric values by parsing them into a
  numeric type (`u32`, `u64`) rather than relaying a string — a `u32` cannot become `-loglevel`.
- Codecs, containers and profiles come from an `enum`, not a client string. Conversion happens
  through exhaustive matching, which structurally forbids an unexpected value.
- ffmpeg's input protocols are an SSRF surface: if an input path could read `http://…` or
  `concat:…`, ffmpeg would go fetch it. The input comes from the database and is a verified
  local path — never a client value.

On the lifecycle side, a poorly supervised transcode process is a self-inflicted denial of
service:

- Kill the child when the session ends or the client disappears. A `Drop` impl that kills the
  process covers every exit path, including errors.
- Read `stdout` and `stderr` continuously. A full pipe blocks the child indefinitely, and it
  surfaces as a "frozen transcode" that is painful to diagnose.
- Cap concurrent sessions, and bound the lifetime of an idle one.
- Create segment directories with restrictive permissions and clean them up, including after an
  abrupt shutdown (sweep at startup).

## Fetching a URL a client names

`/photo/:/transcode` takes a URL and the server goes and gets it: an SSRF surface. Host
allowlist, TLS only, default port, re-checked on **every redirect hop** — `transcoder/src/source.rs` is
the pattern. Compare on the parsed `Url`, never on the string (`https://plex.tv@evil.example/`).
A `reqwest` error quotes its URL, which may hold a token: `without_url()` before logging it.

Bytes fetched that way are decoded in process by the `image` crate: only JPEG, PNG and WebP are
accepted, and the declared canvas is checked before anything is allocated for it.

## Tokens and authentication

Plex accepts `X-Plex-Token` **as a header and as a query parameter**. The spec only declares the
header, but real Plex URLs (artwork, streams) carry the token in the query string and clients
depend on it. Both must be supported, with the consequences accepted.

Token comparison is **constant-time**. A `==` on strings stops at the first differing byte, which
leaks the length of the correct prefix and allows reconstructing a token byte by byte. Use a
dedicated primitive (`subtle::ConstantTimeEq`) or compare digests.

```rust
use subtle::ConstantTimeEq;

fn token_matches(presented: &[u8], expected: &[u8]) -> bool {
    presented.ct_eq(expected).into()
}
```

Because the token sometimes travels in the URL, it ends up in access logs, `Referer` headers and
browser history. Consequences: no full URL in logs (see [Logging](#logging)), and a bounded token
lifetime with revocation.

Every credential names a user: a Plex token is the one plex.tv says belongs to the account a user
paired, a Jellyfin or MCP personal token is looked up by its digest in `extension_device`, and a
session or an MCP OAuth access token is a signed JWT checked by the HMAC verification of its key,
which is constant-time — a session in its cookie for a browser, as `Authorization: Bearer` for a
script — then against the user's current state. There is no shared admin token to compare and
nothing granted to an address.

The spec's scopes (`shared user` / `admin`) are not decorative. Destructive or configuration
operations — `DELETE /library/sections/{id}`, `PUT /:/prefs`, `/status/sessions/terminate`,
Butler tasks, the Updater — require a user whose server role is `OWNER` (`AdminCaller` on the
Plex surface). A shared user able to wipe a library is a privilege escalation. And since the
project has no paid tier, **no authorization depends on a subscription**: roles are the only
authorization axis — the server role, and each library's `viewer` or `admin`.

Finally, authorization is about the object. A valid `ratingKey` or `partId` does not mean the
bearer is entitled to it: check membership in a library shared with them, in the SQL query
rather than afterwards — a forgotten filter is invisible, while a missing join fails the test.

## The MCP surface

`/mcp` lets an AI assistant run the official API as a user (`mcp-adapter` rule). Same principal
model as every surface: the caller is always a user, with exactly its rights, the schema's checks
unchanged, and the rule that no route takes a path untouched — the tools run GraphQL documents,
nothing else.

- **Owners allow it.** The user's `mcp` connection is switched on by an owner only; off, or the
  user inactive or deleted, every MCP token of that user stops at the next request.
- **Its own credentials, and only there.** A personal token (`klapz_mcp_` + 64 hex, shown once,
  digest stored) or an OAuth access token, as `Authorization: Bearer`; neither opens any other
  surface, and neither a session nor a Plex token opens `/mcp`. Without a valid one: `401` with
  `WWW-Authenticate: Bearer`. A token with the prefix is never sent to plex.tv.
- **Guessing is throttled.** Failed personal tokens count per peer socket address, five per
  fifteen minutes as `signIn`'s; past that, the peer's unknown tokens are refused unread while
  tokens that opened `/mcp` in the last day still work, so an attacker sharing a tunnel's address
  cannot lock the clients in use out. Failures are logged with the peer.
- **Reads and changes stay apart.** `execute_query` runs documents of queries alone and
  `execute_mutation` of mutations alone, checked on the parsed document before anything runs: a
  mutation smuggled into the read-only tool would run without the confirmation a person relies
  on. Subscriptions run through neither.
- **No browser page.** Any request carrying an `Origin` is refused, so a page a user visits
  cannot drive `/mcp` with a token it does not hold anyway.
- **Bounded.** A document over 32 KiB is refused, an answer over 100 kB refused rather than cut,
  and the server's request timeout applies as on `/graphql`.

## No unauthenticated access

Plex lets an administrator declare address ranges exempt from authentication (`allowedNetworks`).
klapz does not: an address proves nothing about who sends from it, and a tunnel or a reverse
proxy makes every stranger a local peer. Every request that reaches content is a user's.

What stays open without a credential is short and opens nothing: `/identity` (the server
published at the address used, as a `PublishedServer` that grants no right), `/web` and `/admin`
(pages holding no data), `/graphql` for a caller who is nobody (`signIn`; every resolver answers
nobody as if nothing existed), the OAuth endpoints an MCP client signs in through
(`/.well-known/oauth-*`, `/oauth/register`, `/oauth/authorize`, `/oauth/token`: metadata, a
signed registration that stores nothing, a redirect to the web client's approval page, and an
exchange whose code or refresh token is the credential), a stream's own addresses under their
per-stream secret, and the transcoder's callbacks, which answer only on loopback and only to the
unguessable id of a running session. Where the socket address is checked, as for those callbacks, it is the **socket**
address, never `X-Forwarded-For` or `X-Real-IP`, which the client writes; and an IPv4-mapped IPv6
address (`::ffff:a.b.c.d`) is reduced to its IPv4 form before the check.

The built-in `admin` account exists so that someone can always manage the server. Its password is
`KLAPZ_ADMIN_PASSWORD` or one drawn from the OS RNG, printed once on standard output and never
logged: a password in a log file outlives every rotation.

## SQL

Parameterized queries, exclusively. Never `format!` or concatenation to inject a value into SQL,
including an integer — the discipline must be exceptionless, because that is the only version of
it that can be verified by reading.

```rust
// NO
format!("SELECT title FROM metadata_items WHERE id = {id}")

// YES — SeaORM builds the statement, values are bound
MetadataItems::find_by_id(id.get()).one(db).await?
```

The Plex API exposes dynamic sorting and filtering (`sort=titleSort:desc`, per-field filters).
Those are SQL identifiers, which cannot be bound as parameters. They therefore go through a
**mapping to a hardcoded value** — an `enum` of sortable columns, not a sanitized string.
Sanitizing an identifier is a gamble; exhaustive matching is a proof.

## XML

The server **emits** XML, so the risk is injection into attribute values. A movie title
containing `"` or `<` must be escaped by the serializer. Never assemble XML with `format!`; go
through `quick-xml`/serde, which escapes correctly.

If the server ever **parses** XML (import, incoming request), keep entity expansion disabled:
that is the entry point for XXE (local file read, SSRF) and for expansion bombs. `quick-xml` does
not expand external entities by default — do not re-enable that behavior.

## Resource limits

Everything the client controls in size or count needs a server-side cap. Without one, a single
client exhausts the machine, and no malicious intent is required.

- `X-Plex-Container-Size` / `containerSize`: clamp the effective value. A request for 500,000
  items serializes hundreds of megabytes of XML in memory.
- Request body size: `tower_http::limit::RequestBodyLimitLayer`.
- Timeouts on requests (`TimeoutLayer`) and on transcode processes.
- Concurrent transcode sessions: a semaphore, not a hope.
- Depth and cost of recursive metadata queries (`/tree`, `allLeaves` on a large show): bound the
  depth and paginate.
- Library scan jobs: one at a time per section, otherwise a client can trigger a hundred
  concurrent scans through `/library/sections/{id}/refresh`.

## Logging

What must never appear in a log: tokens, full URLs containing a query string, `Authorization`
headers, and user file paths at a default verbosity level.

Since the token travels in the query string, logging `request.uri()` verbatim leaks credentials.
Log the path alone plus a redacted view of the parameters. If you use `tower_http::trace`,
configure explicitly what is captured rather than accepting the default.

Conversely, what must be logged: authentication failures, authorization denials, and path escape
attempts — with the source address. That is what makes an attack detectable, and it is worthless
if drowned in request noise.

## Data at rest

Tokens are stored as digests, never in clear: an exfiltrated database must not grant access.
Machine identifiers and server keys are generated with a cryptographic generator
(`rand::rngs::OsRng`), never with a clock-seeded PRNG.

Configuration files and the database are created with restrictive permissions. No secret, key or
real token in the repository — including in test fixtures: fixtures captured from a real server
must be scrubbed before being committed. The same applies to the reference SQLite database and to
traffic captures.

**One exception, the repo owner's decision: the project's own keys for metadata providers.**
TMDB's read access token and TVDB's project key are issued to klapz as an application and shared
by every installation, as Jellyfin ships its own; they live in `klapz-agents::credentials`,
replaced by `KLAPZ_TMDB_TOKEN` and `KLAPZ_TVDB_API_KEY`. They are public once committed, and
nothing else is: a TVDB subscriber PIN is personal and comes from `KLAPZ_TVDB_PIN` only, a
user's or an account's token never appears in the source, and the credential types print no key
through `Debug`. The exception is no precedent for another kind of secret.

**Jellyfin's item images answer without a token when their `tag` is right**
(`api-jellyfin::images`). Jellyfin's clients write plain `<img>` addresses and the reference
serves images anonymously; here a request without a token gets an image only when its `tag` is
the name of the file that item shows for that type, which a caller learns by reading the item.
Without a `tag`, the item is looked up as the caller. Nothing else on any surface is served
without a token on the strength of a name.

## Dependencies

`unsafe_code = "forbid"` at the workspace level. If a dependency forces `unsafe` into our code,
that is a decision to document, not a quiet `allow`.

Check advisories and licenses continuously:

```
cargo audit
cargo deny check
```

Before adding a dependency that touches networking, parsing or cryptography, check that it is
maintained, and prefer an established library over one that happens to fit exactly. Do not write
cryptography — use the RustCrypto ecosystem or `ring`.

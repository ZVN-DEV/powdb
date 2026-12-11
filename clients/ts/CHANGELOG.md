# Changelog

## Unreleased

## 0.30.0 - 2026-12-11

No wire-protocol change: `destroy()` and `closeOnAbort` stop a query by
closing its connection, which the server already treats as a cancel. Engine
upgrade notes for this release (`like` backslash escapes, overflow integrity)
are in the [repository CHANGELOG](https://github.com/ZVN-DEV/powdb/blob/main/CHANGELOG.md).

### Added

- `client.destroy(reason?)` closes the connection at once, without the
  Disconnect handshake, so the server stops the statement it is running and
  never runs the requests pipelined behind it.
- The `closeOnAbort` connect option closes the connection when an abort lands
  on a request that was already written, so aborting stops the query on the
  server instead of only rejecting the promise. It defaults to `false`, which
  keeps the existing behavior.
- `PowDBError.outcomeUnknown` is `true` when a request was written and no
  reply came back (an abort, `destroy()` or a lost connection), and `false`
  when it never left the client. Reconcile a write with it set before sending
  it again: the client never resends a request by itself.

## 0.29.2 - 2026-11-06

No client API or wire-protocol changes. The version tracks the engine patch
that reduces repeated decoding in eligible integer membership filters and
inline scans. Upgrade the server to receive these engine improvements.

## 0.29.1 - 2026-11-04

No client API or wire-protocol changes. The version tracks the engine patch,
which speeds up eligible indexed membership reads, point queries and filtered
counts, and lets eligible multiaggregate reports finish within the existing
memory allowance. Upgrade the server to receive these engine improvements.

## 0.29.0 - 2026-10-08

### Changed

- There are no TypeScript client API changes in this engine bump. Servers at
  0.29.0 can reject `COMMIT` after any failed statement in an explicit
  transaction; callers must `ROLLBACK` and start a new transaction instead of
  catching the statement error and continuing on the same handle.
- When a server reports commit uncertainty, treat the transaction outcome as
  unknown. Do not blindly replay the same write through this client unless the
  application has its own idempotency key or reconciliation step.

## 0.28.0 - 2026-09-07

### Fixed

- A parameter the wire protocol cannot carry no longer desynchronizes the
  connection. `2 ** 63`, `1e19`, `1e300` and `Number.MAX_VALUE` were tagged as
  ints and threw a raw Node `RangeError` out of `writeBigInt64LE` after the
  pending entry had already been queued, leaving a slot waiting for a reply the
  server was never asked for: the next query hung and later ones took
  `ECONNRESET`. Encoding now happens before anything is queued, an integral
  double outside the safe-integer range binds as a float, and a `bigint` outside
  the signed 64-bit range or a non-finite number is refused synchronously with
  the new `invalid_argument` code.
- A server-initiated `Error` frame (idle timeout, reaped transaction, "server
  shutting down") arrived as `protocol_error: received unexpected frame from
  server`, discarding the server's own text and error class. It now closes the
  client with that text and the code its class maps to. A raw socket error is
  wrapped as a `PowDBError` coded `closed`, with the Node error as `cause`.
- A result larger than `MAX_RESULT_CELLS` closed the connection and poisoned the
  client for every later call. It is the one decode failure that leaves the byte
  stream intact, so the frame is skipped, only the query that asked for it fails
  (with `size_exceeded`), and the connection stays up.
- A burst past the server's frame read-ahead budget died mid-flight (200
  concurrent queries: 22 answered, then `ECONNRESET`). Requests beyond a window
  of `maxInFlight` (default 64) now wait in a client-side FIFO and go out as
  replies come back.
- `Pool` handed out idle clients whose connection had already died, costing one
  failed `withClient` per idle client after a server restart. Pooled clients are
  watched for teardown and evicted, and the acquire timeout is now a `PowDBError`
  coded `timeout` rather than a bare `Error`.
- An over-cap parameter count or an oversized frame is refused locally before
  anything is written, instead of being sent and rejected by the server.
- `escapeIdent("select")` returned a bare reserved word the engine then refused,
  and it refused the backticked form too, so no spelling of a reserved table name
  worked. Reserved words are backtick-quoted now, and an already-backticked name
  is refused with a message saying to pass the bare name. The reserved list is
  diffed against the engine lexer by `test/escape.test.ts`.
- `escapeLiteral` and `escapeSqlLiteral` range-check bigints, instead of emitting
  an integer literal above `i64::MAX` that the engine refuses at parse time.
- Every abort rejects with a `PowDBError` coded `aborted`, with the abort reason
  on `.cause`. `ctrl.abort(new Error(...))` used to reject with the bare `Error`,
  so `err.code === "aborted"` did not hold for a custom reason.
- `escapeSqlIdent`, twelve lines below `escapeIdent`, kept returning the bare
  name after `escapeIdent` learned to quote, so there was no injection-safe
  spelling of a reserved-word table left in SQL either: `sqlIdent("order")`
  emitted `SELECT * FROM order`, which the engine refuses, and a hand-quoted
  `sqlIdent('"order"')` was rejected by the identifier pattern. It returns the
  validated name double-quoted now. The SQL frontend has read `"..."` as an
  identifier since 0.23.0 and does no case folding, so this is safe for every
  name and needs no second keyword list. A column *type* is a keyword, not an
  identifier, and must not be passed through `sqlIdent`.
- `execScript` dispatched the whole script regardless of the in-flight window.
  `send` stopped writing directly when the window landed, so the dispatch loop
  yielded only on socket backpressure, which the window makes unreachable: its
  fail-fast and abort guards could not fire (a 400-statement script dispatched
  all 400 after statement 6 failed) and every frame past the window accumulated
  in the client's heap, roughly 50 MB for a 10,000-statement script of 5 KB
  inserts. Dispatch waits for the reply that frees each statement's slot now.
  The window still slides, so the pipeline stays full and throughput is
  unchanged.
- The in-flight window bounds bytes as well as frames. The server's read-ahead
  budget is 128 frames **and** 1 MiB, and the byte cap is the tighter one for
  anything but small statements: 64 frames of 20 KiB of query text is 1.28 MiB
  of read-ahead while the frame count never approaches 128. Against a pre-0.28.0
  server, which cancelled the running query and closed the connection with no
  `Error` frame, that was the exact `ECONNRESET` the window was added to
  prevent. The pump now also stops at `MAX_IN_FLIGHT_BYTES` (1 MiB, the server's
  own cap), and always writes the head frame on an empty window so one oversized
  statement cannot deadlock.

### Changed

- `queryTyped`'s generic is no longer constrained to `TypedRow`. The bound
  rejected the `interface` most callers declare a row type with, while claiming
  a check the method never performed. It now matches `queryObjects`.
- New `maxInFlight` connect option (default 64), bounded in bytes as well by
  `MAX_IN_FLIGHT_BYTES` (1 MiB). Raising `maxInFlight` alone does not lift the
  byte budget.
- An integral number above 2^53 binds as `int` again, matching the embedded
  addon. The wire client tagged a number `int` only when `Number.isSafeInteger`
  held, while the addon binds any integral double inside the i64 range. Every
  double in `[2^53, 2^63)` is an exact integer, so the `int` tag is lossless
  there; the float tag cost the index. Measured against a running server,
  `filter .id = $1` with `2 ** 60` on a `required unique id: int` column planned
  `Filter(SeqScan)` over the wire and `IndexScan` in process. Snowflake-shaped
  ids sit squarely in that range. `2 ** 63` and above still bind float: the
  `int` tag has no room for them.

## 0.27.0 - 2026-08-26

No client API changes. Version moves in lockstep with the engine.

Three server-side changes are visible from this client:

- Every documented "unsupported SQL" wall now reaches the client verbatim
  as wire error class `1` (`parse`), naming the construct and the working
  alternative, instead of a generic `query execution error`.
- A scan that hits an unreadable or corrupt page now fails with wire error
  class `0` (`internal`) instead of silently returning a shorter result.
- PowQL and SQL parse errors lead with `at position N:` so the failing
  token can be located.

## 0.26.0 - 2026-08-23

No client API changes. Version moves in lockstep with the engine.

Two changes are worth knowing about from this client:

- A duplicate key on a **unique expression index** now arrives as wire error
  class `8` (`constraint_violation`) instead of `0` (`internal`), and carries
  its own message rather than the generic `query execution error`. Code that
  treated class `0` as "the server faulted, do not retry the caller's input"
  will now correctly see a constraint violation. Its column-level twin was
  already classified correctly; only the expression-index case moved.
- The sibling `@zvndev/powdb-embedded` addon now puts a stable `code` on every
  error it raises, using the same strings this client uses where the two
  overlap (`query_failed`, `closed`). One `switch (err.code)` now reads
  correctly against an embedded database or a server.

## 0.25.0 - 2026-08-16

No client API changes. Version moves in lockstep with the engine. This client's
`QueryResult` union is unchanged; the sibling `@zvndev/powdb-embedded` addon
adopted the same union shape this release, so the two now narrow identically.

Two engine-side changes are worth knowing about from the client:

- Dropping a table now invalidates every materialized view built over it
  (including views over those views). A query against such a view returns an
  error naming the missing source table instead of silently answering from the
  view's orphaned copy of the rows.
- A materialized view built over another view now sees changes to the base
  table. It previously went stale permanently, in both directions, with no
  error.

## 0.24.0 - 2026-08-15

No client API changes. Version moves in lockstep with the engine. The package
now builds under TypeScript 7.

One server-side change can produce an error where a query previously succeeded:
a **read-only** data directory (a snapshot served with `--read-only`) now
refuses a query that touches a materialized view left dirty at snapshot time,
rather than answering it with stale rows. A read-only open cannot refresh, so
the old behaviour was a silent wrong answer. The error names the remedy:
refresh materialized views before snapshotting. Read-write servers are
unaffected, since they refresh on demand.

## 0.23.0 - 2026-08-09

No client changes. Version moves in lockstep with the engine.

Two server-side changes alter what existing SQL returns, so they are worth
knowing about from the client:

- `"double quotes"` in SQL now delimit an **identifier**, not a string, so
  `SELECT "name" FROM Author` returns the column rather than the literal text
  `name` once per row. Use single quotes for string literals.
- `= NULL` and `<> NULL` in SQL now match nothing, as they do in every other
  engine. They previously returned the `IS NULL` rows.

## 0.22.0 - 2026-08-03

- **Wire protocol version negotiation.** `Connect` now carries a hello block
  (protocol version range, catalog format ceiling, named features) and the
  client reads the server's hello from `ConnectOk`. New exports:
  `CLIENT_CAPABILITIES`, `PROTOCOL_VERSION_NEGOTIATED`, `WIRE_FEATURE`;
  new `Client.protocolVersion` and `Client.hasFeature(name)`. Against a
  pre-0.22 server the hello is ignored as trailing bytes and everything
  behaves as before; `legacyHandshake: true` reproduces the old frame
  byte-for-byte for testing.
- **`requireFeatures` connect option**: fail the connection with a typed
  error if the server does not offer a named feature, instead of failing
  later mid-session.
- **Error class 10** is decoded and surfaced as error kind
  `protocol_version` when the two sides cannot agree during the handshake.

## 0.21.0 - 2026-07-27

## 0.20.0 - 2026-07-25

- **Security (medium): bounded result allocation.** A hostile or MITM'd server
  could declare 10,000,000 single-column rows backed by a ~40 MB frame of empty
  cells and make the client allocate roughly 1.9 GB (measured), since a cell
  costs 4 bytes on the wire but far more as a JS value. Result decoding now
  enforces `MAX_RESULT_CELLS` (2,000,000 cells per frame) on both the legacy and
  native paths. Results larger than that must be paged with `limit`/`offset`.
- `queryTyped` is now generic and takes positional `$N` parameters:
  `queryTyped<User>(q, schema, params?, opts?)`. Typed rows and injection-safe
  binding were previously mutually exclusive. The old
  `queryTyped(q, schema, opts?)` form is unchanged.
- New `queryObjects<Row>(query, params?, opts?)`: object rows keyed by column
  name on the LOSSLESS native path, so no schema is needed (bytes stay bytes,
  JSON stays recursive data, out-of-range integers stay `bigint`).
  `querySqlObjects<Row>(query, opts?)` is the SQL counterpart. New `NativeRow`
  type.
- New SQL composition helpers in `escape.ts`: `sql` tagged template,
  `sqlIdent`, `escapeSqlLiteral`, `escapeSqlIdent`. PowDB's SQL frontend has NO
  parameter binding on any wire frame, so string concatenation was previously
  the only way to build SQL with user input. These escape for PowDB's own SQL
  lexer (`''` doubling plus backslash escaping, identifiers validated rather
  than quoted). Escaping is weaker than binding: prefer PowQL `$N` parameters
  for untrusted input.

## 0.19.1 - 2026-07-24

- `SUPPORTED_CATALOG_VERSION` raised from 6 to 7: sync/replica clients are now
  accepted by servers whose catalog activated v7 (entity links, appended links
  section before the CRC). The client treats catalog payloads as opaque bytes,
  so no decoding change; `assertServerCatalogVersionSupported` simply accepts
  v7. Engine-side 0.19.1 also ships link introspection (`schema links`,
  extended `describe`) whose results flow through the existing `query` path.

## 0.19.0 - 2026-07-22

- Version-alignment release in lockstep with workspace v0.19.0 (entity links:
  PowQL relationship traversal, persisted via catalog format v7). No TypeScript
  API changes; link declaration and traversal are PowQL/SQL-text features that
  flow through the existing `query`/`querySql` paths.

## 0.18.2 - 2026-07-21

- Version-alignment release in lockstep with workspace v0.18.2 (engine
  correctness patch: PowQL single-table aliased qualified-ref resolution, and
  two-valued filter semantics so a missing value never matches a comparison).
  No TypeScript API changes.

## 0.18.1 - 2026-07-21

- Version-alignment release in lockstep with workspace v0.18.1 (engine
  correctness patch: SQL qualified-ref resolution, planner range bounds,
  plan-cache literal ordering, live-backup lock, `not` precedence, nested
  float fidelity). Servers now send error class 8 (constraint_violation) for
  unique violations, which this client already mapped. No TypeScript API
  changes.

## 0.18.0 - 2026-07-20

- Version-alignment release in lockstep with workspace v0.18.0 (nested
  projections: a PowQL projection field can embed a correlated child query and
  return a native JSON array of shaped child objects per parent row). The
  nested column arrives as an ordinary JSON value, so existing JSON handling
  applies unchanged. No TypeScript API changes.

## 0.17.0 - 2026-07-19

- **Typed wire error codes.** Servers >= 0.17.0 append a stable one-byte error
  class to error frames; the client maps it onto `PowDBErrorCode` (`timeout`,
  `size_exceeded`, `auth_failed`, ...) instead of collapsing every server
  error to `query_failed`, and exposes the raw class as
  `PowDBError.wireErrorClass`. Fully backward compatible: classless frames
  from older servers behave exactly as before, and unknown future classes
  fall back to `query_failed`. See the repo's `docs/errors.md` for the code
  table.

## 0.16.0 - 2026-07-18

- Version-alignment release in lockstep with workspace v0.16.0 (NUL-safe
  composite index keys: fixes wrong rows from non-unique string indexes on
  values with embedded NUL bytes; old-format indexes are rebuilt automatically
  on open). No TypeScript API changes.

## 0.15.0 - 2026-07-16

- Version-alignment release in lockstep with workspace v0.15.0 (per-index
  statistics and cardinality-aware conjunction index choice). No TypeScript
  API changes; `explain` result rows now include selectivity tokens
  (`est_rows=... entries=... distinct=...`) on chosen index-scan lines.

## 0.14.0 - 2026-07-16

- Version-alignment release in lockstep with workspace v0.14.0 (conjunction
  index selection, embedded typed results, read-only snapshot serving). No
  TypeScript API changes; servers in read-only mode return a terminal
  "readonly mode: statement requires a writer" error for mutations, which
  surfaces through the existing error path.

## 0.13.0 - 2026-07-15

- Added the **lossless native typed result API**: `queryNative(powql)`,
  `querySqlNative(sql)`, and low-level `queryNativeRaw(...)` returning tagged
  `WireValue` cells. Native results preserve exact cell types: 64-bit ints as
  `bigint`, raw `bytes`, and JSON documents as parsed values plus the exact
  PJ1 bytes (`pj1`). Empty (SQL NULL / missing) is distinct from JSON `null`
  and from the string `"null"` in raw results.
- Added native parameterized queries over the new typed request frames.
- Added `SUPPORTED_CATALOG_VERSION` and `assertServerCatalogVersionSupported`
  so clients fail with a clear error against servers newer than they support.
- Legacy `query()` / `querySql()` string results are unchanged and remain
  byte-compatible; see README for when to prefer the native API.

## 0.12.0 - 2026-07-14

- Typed API: `"json"` column kind for the server's native JSON (PJ1) type.
  JSON cells arrive as canonical JSON text on the legacy protocol.
- No breaking changes; released in lockstep with workspace v0.12.0.

## 0.11.0 - 2026-07-13

- Version-alignment release in lockstep with workspace v0.11.0 (overflow
  pages, grouped aggregates). No TypeScript API changes.

## 0.10.0 - 2026-07-13

- Version-alignment release in lockstep with workspace v0.10.0. No
  TypeScript API changes.

## 0.9.0 - 2026-07-12

- Added `execScript(...)`: transactional, statement-aware script execution
  with all-or-nothing semantics.
- Connect is now pipelined and eager, reducing first-query latency.

## 0.8.0 - 2026-07-02

- Released in lockstep with PowDB workspace v0.8.0 (Embedded Sync Milestone 0).
- Added **experimental** low-level authenticated embedded-sync protocol helpers:
  `client.syncStatus`, `client.syncPull`, and `client.syncAck`.
- Added TypeScript wire support for the private sync status/pull/ack frames
  (`0x20`-`0x25`), retained-unit payloads, sync repair actions, and the
  `sync` observability event.
- These sync helpers are experimental and beta-gated: pin matching client/server
  versions. Plain `query(powql)` / `querySql(sql)` frames are unchanged.

## 0.5.1 - 2026-06-17

- Kept the npm client release in lockstep with PowDB workspace v0.5.1.
- No TypeScript API changes; this is a dependency/version-alignment release.


All notable changes to `@zvndev/powdb-client`.

## Compatibility

| Client version | Compatible PowDB server | Notes |
|---|---|---|
| 0.8.x | Matching sync-enabled 0.8.x server | Adds experimental private authenticated embedded-sync helpers (`syncStatus`, `syncPull`, `syncAck`) over wire frames `0x20`-`0x25`. Pin matching client/server versions for these helpers until the stable `@zvndev/powdb-sync` package boundary exists; plain `query(powql)` and `querySql(sql)` frames remain unchanged. |
| 0.5.x | 0.4.7+ | Adds `client.query(powql, params)` for `$N` parameter binding. The `QueryWithParams` (`0x04`) wire message is only understood by server ≥0.4.7; parameterized queries against an older server error out. Plain `query(powql)` calls remain compatible with 0.3.x–0.4.x. |
| 0.4.x | 0.3.x – 0.4.x | Wire protocol v1 plus the optional Connect `username` field. **Multi-user mode requires client ≥0.4.0 AND server ≥0.4.6** (the server enforces roles as of 0.4.6; 0.4.5 accepted the username but did not enforce `readonly`). When `user` is omitted the Connect frame is byte-identical to the 0.3.x shape, so legacy shared-password and no-auth servers work unchanged. |
| 0.3.x | 0.3.x – 0.4.x | Wire protocol v1. The client warns only on a major-version mismatch, so any `0.x` server connects. Minor server bumps may add new opcodes; the client tolerates unknown response codes by surfacing `PowDBError`. Pin both ends. **Caveat:** the 0.3.x client has no `user` option, so it cannot authenticate to a 0.4.5+ server running in **multi-user mode** (the server requires a username once any named user is defined). Shared-password mode works fine. |

The client warns on major-version mismatch with the server during the
handshake. Within `0.x`, treat any minor-version skew between client and
server as best-effort and pin both ends.

## [0.5.0] — 2026-06-10

### Added
- **Parameter binding** — `client.query(powql, params)` accepts a second
  argument of positional values bound to `$1`, `$2`, … placeholders in the
  PowQL text. Values are sent as a typed parameter list in the new
  `QueryWithParams` (`0x04`) wire message and bound at the token level on the
  server, so they are injection-inert and byte-faithful (a value containing
  PowQL syntax is stored verbatim, never re-parsed). Requires server ≥0.4.7.

### Compatibility
- Parameterized queries require **server ≥0.4.7**. Plain `query(powql)` (no
  params) is unchanged and still works against 0.3.x–0.4.x servers.

## [0.4.0] — 2026-06-09

### Added
- `user` option on `ClientOptions` (and therefore `PoolOptions`) for
  multi-user authentication. The username is sent as a length-prefixed
  string appended after the password in the Connect frame, mirroring
  `crates/server/src/protocol.rs`. When omitted, the frame stays
  byte-identical to the 0.3.x legacy shape, so older servers are unaffected.
- Live integration suite (`pnpm run test:auth`) covering readwrite/readonly
  roles, `permission denied` on readonly writes, and `auth_failed` on
  missing user / wrong password / unknown user.

### Changed
- Version jumps to **0.4.0** (semver-minor for a feature in 0.x), which also
  intentionally aligns the client's minor with the server's: multi-user mode
  end-to-end requires client ≥0.4.0 and server ≥0.4.6.
- The exported `Message` Connect variant now carries `username: string | null`.
  Callers constructing Connect frames directly via `encode(...)` must add the
  field (pass `null` for legacy behaviour).

### Fixed
- `sourceMap`/`declarationMap` disabled in `tsconfig.json` — the tarball no
  longer ships 12 dead `.map` files (they pointed at `src/`, which the 0.3.4
  `files` allowlist already excluded, so they were broken references).

## [0.3.5] — 2026-06-05

### Fixed
- Support server wire message type 0x0b (`MSG_RESULT_MSG`): DDL,
  transaction-control, and view-refresh statements now resolve to
  `{ kind: 'message', message }` instead of crashing the connection.
  Required for compatibility with powdb-server 0.4.x.

## [0.3.4] — 2026-05-22

### Added
- LICENSE file shipped in the npm tarball.
- `peerDependencies: @types/node >=18` (optional) so type-check works in
  fresh projects without a separate `@types/node` install.
- `homepage` and `bugs` fields in `package.json`.

### Changed
- Tarball `files` allowlist tightened to `dist`, `README.md`, `LICENSE`,
  `CHANGELOG.md`. No more shipping `src/`, `*.map`.
- Expanded npm keywords for discoverability.

## [0.3.3] — 2026-05-16

Initial published release tracked here. Earlier 0.3.0 / 0.3.1 / 0.3.2 were
iterative publishes during the v0.3 release week.

### Features
- Typed `Client.connect`, `client.query`, and the `Pool.withClient` helper.
- Structured `PowDBError` with stable error codes.
- `AbortSignal` support for query cancellation.
- TLS via `tls: true` or a `tls.ConnectionOptions` object.
- Typed-row coercion via `client.queryTyped(query, schema)`.
- Password authentication via the `password` option.
- Strongly-typed `EventEmitter<ClientEvents>` emitting `query` and `close`.

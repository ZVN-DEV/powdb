# @zvndev/powdb-client

TypeScript client for [PowDB](https://github.com/ZVN-DEV/powdb). Speaks the native binary wire protocol over TCP (or TLS).

## Install

```bash
npm install @zvndev/powdb-client
```

## Usage

```typescript
import { Client, powql, ident } from "@zvndev/powdb-client";

const client = await Client.connect({
  host: "localhost",
  port: 5433,
});

// Create a table
await client.query("type User { required name: str, required email: str, age: int }");

// Insert data — use `powql` to interpolate values safely
const name = 'O"Brien';
const age = 30;
await client.query(powql`insert User { name := ${name}, email := ${"alice@example.com"}, age := ${age} }`);

// Query
const result = await client.query(powql`User filter .age > ${25} { .name, .age }`);
if (result.kind === "rows") {
  console.table(result.rows);
}

// Aggregates
const count = await client.query(powql`count(${ident("User")})`);
if (count.kind === "scalar") {
  console.log(`Total users: ${count.value}`);
}

await client.close();
```

## Safe query composition

**Never build PowQL with template literals or string concatenation of untrusted values.** PowQL has its own injection class — the same risk as SQL injection.

Use the `powql` tagged template. Values are escaped as literals by default; wrap identifiers (table/column names) in `ident(...)`.

```typescript
import { powql, ident, escapeLiteral, escapeIdent } from "@zvndev/powdb-client";

// powql — recommended. Interpolations are escaped automatically.
const q = powql`${ident("User")} filter .city = ${city} and .age > ${age} { .name }`;

// Manual escaping — for when you need raw strings.
escapeLiteral("O\"Brien");  // → "\"O\\\"Brien\""
escapeIdent("User");        // → "User" (throws on invalid)
```

`escapeLiteral` accepts `string | number | bigint | boolean | null`. It rejects `NaN`/`Infinity`, `undefined`, objects, arrays, symbols, and `Date` — convert those yourself before passing them in.

### SQL composition (`sql`, `sqlIdent`, `escapeSqlLiteral`)

**The SQL frontend has no parameter binding.** `querySql`, `querySqlNative`, and `querySqlObjects` take a statement and nothing else: there is no `QuerySqlParams` wire frame, so `$N` placeholders cannot be bound on the SQL path. Prefer PowQL with `$N` parameters for anything built from untrusted input.

When you must build SQL, use the `sql` tagged template rather than concatenation. It escapes for PowDB's own SQL lexer: `'` is doubled and a backslash is escaped (PowDB's SQL lexer honours backslash escapes, unlike standard SQL). Identifiers are validated and then double-quoted, which is what lets a reserved word such as `order` or `group` name a table; quoted identifiers need a server on 0.23.0 or newer.

```typescript
import { sql, sqlIdent, escapeSqlLiteral, escapeSqlIdent } from "@zvndev/powdb-client";

const q = sql`SELECT name FROM ${sqlIdent("User")} WHERE name = ${userName}`;
await client.querySql(q);

escapeSqlLiteral("o'neil");   // → "'o''neil'"
escapeSqlIdent("User");       // → '"User"' (throws on anything else)
escapeSqlIdent("order");      // → '"order"' (a reserved word, usable once quoted)
```

Escaping is a weaker guarantee than binding: it depends on the value landing in a string or number position, and quoting a name makes it an identifier, never a keyword, so a column *type* in `CREATE TABLE` must not go through `sqlIdent`. Track the missing `QuerySqlParams` frame if you need real binding on the SQL path.

### Parameter binding (`$N`)

For the strongest separation between code and data, pass values as positional `$N` parameters instead of interpolating them. The server binds each placeholder at the **token level** — a string becomes a literal token, never interpolated text — so an injection-shaped value is inert and can never change the query's shape. Placeholders are 1-based (`?` is not a placeholder; `??` is the COALESCE operator).

```typescript
// Values are passed as the second argument, in $1, $2, … order.
await client.query("insert User { name := $1, email := $2, age := $3 }", [
  name,
  email,
  age,
]);

const r = await client.query("User filter .email = $1 { .name }", [email]);

// null binds PowQL null; a number binds as int when it is integral and inside
// the signed 64-bit range, float otherwise; bigint always binds as int.
await client.query("insert User { name := $1, age := $2 }", ["Dana", null]);
```

`QueryParam` is `string | number | bigint | boolean | null`. The params form sends the `QueryWithParams` (0x04) wire message and **requires powdb-server >= 0.4.7**. The plain `query(q)` and `query(q, { signal })` forms are unchanged.

## Multi-statement scripts (`execScript`)

`execScript` runs a whole `;`-separated PowQL script down one connection,
**pipelined**: statements are written back-to-back without waiting for the
previous reply, so a script of up to `maxInFlight` (64) statements costs one
round trip instead of N. A longer script slides that window forward as
replies arrive, which keeps the pipeline full without holding every encoded
statement in memory at once. Splitting is statement-aware with the exact semantics of the CLI's script
path — `;` inside `"..."` string literals or `#` comments never splits, and
empty statements are dropped. (The splitter is exported as
`splitStatements(script)` if you need it standalone.)

```typescript
const results = await client.execScript(`
  type User { required name: str, age: int };
  insert User { name := "Alice", age := 30 };  # seed; more to come
  insert User { name := "Bob;Bobby", age := 25 };
  count(User)
`);
// results: QueryResult[] in statement order — results[3].value === "2"
```

By default execution is **fail-fast**: the first failed statement rejects the
promise with a `PowDBScriptError` carrying `statementIndex`, the failing
`statement` text, and the successful `results` so far. Because dispatch is
pipelined, statements already on the wire when the error reply arrives still
execute server-side: up to one `maxInFlight` window past the failure, and the
whole script when it is shorter than the window. Use `transactional: true` if
you need all-or-nothing behavior. Do **not** embed
`begin`/`commit` in the script yourself: the trailing `commit` is already on
the wire when an error reply arrives, so it commits the partial work.

With `transactional: true`, `execScript` opens the transaction itself, waits
for every statement's reply, and only then sends `commit` — or `rollback` if
any statement failed — so no statement's effect survives a failure.
Transactional scripts may not contain their own `begin`/`commit`/`rollback`,
and the option is mutually exclusive with `continueOnError`. On failure the
`PowDBScriptError`'s `results` are the replies received before rollback —
their effects are not persisted.

```typescript
// Either every statement commits, or none do.
await client.execScript(seedScript, { transactional: true });
```

```typescript
import { isPowDBScriptError } from "@zvndev/powdb-client";

try {
  await client.execScript(script);
} catch (err) {
  if (isPowDBScriptError(err)) {
    console.error(`statement ${err.statementIndex} failed: ${err.statement}`);
    console.error(`${err.results.length} statements succeeded before it`);
  }
}
```

With `continueOnError: true`, every statement runs regardless of failures and
you get a dense per-statement outcome array instead of a throw:

```typescript
const outcomes = await client.execScript(script, { continueOnError: true });
for (const o of outcomes) {
  if (o.ok) console.log(o.result.kind);
  else console.warn(`failed: ${o.statement} — ${o.error.message}`);
}
```

`Pool.execScript(script, opts?)` does the same through a pool, checking out a
single connection for the whole script (so statement order — and
`transactional: true` — holds).

## Eager (pipelined) connect

`Client.connect` normally performs a blocking Connect→ConnectOk handshake, so
every fresh connection pays a protocol round trip before its first query.
With `eager: true` the promise resolves as soon as the socket is open and the
Connect frame is written; queries issued immediately are queued right behind
the Connect frame on the wire, and the server answers everything in order.
For connection-per-request callers this removes the handshake round trip
entirely:

```typescript
const client = await Client.connect({ host, port, eager: true });
// No extra round trip — this query rides directly behind the Connect frame.
const result = await client.query("count(User)");
```

If the handshake then fails (bad password, protocol mismatch), every queued
query rejects with the handshake error (`code: "auth_failed"`, etc.) and the
client closes. Two things to know:

- `client.serverVersion` is `""` until the ConnectOk arrives.
- `await client.ready()` waits for the handshake outcome explicitly — it
  resolves on ConnectOk and rejects with the handshake error. (For non-eager
  clients it has already settled by the time `connect` returns.)

## Experimental embedded sync protocol helpers

The client exposes experimental low-level helpers for the private authenticated
embedded-sync frames used by the in-progress replica product:

```typescript
client.on("sync", ({ operation, durationMs, ok, stale, repairAction }) => {
  metrics.histogram("powdb_sync_ms", durationMs, {
    operation,
    ok: String(ok),
    repairAction: repairAction ?? "error",
  });
});

const status = await client.syncStatus("replica-a");

if (status.repairAction === "pull" && status.lastAppliedLsn !== null) {
  const pull = await client.syncPull({
    replicaId: "replica-a",
    sinceLsn: status.lastAppliedLsn,
    maxUnits: 4096,
    maxBytes: 16n * 1024n * 1024n,
    databaseId: "0123456789abcdeffedcba9876543210",
    primaryGeneration: 1n,
    walFormatVersion: 1,
    catalogVersion: 1,
    segmentFormatVersion: 1,
  });

  // Apply `pull.units` with the embedded replica layer, then acknowledge.
  const lastUnit = pull.units.at(-1);
  if (lastUnit) {
    await client.syncAck({
      replicaId: "replica-a",
      appliedLsn: lastUnit.lsn,
      remoteLsn: pull.status.remoteLsn,
    });
  }
}
```

These methods are intentionally not a complete or stable
`@zvndev/powdb-sync` package. They expose the authenticated server
pull/status/ack protocol so the embedded replica layer can be built and tested
without hand-rolled frame code. Pin matching client/server versions while using
them; the stable product boundary will be the sync package. Servers must have
sync enabled and reject unauthenticated or `readonly` users.

## Authentication

For servers using the legacy shared password (`POWDB_PASSWORD`), pass
`password` alone. For servers with named users (multi-user mode), pass
`user` + `password`:

```typescript
const client = await Client.connect({
  host: "localhost",
  port: 5433,
  user: "alice",          // named user (multi-user mode)
  password: "s3cret",
});
```

Roles are enforced server-side: a `readonly` user's writes are rejected with
a `PowDBError` (`code: "query_failed"`, message containing `permission
denied`) — the connection stays usable for reads. A missing or wrong
`user`/`password` rejects the handshake with `code: "auth_failed"`.

Version matrix for multi-user mode:

| | Requirement |
|---|---|
| Client | ≥0.4.0 (adds the `user` option) |
| Server | ≥0.4.6 (enforces roles; 0.4.5 accepted usernames but did not enforce `readonly`) |

When `user` is omitted the Connect frame is byte-identical to the 0.3.x
client's, so legacy shared-password and no-auth servers work unchanged.

## Connection pooling

For multi-query workloads (web servers, batch jobs), use `Pool`:

```typescript
import { Pool } from "@zvndev/powdb-client";

const pool = new Pool({
  host: "localhost",
  port: 5433,
  max: 10,
});

// Acquire, use, release — or let `withClient` handle it.
const rows = await pool.withClient(async (client) => {
  const r = await client.query("User { .name }");
  return r.kind === "rows" ? r.rows : [];
});

await pool.close();
```

## TLS

```typescript
const client = await Client.connect({
  host: "db.example.com",
  port: 5433,
  tls: true,                        // system defaults
  // or: tls: { ca: fs.readFileSync("ca.pem") }
});
```

## Native typed results

Use `queryNative` when values must cross the wire without legacy string
rendering:

```typescript
const result = await client.queryNative(
  "Post filter .id = $1 { .id, .data, raw: .attachment }",
  [42],
);

if (result.kind === "rows") {
  const [id, data, raw] = result.rows[0];
  // id: number, or bigint outside JavaScript's safe integer range
  // data: recursively decoded JSON
  // raw: Uint8Array
}

const sqlResult = await client.querySqlNative(
  "SELECT data->'author' FROM Post WHERE id = 42",
);
```

Native results preserve each cell's actual type. Integers become `number` when
safe and `bigint` otherwise; floats and booleans remain primitives; `bytes`
become `Uint8Array`; UUIDs become canonical strings; datetimes remain epoch
microseconds as `bigint`; and PJ1 JSON is decoded recursively without a JSON
text round trip. Empty cells become `null`.

`queryNative` accepts the same `$N` parameter array and `AbortSignal` options
as `query`. `querySqlNative` is the corresponding SQL method. Neither method
silently replays a request through the legacy string protocol, because replay
would be unsafe for a mutation after an ambiguous response.

Legacy `query` and `querySql` keep their existing string result shapes for
wire compatibility.

### Fully lossless access with `queryNativeRaw`

`queryNative` is friendly, but its convenience conversion erases a few
storage-level distinctions: it maps every empty cell, JSON `null`, and even a
successful decode to a plain JavaScript `null`, and it drops the raw PJ1 bytes
that back a JSON value. When you need that fidelity, use `queryNativeRaw`, which
returns every cell as the raw `WireValue` tagged union straight off the wire:

```typescript
const raw = await client.queryNativeRaw(
  "Doc filter .id = $1 { .note, .missing, .data }",
  [1],
);

if (raw.kind === "rows") {
  const [note, missing, data] = raw.rows[0];
  // note:    { type: "str", value: "null" }   : the string "null"
  // missing: { type: "empty" }                : an absent value
  // data:    { type: "json", value: null, pj1: Uint8Array }  : a JSON null
}
```

Reach for `queryNativeRaw` when you need:

- **Storage-level identity**: telling an absent value (`{ type: "empty" }`)
  apart from the string `"null"` and a JSON `null`, all of which `queryNative`
  collapses to `null`.
- **Raw PJ1 bytes**: the `pj1: Uint8Array` on a `json` cell is the exact
  on-wire binary JSON, for byte-identical storage, hashing, or re-encoding.

It accepts the same `$N` parameter array and `AbortSignal` options as
`queryNative`. For ordinary reads, prefer `queryNative`.

### Null vs missing: which API sees what

The legacy string protocol renders an absent value, a JSON `null`, and the
string `"null"` as the identical string `null`. This is frozen wire behavior:
existing decoders depend on it, so it will not change. If your application
(or a driver you maintain) needs to tell these apart, migrate reads to
`queryNativeRaw`, which is the sanctioned lossless surface.

One engine-level caveat applies to every API, native included: extracting a
scalar with `->` (for example `.data->maybe->leaf`) collapses "path missing"
and "explicit JSON null at the leaf" into the same empty value before results
are produced. When that distinction matters, either project the enclosing
JSON value (a `json` cell preserves `null` exactly) or ask the engine with
`json_type(.data->maybe->leaf)`, which returns the string `"null"` for an
explicit JSON null and an empty value for a missing path.

## Schema-coerced rows

The legacy wire protocol serialises every value as a string. If you want JS
types back using a caller-supplied schema, call `queryTyped`:

```typescript
import { Client } from "@zvndev/powdb-client";

const client = await Client.connect({ host: "localhost", port: 5433 });

const rows = await client.queryTyped(
  "User { .id, .name, .age, .active, .created_at, .prefs }",
  {
    id: "int",        // number — or bigint if > Number.MAX_SAFE_INTEGER
    age: "int",
    active: "bool",
    created_at: "datetime",
    prefs: "json",    // parsed with JSON.parse into an object/array/scalar
    // columns not in the schema (like `name`) pass through as strings
  },
);

rows[0].age;         // typeof number
rows[0].created_at;  // instanceof Date
rows[0].prefs;       // parsed JSON value (object, array, or scalar)
```

Supported column types: `int` | `float` | `bool` | `str` | `datetime` | `uuid` | `json`.

`json` columns render as canonical JSON text on the wire (keys sorted
bytewise, no whitespace) and are parsed with `JSON.parse`. A JSON `null`
document decodes to `null`. Unlike the other typed columns, a parse failure
does not throw: it returns the raw string, so a malformed or non-canonical
cell can never turn a readable result into an exception (canonical server
output always parses, so this fallback is inert in normal use).

Bytes columns are intentionally unsupported by `queryTyped` because the
legacy wire format renders `<N bytes>`. Use `queryNative` for exact bytes.

## Object rows on the lossless path (`queryObjects`)

`queryTyped` coerces the legacy stringly-typed path with a caller-supplied
schema. `queryObjects` needs no schema: it runs on the **native** wire surface,
where the server states each cell's type, and returns objects keyed by column
name. It accepts `$N` parameters and an abort signal exactly like `query`.

```typescript
interface User {
  name: string;
  age: number;
  prefs: unknown;
}

const users = await client.queryObjects<User>(
  "User filter .age > $1 { .name, .age, .prefs }",
  [25],
);

users[0].age;    // number (bigint when outside the safe integer range)
users[0].prefs;  // recursively decoded JSON, not a string
```

`querySqlObjects<Row>(sql, opts?)` is the SQL counterpart. `queryTyped` is also
generic and takes parameters, so typed rows and injection-safe binding compose:

```typescript
const rows = await client.queryTyped<User>(
  "User filter .age > $1 { .name, .age }",
  { name: "str", age: "int" },
  [25],
);
```

The generic is an unchecked assertion about the query's shape, like a SQL
driver's row type: nothing validates it at runtime. Duplicate column names
collapse (last one wins), so alias them in the projection. A non-rows result
(a count, a write) throws `PowDBError(code="query_failed")`.

## Structured errors

Every error thrown by the client is a `PowDBError` with a stable `.code`:

```typescript
import { Client, PowDBError, isPowDBError } from "@zvndev/powdb-client";

try {
  await client.query("bogus");
} catch (err) {
  if (isPowDBError(err)) {
    switch (err.code) {
      case "connect_failed":
      case "timeout":
        // transient — safe to retry
        break;
      case "auth_failed":
      case "query_failed":
      case "protocol_error":
        // not transient — surface to the caller
        break;
      case "aborted":
        // caller asked to stop — never retry
        break;
    }
  }
}
```

The full taxonomy: `connect_failed`, `auth_failed`, `query_failed`,
`aborted`, `invalid_argument`, `size_exceeded`, `protocol_error`, `closed`,
`timeout`, `type_coercion_failed`.

`invalid_argument` means the call itself was unsendable: a `bigint` outside the
signed 64-bit range, a non-finite `number`, an unsupported parameter type, more
than 4096 parameters, or a frame larger than the 64 MB wire limit. It is raised
before anything is written, so the connection is untouched and every other
in-flight query is unaffected. Fix the call; never retry it.

`outcomeUnknown` is `true` when the request was written and no reply came
back (an abort, `destroy()` or a lost connection), so the server may or may
not have applied it. Never blindly retry a write that has it set (see
Cancellation below).

`wireErrorClass` carries the server's own numeric classification (see
`docs/errors.md`) when the error came from a server `Error` frame, so a driver
can branch on the class rather than on the message.

`execScript` failures throw `PowDBScriptError`, a `PowDBError` subclass whose
`code` mirrors the failing statement's error and which adds
`statementIndex`, `statement`, and `results` (see Multi-statement scripts
above). Narrow with `isPowDBScriptError(err)`.

## Polling watch

For simple change-polling (the server doesn't ship a subscription
protocol yet), `watch` re-runs a query on an interval and invokes a
callback with the latest rows:

```typescript
const handle = client.watch("User filter .active = true { .id, .name }", {
  intervalMs: 1000,
  onRows: (result) => {
    if (result.kind === "rows") {
      console.log(`${result.rows.length} active users`);
    }
  },
  onError: (err) => {
    console.error("watch error:", err);
  },
});

// ...later
handle.stop();
```

If a query takes longer than `intervalMs` the next tick is skipped rather
than piling up. The watcher does not keep the event loop alive on its own
(it uses `timer.unref()`).

## Observability

`Client` is an `EventEmitter`. Wire it into your logger or metrics
pipeline:

```typescript
client.on("query", ({ query, durationMs, ok, kind, error }) => {
  metrics.histogram("powdb_query_ms", durationMs, { ok: String(ok) });
});

client.on("close", ({ error }) => {
  if (error) logger.warn({ err: error }, "powdb connection lost");
});
```

Events:

| Event | Payload | Fires when |
|---|---|---|
| `query` | `{ query, durationMs, ok, kind?, error? }` | After every query completes (success or failure) |
| `sync` | `{ operation, replicaId, durationMs, ok, status?, stale?, repairAction?, units?, advanced?, error? }` | After every sync status/pull/ack request completes |
| `close` | `{ error: Error \| null }` | Exactly once per socket, on normal or error close |

## Cancellation

Pass an `AbortSignal` to cancel a query:

```typescript
import { isPowDBError } from "@zvndev/powdb-client";

const ctrl = new AbortController();
setTimeout(() => ctrl.abort(), 1000);

try {
  await client.query("slow_query(...)", { signal: ctrl.signal });
} catch (err) {
  if (isPowDBError(err) && err.code === "aborted") { /* cancelled */ }
}
```

Aborting always rejects with a `PowDBError` whose `code` is `"aborted"`,
whatever the reason was. The reason is preserved on `.cause`: a plain
`ctrl.abort()` leaves the `AbortError` `DOMException` there, and
`ctrl.abort(myError)` leaves `myError` there and puts its message in the
`PowDBError`'s own message. Branching on `err.code === "aborted"` is therefore
enough; read `err.cause` when you need the reason itself.

A signal that is already aborted rejects immediately and never enqueues the
query, matching `fetch()`.

By default the socket stays open. If the frame was already written, the server
still runs the query, replies, and the client discards that reply; if the query
was still waiting for room in the in-flight window, the frame is never written
at all. Either way every other in-flight query still receives its own result.

### Stopping the query on the server

The wire protocol has no cancel message. The one way to stop a statement the
server is already running is to close its connection: the server notices the
closed socket while the statement runs, stops it at its next cancellation
checkpoint, releases what it held, and never runs the requests pipelined
behind it. There are two ways to do that:

- `closeOnAbort: true` in `Client.connect` closes the connection whenever an
  abort lands on a request that was already written. Use a dedicated client
  (or a `Pool` client you then `pool.destroy`) for queries you may abort,
  because every other request on that connection fails with `closed`.
- `client.destroy(reason?)` closes the connection at once, without the
  graceful Disconnect handshake `close()` waits for. Every unanswered request
  rejects with `closed`, and the client is unusable afterwards.

```typescript
const ctrl = new AbortController();
const reporting = await Client.connect({ host: "127.0.0.1", port: 5433, closeOnAbort: true });
setTimeout(() => ctrl.abort(), 1000);
try {
  await reporting.query("slow_query(...)", { signal: ctrl.signal });
} catch (err) {
  // The server has stopped the query; `reporting` is closed.
}
```

### Was it applied? (`outcomeUnknown`)

A request that was written and never answered may or may not have run.
Every `PowDBError` carries `outcomeUnknown`: `true` when the request reached
the wire before the abort, the `destroy()` or the lost connection, `false` when
it never left the client. A read with `outcomeUnknown` is safe to send again.
A write is not: reconcile first (read the row back, or use your own idempotency
key), because it may already have been applied. The client never resends a
request by itself, and neither does `Pool`.

## API

### `Client.connect(options)`

Returns a `Promise<Client>`. Options:

| Option | Type | Default | Description |
|---|---|---|---|
| `host` | `string` | *(required)* | Server hostname or IP |
| `port` | `number` | *(required)* | Server port |
| `dbName` | `string` | `"default"` | Database name |
| `password` | `string \| null` | `null` | Password — shared (`POWDB_PASSWORD`) or the named user's |
| `user` | `string` | *(omitted)* | User name for multi-user servers (see Authentication above). Omit for shared-password / no-auth servers |
| `connectTimeoutMs` | `number` | `5000` | Connection timeout in milliseconds |
| `tls` | `boolean \| tls.ConnectionOptions` | `false` | Enable TLS; `true` uses system defaults, or pass a `tls.connect` options object |
| `eager` | `boolean` | `false` | Resolve as soon as the Connect frame is written instead of waiting for ConnectOk; queries pipeline behind the handshake (see Eager connect above) |
| `maxInFlight` | `number` | `64` | How many requests may be left unanswered on the wire at once. Beyond it, queries queue in the client instead of being written, so a burst of any size still completes in order. Encoded frame bytes are capped at 1 MiB in parallel (`MAX_IN_FLIGHT_BYTES`), which binds first for anything but small statements; a single frame larger than that still goes out on an empty window. Must be a positive integer |
| `closeOnAbort` | `boolean` | `false` | Close the connection when an abort lands on a request already written, so the server stops it (see Stopping the query on the server above). Every other request on the connection then fails with `closed` |

> **Multi-user servers:** requires client ≥0.4.0 (`user` option) and server
> ≥0.4.6 (enforced roles). See the version matrix under Authentication.

### `client.query(query, params?, opts?)`

Sends a PowQL query and returns a `Promise<QueryResult>`:

- `{ kind: "rows", columns: string[], rows: string[][] }` — for SELECT-like queries
- `{ kind: "scalar", value: string }` — for aggregates (`count`, `sum`, `avg`, etc.)
- `{ kind: "ok", affected: bigint }` — for mutations (`insert`, `update`, `delete`)

`params?: QueryParam[]` — positional values bound to `$1`, `$2`, … placeholders (see Parameter binding above; requires server ≥0.4.7). When omitted, the plain query path is used. The legacy two-argument `query(q, { signal })` form is still accepted — an array second argument is treated as params, an object as options.

`opts.signal?: AbortSignal` — aborts the returned promise (see Cancellation above).

Throws a `PowDBError` (see Structured errors above) on any failure.

### `client.querySql(query, opts?)`

Runs a statement through the server's **SQL frontend** and returns a
`Promise<QueryResult>` — the same result shape as `query()`. The plain
`query()` method stays PowQL for wire compatibility; `querySql()` sends the
dedicated `QuerySql` wire message. Requires server ≥0.5.0 (the SQL frontend was
added in 0.5.0); see `docs/SQL.md` for the supported subset. `opts.signal?:
AbortSignal` cancels the query (see Cancellation above).

```typescript
const result = await client.querySql("SELECT name, age FROM User WHERE age > 27");
```

### `client.queryNative(query, params?, opts?)`

Runs PowQL through the native typed wire surface and returns a
`Promise<NativeQueryResult>`. Row and scalar cells retain their actual types,
including exact bytes and recursively decoded JSON. Parameters and abort
options match `query()`. The method does not replay through the legacy string
surface.

### `client.queryNativeRaw(query, params?, opts?)`

Like `queryNative`, but returns every cell as the raw `WireValue` tagged union
(`Promise<RawNativeQueryResult>`) with no conversion to `NativeValue`. Use it
for storage-level identity (Empty vs `"null"` vs a JSON null) or the raw PJ1
bytes of a JSON cell (`pj1`). Parameters and abort options match `queryNative`.

### `client.querySqlNative(query, opts?)`

Runs SQL through the native typed wire surface and returns a
`Promise<NativeQueryResult>`. It has the same no-replay guarantee as
`queryNative()`.

### `client.queryTyped<Row>(query, schema, params?, opts?)`

Like `query()`, but coerces each row's string values to JS types using the
supplied schema and returns `Promise<Row[]>` (`TypedRow[]` when no generic is
given). Accepts positional `$N` parameters in the same third-argument position
as `query()`, so typed rows and parameter binding compose. The legacy
`queryTyped(q, schema, { signal })` form still works. See Schema-coerced rows
above.

### `client.queryObjects<Row>(query, params?, opts?)`

Runs PowQL on the lossless native surface and returns object rows keyed by
column name (`Promise<Row[]>`, default `NativeRow[]`). No schema needed.
Parameters and abort options match `query()`. Throws
`PowDBError(code="query_failed")` if the result is not rows-shaped.

### `client.querySqlObjects<Row>(query, opts?)`

SQL counterpart of `queryObjects`. The SQL path cannot bind parameters: build
statements with the `sql` tagged template (see SQL composition above).

### `client.execScript(script, opts?)`

Splits `script` into statements (statement-aware — see Multi-statement
scripts above) and executes them all down this connection, pipelined.
Returns `Promise<QueryResult[]>` in statement order; rejects with a
`PowDBScriptError` on the first failed statement. With
`opts.transactional: true`, runs the whole script atomically (commit only
after every reply; rollback on any failure; embedded
`begin`/`commit`/`rollback` rejected; mutually exclusive with
`continueOnError`). With `opts.continueOnError: true`, returns
`Promise<ScriptStatementOutcome[]>` (`{ statement, ok: true, result }` or
`{ statement, ok: false, error }`) and never rejects for statement failures.
`opts.signal?: AbortSignal` aborts the remaining statements.

### `client.ready()`

Resolves once the Connect→ConnectOk handshake has completed; rejects with
the handshake error if it failed. Only interesting for eager connects — for
default connects it has settled before `Client.connect` returns.

### `client.watch(query, options)`

Re-runs `query` every `intervalMs` and passes each `QueryResult` to
`onRows`. Returns `{ stop(): void }`. See Polling watch above.

### `client.on("query", handler)` / `client.on("close", handler)`

`Client` extends `EventEmitter`. See Observability above.

### `client.close()`

Sends a disconnect message and closes the TCP socket.

### `client.destroy(reason?)`

Closes the socket at once without the Disconnect handshake, so the server
stops whatever this connection is running. Every unanswered request rejects
with `closed` (and `outcomeUnknown: true` if it was already written). Safe to
call more than once; `close()` after it resolves immediately.

### `client.serverVersion`

The PowDB server version string (e.g., `"0.4.4"`). On connect, the client warns once per `host:port` if the server's major version differs from the client's. For an eager connect this is `""` until the ConnectOk arrives (await `client.ready()` to guarantee it is populated).

### `Pool` (class)

Constructor options extend `ClientOptions` with:

| Option | Type | Default | Description |
|---|---|---|---|
| `max` | `number` | `10` | Maximum concurrent connections |
| `acquireTimeoutMs` | `number` | `30000` | How long `acquire()` waits before rejecting (pass `0` to disable) |
| `connectRetries` | `number` | `3` | How many times to retry transient connect failures before giving up (set `0` to disable) |
| `connectBackoffMs` | `number` | `100` | Initial delay between connect retries; doubles each attempt |
| `connectMaxBackoffMs` | `number` | `2000` | Cap on the exponential backoff |

Methods: `acquire()`, `release(client)`, `destroy(client)`, `withClient(fn)`, `execScript(script, opts?)`, `close()`.
Getters: `size`, `idle`, `closed`.

### Safety helpers

- `powql` — tagged template; escapes literals, validates identifiers
- `ident(name)` — wrap a string so `powql` treats it as an identifier
- `escapeLiteral(value)` — render a JS value as a PowQL literal
- `escapeIdent(name)` — validate an identifier (throws `TypeError` on invalid)
- `sql`: tagged template for the SQL frontend; escapes literals, quotes identifiers
- `sqlIdent(name)`: wrap a string so `sql` treats it as a SQL identifier
- `escapeSqlLiteral(value)`: render a JS value as a PowDB SQL literal
- `escapeSqlIdent(name)`: validate a SQL identifier and return it double-quoted (throws `TypeError` on invalid)
- `splitStatements(script)` — the statement-aware script splitter used by `execScript`

## Limits

The client enforces the same frame limits as the server and throws on violation:

- `MAX_PAYLOAD_SIZE` — 64 MiB per frame
- `MAX_ROWS` — 10,000,000 rows per result
- `MAX_COLUMNS` — 4,096 columns per result
- `MAX_RESULT_CELLS`: 2,000,000 cells (rows x columns) per result frame. This
  caps how much heap a server-declared result shape can force the client to
  allocate: a cell is only 4 bytes on the wire but costs far more as a JS
  value, so without the cap a ~40 MB frame could expand to roughly 1.9 GB. Page
  larger results with `limit`/`offset`.

It also bounds what it leaves unanswered on the wire, so a burst cannot
overrun a server's read-ahead budget (128 frames and 1 MiB while a query is
running). A server on 0.28.0 or newer pauses reading when it reaches either
cap; an older one cancelled the running query and closed the connection with
no Error frame.

- `DEFAULT_MAX_IN_FLIGHT`: 64 unanswered request frames (see `maxInFlight`)
- `MAX_IN_FLIGHT_BYTES`: 1 MiB of unanswered request frames

## Requirements

- Node.js 18+ (uses `node:net`, `node:tls`)
- A running PowDB server (`cargo run --release -p powdb-server`)

For local development, `npm test` and `npm run test:pool` start a disposable
PowDB server automatically when `POWDB_PORT` is not set. Set `POWDB_HOST` and
`POWDB_PORT` to run those tests against an existing server. The disposable
test server binds `--port 0` and publishes the actual OS-assigned port through
the server's `--port-file`, so parallel test runs do not race over a probed
"free" port. Set `POWDB_SERVER_BIN=/absolute/path/to/powdb-server` to make the
harness run an already-built server binary instead of invoking
`cargo run --release -p powdb-server`.

## License

MIT

# PowQL for Driver and ORM Implementers

This is the stable mapping surface for building a database driver or ORM adapter
on PowDB, over either the binary wire protocol or the embedded Node addon. It
tells you the frame layout, the sanctioned lossless result surface, how an ORM's
query builder should lower to PowQL, the null semantics you must surface, the
`explain` contract, the admission and error behavior a driver has to expose, and
the compatibility guarantees you can build on. You should not have to
reverse-engineer any of this from `--help`.

Related references:

- [PowQL language reference](../POWQL.md): the query language you generate.
- [SQL frontend](../SQL.md): the supported SQL subset, if you target SQL instead.
- [`@zvndev/powdb-client` README](../../clients/ts/README.md): the reference wire client.
- [`@zvndev/powdb-embedded` README](../../bindings/node/README.md): the reference in-process addon.

This document is versioned with the workspace. See [Versioning](#versioning) for
the compatibility doctrine.

---

## 1. Wire protocol essentials

PowDB speaks its own binary protocol over TCP (or TLS, or a Unix domain socket).
It is not Postgres- or MySQL-compatible; do not attempt to bolt a foreign wire
protocol onto it.

### Frame layout

Every message is one frame:

```
[type:u8][flags:u8][len:u32 LE][payload:len bytes]
```

- `type` is the message tag (tables below).
- `flags` is currently always `0` and reserved for future additive use: read
  it, do not assume it stays zero forever, but no flag bit is defined today.
- `len` is the payload length in bytes, little-endian. The whole frame is
  `6 + len` bytes.

A string inside a payload is length-prefixed:

```
[len:u32 LE][utf-8 bytes]
```

Frames arrive strictly FIFO: one response frame per request frame, in the order
you sent them. This is what makes request pipelining safe: you may write N
request frames back-to-back and read N response frames in the same order.

Size limits enforced on decode (a driver should enforce the same):

| Limit | Value |
|---|---|
| Max payload per frame | 64 MiB |
| Max rows per result frame | 10,000,000 |
| Max columns per result | 4,096 |
| Max bound parameters per request | 4,096 |

### Handshake: Connect / ConnectOk

Open with a `Connect` (`0x01`) frame, receive `ConnectOk` (`0x02`) or `Error`
(`0x0A`).

`Connect` payload, in order:

1. `db_name`: length-prefixed string.
2. `password`: length-prefixed string. Length `0` means "no password".
   Omitting the field entirely (payload ends after `db_name`) also means none.
3. `username`: length-prefixed string, appended after the password. Length `0`
   or an absent field means "no username".
4. `hello`: the protocol negotiation block, since v0.22.0. Optional; see
   [Protocol version negotiation](#protocol-version-negotiation).

The password and username fields are append-only extensions: a client that
sends only `db_name` + `password` is byte-identical to the pre-username frame,
and a client that sends only `db_name` is the oldest shape. Send `username`
only for named-user (multi-user) auth; omit it for shared-password or open
servers.

`ConnectOk` payload is a length-prefixed `version` string (the server's semver,
e.g. `"0.22.0"`), optionally followed by the server's hello block. The hello
block, when present, is `HELLO_MAGIC` (`0x50574831`, u32 LE), then the
negotiated `protocol`, `min_protocol`, `max_protocol` and `catalog_version`
(u16 LE each), then the negotiated feature list.

The whole payload after `db_name` is bounded by a 4 KiB pre-auth limit, so keep
the hello small.

#### What `ConnectOk` does not tell you

Those are all the fields there are. Two things a driver might reasonably expect
to learn from a successful handshake are not on the wire at all, and both are
worth surfacing to your users as a caveat rather than silently assuming:

- **A password you sent may have been ignored.** A server with no shared
  password and no user store authenticates every peer, and never examines the
  credential. It logs one warning at startup (`no password configured: all
  connections will be accepted without authentication`) and nothing per
  connection. `ConnectOk` carries no field saying whether the credential was
  checked, so a client that believes it is authenticating against a secured
  server, and is not, gets an indistinguishable reply. Verify the server's
  configuration out of band; do not infer it from a successful CONNECT.
- **A database name you sent may have been ignored.** A server that is not
  pinned to a name (`--db-name` / `POWDB_DB_NAME` unset) serves one global
  database and accepts any `db_name`. It warns **once per process**, not once
  per connection (`client requested a named database but this server serves a
  single global database; name ignored`), so the second and every later client
  to send a wrong name produces no signal anywhere. `ConnectOk` does not echo
  the name back. Only a server that *is* pinned refuses a mismatch, with
  `unknown database '<x>'; this server serves '<y>'` and error class 6.

Both are gaps in the protocol rather than in any client. Closing either one
needs a new appended field and a negotiated feature; until then, a driver
cannot detect either case.

### Protocol version negotiation

**Read this before implementing anything else.** It is the contract every
later release extends, and it is the only place a version disagreement is
allowed to surface. A driver that skips it still works today, but it discovers
every future addition as an unknown message tag in the middle of a session,
which is the worst possible time.

#### The hello blocks

The client's hello is appended to `Connect` after the `username` field. Because
it sits after `username` positionally, **a client that sends a hello must write
the `username` field even when it is empty** (length `0`).

```
[magic:u32 LE = 0x50574831]   wire bytes 31 48 57 50
[min_protocol:u16 LE]         oldest version this client speaks
[max_protocol:u16 LE]         newest version this client speaks
[catalog_version:u16 LE]      highest catalog format this client can read; 0 = not stated
[feature_count:u16 LE]
[feature_name:len-prefixed string] * feature_count
```

The server's hello is appended to `ConnectOk` after the `version` string:

```
[magic:u32 LE = 0x50574831]   wire bytes 31 48 57 50
[protocol:u16 LE]             the NEGOTIATED version, in use for this session
[min_protocol:u16 LE]         oldest version this server speaks
[max_protocol:u16 LE]         newest version this server speaks
[catalog_version:u16 LE]      highest catalog format this server writes; 0 = not stated
[feature_count:u16 LE]
[feature_name:len-prefixed string] * feature_count
```

The server's feature list is the **agreed set**: the intersection of what the
client claimed and what the server implements. A feature absent from that list
must not be used on this connection, whatever either side supports in the
abstract.

Limits a decoder must enforce: at most 64 feature names, each at most 64 bytes.

#### Protocol versions

| Version | Meaning |
|---|---|
| `1` | The implicit legacy protocol. Every release through v0.21.0. |
| `2` | Negotiated handshake, introduced in v0.22.0. |

A peer that sends **no hello block** is protocol `1` by definition. This is
what makes the change backward compatible in both directions:

- A **pre-v0.22.0 client** sends a `Connect` with no hello. A v0.22.0 server
  negotiates protocol `1`, agrees to no named features, and answers with a
  `ConnectOk` whose payload is byte-identical to the old one. Nothing breaks.
- A **v0.22.0 client** against a **pre-v0.22.0 server** sends its hello; the
  old server reads the fields it knows and ignores the trailing bytes, then
  answers a bare `ConnectOk`. The client sees no hello in the reply and treats
  the server as protocol `1`.

There is no forced upgrade order. Upgrade either side first.

#### The negotiation rule

The server computes, from the client's stated range `[cmin, cmax]` and its own
`[smin, smax]`:

- `cmax < cmin` → refuse: malformed range.
- `cmax < smin` → refuse: the client is too old (**upgrade the client**).
- `cmin > smax` → refuse: the client is too new (**upgrade the server**).
- otherwise → negotiated version is `min(cmax, smax)`.

A refusal is an `Error` (`0x0A`) frame carrying error class `10`
(`ProtocolVersion`, see [Section 6](#6-error-taxonomy)), sent **instead of**
`ConnectOk`, after which the server closes the connection. It is a hard
guarantee that this is the only point at which a version mismatch appears: once
`ConnectOk` has been sent, no later frame can fail for version reasons.

#### What a driver must check on the reply

On receiving `ConnectOk`, before issuing any query:

1. If there is no hello block, treat the server as protocol `1` with no
   features and no stated catalog version.
2. If the negotiated `protocol` is below the minimum your driver needs, fail
   the handshake with a typed version error. Do not connect and hope.
3. If any feature your driver requires is absent from the agreed set, fail the
   handshake and name the missing feature.
4. If the server's `catalog_version` is non-zero and higher than the highest
   catalog format your driver can read, fail the handshake: you cannot read a
   format from the future. A `catalog_version` of `0` on either side skips this
   check.

The reference TypeScript client does exactly this in `Client.connect`, driven
by one exported descriptor:

```ts
import { CLIENT_CAPABILITIES, PROTOCOL_VERSION_NEGOTIATED, WIRE_FEATURE }
  from "@zvndev/powdb-client";

// Optional: refuse anything that cannot serve what you depend on.
const client = await Client.connect({
  host, port,
  requireProtocolVersion: PROTOCOL_VERSION_NEGOTIATED,
  requireFeatures: [WIRE_FEATURE.nativeTyped],
});

client.protocolVersion;                    // negotiated version
client.hasFeature(WIRE_FEATURE.sql);       // agreed-set membership
client.serverHello.catalogVersion;         // the server's catalog format
```

Both requirements default to "accept a legacy server", so the client stays
backward compatible unless you opt in. `CLIENT_CAPABILITIES.catalogVersion` is
the client's catalog ceiling; it is the single source of truth, and
`SUPPORTED_CATALOG_VERSION` is now derived from it rather than declared
separately.

#### Named features

| Name | Covers |
|---|---|
| `params` | Positional `$N` binding (`0x04` / `0x14`) |
| `sql` | SQL request frames (`0x05` / `0x15`) |
| `native-typed` | Native typed frames (`0x13`-`0x17`) |
| `error-class` | The trailing error-class byte on `Error` payloads |
| `sync` | Private replica sync frames (`0x20`-`0x25`) |
| `entity-links` | PowQL entity links and relationship traversal |
| `nested-projection` | PowQL nested projections |

Names are wire-stable: they are never renamed or reused, and only appended to.

#### Extending this later

The design exists so that no future addition needs another breaking handshake
change. Two extension points, both already exercised by tests:

- **A new capability is a new feature name.** Add it to your list; peers that
  do not know it simply do not intersect on it. No version bump required.
- **A new hello field is appended after the feature list.** Both decoders stop
  reading after the feature list and ignore whatever follows, so an older peer
  reads a newer peer's hello without error. Only bump the protocol version when
  the *meaning* of an existing frame changes, which the additive-only rule at
  the end of this document is meant to prevent.

Because the block is introduced by the four-byte magic, trailing bytes that are
not a hello are rejected outright rather than misparsed.

#### Conformance vectors

`crates/server/tests/wire_vectors/handshake.txt` holds the exact bytes of every
handshake frame, in hex, generated from the server's own encoder. Point your
decoder at it: each `frame` record must decode to the fields described above and
re-encode to the same bytes.

```
frame   <name> <hex>    one complete wire frame, header included
framealt <name> <hex>   a byte shape the current release never emits but every
                        decoder must still accept (what an older client writes)
feature <name>          a wire feature name, in server order
class   <name> <byte>   an error class and its wire byte
```

The `framealt` records matter as much as the `frame` ones. Optional trailing
fields may be **omitted entirely or written as an empty string**, and both mean
absent, so a decoder that only ever sees the current release's output will
mis-handle a real older client. Decode by "is there anything left in the
payload", never by a fixed field count.

The reference TypeScript client is checked against this file on every CI run,
which is the only thing keeping two independently written implementations of
the same format in agreement. A driver in any language can use it the same way.

### Request and result frames

| Tag | Name | Direction | Payload |
|---|---|---|---|
| `0x01` | Connect | → | db_name, password?, username?, hello? |
| `0x02` | ConnectOk | ← | version string, hello? |
| `0x03` | Query | → | PowQL string |
| `0x04` | QueryWithParams | → | PowQL string + params (see below) |
| `0x05` | QuerySql | → | SQL string |
| `0x07` | ResultRows | ← | string-typed rows (legacy) |
| `0x08` | ResultScalar | ← | one string value (legacy) |
| `0x09` | ResultOk | ← | `affected:u64 LE` |
| `0x0A` | Error | ← | message string |
| `0x0B` | ResultMessage | ← | status message string (DDL etc.) |
| `0x10` | Disconnect | → | (empty) |
| `0x11` / `0x12` | Ping / Pong | ↔ | (empty) |
| `0x13` | QueryNative | → | PowQL string |
| `0x14` | QueryWithParamsNative | → | PowQL string + params |
| `0x15` | QuerySqlNative | → | SQL string |
| `0x16` | ResultRowsNative | ← | typed rows (see below) |
| `0x17` | ResultScalarNative | ← | one typed value |

A request tag has a fixed response family: `0x03`/`0x04`/`0x05` answer with a
legacy result (`0x07`/`0x08`/`0x09`/`0x0A`/`0x0B`); `0x13`/`0x14`/`0x15` answer
with a native result (`0x16`/`0x17`/`0x09`/`0x0A`/`0x0B`). A mutation answers
`ResultOk`, DDL answers `ResultMessage`, an aggregate answers a scalar, a
rows-returning query answers rows, and any failure answers `Error`.

Tags in the `0x20`–`0x25` range are private, authenticated sync-protocol frames
for the embedded replica product. They are not part of the stable driver
surface; ignore them unless you are building the replica layer.

### The legacy result frames are string-typed and FROZEN

`ResultRows` (`0x07`) and `ResultScalar` (`0x08`) render every cell as a
length-prefixed string using the engine's `to_wire_string` rendering. This is
lossy by construction, and it will not change: existing ORM drivers depend on
the exact bytes, and a golden byte-identity test pins the frame. State this
plainly to your users:

- **Bytes** render as the placeholder `<N bytes>` (the raw bytes are not
  recoverable from the legacy frame).
- **An absent value (Empty), a JSON `null`, and the string `"null"` all render
  as the identical string `null`.** A legacy-frame decoder cannot tell these
  three apart. This is not a bug to work around on the legacy frame; it is the
  reason the native frames exist.
- Integers render as decimal strings, UUIDs as canonical `8-4-4-4-12` hex, JSON
  as canonical JSON text (keys sorted bytewise, no whitespace).

If your ORM needs any distinction the string rendering erases, use the native
typed frames below. Do not try to retrofit types onto the legacy frame.

### The native typed frames are the sanctioned lossless surface

`ResultRowsNative` (`0x16`) and `ResultScalarNative` (`0x17`) preserve each
cell's storage type. This is the surface a correct driver should build on.

**`ResultRowsNative` payload:**

```
[col_count:u16 LE]
[col_name:string] × col_count      -- strict UTF-8
[row_count:u32 LE]
[cell] × (row_count × col_count)   -- row-major
```

**`ResultScalarNative` payload:** a single `[cell]`.

**Cell format:**

```
[type_id:u8][body_len:u32 LE][body:body_len bytes]
```

The nine `type_id` values and their exact body encodings:

| type_id | Type | Body |
|---|---|---|
| `0` | Empty | length `0`, no bytes: an absent value |
| `1` | Int | 8 bytes, LE `i64` |
| `2` | Float | 8 bytes, LE `f64` (IEEE 754) |
| `3` | Bool | 1 byte, `0` or `1` (any other byte is a decode error) |
| `4` | Str | `body_len` bytes of UTF-8 (strict; invalid UTF-8 is a decode error) |
| `5` | DateTime | 8 bytes, LE `i64`, microseconds since the Unix epoch |
| `6` | Uuid | exactly 16 bytes |
| `7` | Bytes | `body_len` raw bytes, verbatim |
| `8` | Json | `body_len` bytes of canonical PJ1 (binary JSON), validated on decode |

`Empty` (`type_id 0`) is the null/absent cell and is distinct from a `Json`
cell whose value is JSON `null`. Preserve that distinction: it is the whole
point of the native frame (see [Null semantics](#3-null-semantics)).

A `Json` cell body is canonical PJ1, not JSON text. A driver may decode it to a
native value, but should also expose the raw PJ1 bytes: they are the exact
on-wire binary form, useful for byte-identical storage, hashing, or
re-encoding, and they carry JSON-internal integers beyond a host language's
safe-integer range that a decode to floats would lose. The reference client
exposes both (`value` plus `pj1`) on its `WireValue` JSON variant.

Decoders reject malformed cells: a wrong `body_len` for a fixed-width type,
invalid UTF-8 in a string, an out-of-range boolean, invalid PJ1, an unknown
`type_id`, or trailing bytes after the declared payload all fail rather than
silently truncating.

### Parameterized request frames

`QueryWithParams` (`0x04`) and `QueryWithParamsNative` (`0x14`) carry positional
`$N` parameters. Payload:

```
[query:string]
[param_count:u16 LE]
[param] × param_count
```

Each param is a 1-byte tag plus a body:

| tag | Type | Body |
|---|---|---|
| `0` | Null | (none): binds PowQL `null` |
| `1` | Int | 8 bytes, LE `i64` |
| `2` | Float | 8 bytes, LE `f64` |
| `3` | Bool | 1 byte |
| `4` | Str | length-prefixed UTF-8 |

**Parameters can carry only these five types: null, int, float, bool, string.**
There is no parameter tag for bytes, UUID, datetime, or a JSON document. Bind a
datetime as its integer microseconds (tag `1`); bind a JSON document as its text
string (tag `4`) and let the column validate and canonicalize it. The server
binds each `$N` at the **token level**: the value is substituted as a literal
token before parsing: so an injection-shaped string is inert data and can never
change the query's shape. A `$N` with no matching argument, or a `$0`, is a
clean parse error. `$` placeholders are 1-based; `?` is not a placeholder and
`??` is the coalesce operator.

### Error frames

`Error` (`0x0A`) carries a length-prefixed human-readable message string,
optionally followed by exactly one **error-class byte**. Read the string by its
length prefix and treat a single trailing byte as the class; a payload with no
trailing byte came from a server that predates the class (v0.17.0). Unknown
class values must be treated as `0` (internal). See
[Error taxonomy](#6-error-taxonomy) for the message families you may match on
and [errors.md](../errors.md) for the full class list.

---

## 2. Mapping an ORM query builder to PowQL

PowQL is a left-to-right pipeline: `Table [distinct] [filter …] [group … [having
…]] [order …] [limit …] [offset …] { projection }`. Map your builder's clauses
onto that shape. Everything below is verified against the language reference;
see [POWQL.md](../POWQL.md) for the full grammar.

### Fields, filters, ordering, grouping

- **Field reference** is dot-prefixed: `.name`, `.age`. Over a join, qualify
  with the alias: `u.name`, `o.total`.
- **filter** takes a boolean expression: `Table filter .age > 25 and .status =
  "active"`. Comparison operators are `= != < > <= >=`; logical `and or not`;
  plus `in (...)`, `not in (...)`, `between … and …`, `like`, `is null`, `is
  not null`, and `??` (coalesce).
- **order** takes one or more keys with optional `asc`/`desc`: `order .age desc,
  .name asc`.
- **group / having** aggregate per key: `group .status having count(.name) > 5 {
  .status, n: count(.name) }`.
- **projection** is `{ ... }` with optional aliases and computed expressions:
  `{ full_name: .name, double_age: .age * 2 }`.

String literals use double quotes. Assignment (insert/update/upsert) uses `:=`,
not `=`. A keyword used as an identifier must be backtick-quoted (`` `order`
``); a dotted field reference like `.order` bypasses keyword lookup. In SQL the
same job is done by double-quoting (`"order"`), which the SQL frontend has read
as an identifier since 0.23.0 and does not case-fold.

#### Escaping a string literal

PowQL's escape set is exactly `\"`, `\\`, `\n`, `\t`, `\r`, `\0` and
`\uXXXX` (four hex digits). The SQL frontend's is the same plus `\'`, because
SQL strings are single-quoted; the two are otherwise identical, and the SQL set
applies to a double-quoted identifier as well as to a string. **Any other escape
is a parse error** in both languages. Until
this release an unrecognized escape silently dropped its backslash, so `"a\Ab"`
became `aAb` and a quoted SQL identifier `"i\d"` resolved to `id`. A generator
that escapes only the quote character was producing text that meant something
else; escape the backslash too.

One consequence worth stating to your users: a `bytes` literal is written with a
doubled backslash (`"\\x0a"`), which was always the only spelling that worked
and is now the only spelling that parses.

#### Escaping a LIKE pattern (`startsWith`, `endsWith`, `contains`)

A backslash is the LIKE escape character, the PostgreSQL convention: escape
every `%`, `_` and backslash in the user's value with a backslash, then add the
wildcards. `startsWith: "px_"` becomes the pattern `px\_%`, which matches
`px_a` and not `pxza`. Bound as a `$1` parameter the pattern goes over as-is;
inlined as a literal it takes the string escape on top, `"px\\_%"`. A
backslash that escapes anything else is refused, so never pass unescaped user
text as a pattern. Through v0.29.2 there was no escape character at all and an
escaped pattern silently matched nothing; against such a server, refuse a
value containing `%`, `_` or a backslash instead of sending a pattern.

#### Two values that do not survive a round trip

- **Negative zero.** A binder that tags an integral number as `int` loses the
  sign of `-0`: it binds as `0`. The reference client does exactly this, because
  `-0` is integral and in range. If a caller needs `-0.0` preserved, it must
  reach the engine as a float.
- **A lone surrogate.** A JavaScript string can hold an unpaired surrogate
  (`"\uD800"`); UTF-8 cannot. The reference client encodes with the platform's
  lossy UTF-8 conversion, so the surrogate is replaced with U+FFFD and **sent**,
  not refused. On the server side the two frame families differ: the legacy
  `Query` / `QueryWithParams` frames decode with a lossy conversion and also
  replace, while the native `0x13`-`0x17` frames reject invalid UTF-8 with
  `invalid UTF-8 in <field>`. A driver in a language with well-formed strings
  will never produce this; one in a language without them should decide
  deliberately whether to refuse or replace, and say which. Note the *literal*
  path is stricter than the parameter path: a `\uD800` escape written into
  query text is a lex error, because the four digits must name a Unicode
  character and a surrogate is not one.

#### Equality is type-strict; range comparison coerces numerically

The comparison operators split into two coercion regimes, and a driver's
query generator must bind literals with this in mind:

- **`=` and `!=` compare values type-strictly.** `Int(7)`, `Float(7.0)`, and
  `Str("7")` are three different values; comparing across types is simply
  `false` (never an error). One softening applies to stored columns only: an
  int literal against a `float` column is widened to float before comparing
  (`.price = 7` matches `7.0`), because the widening is lossless. The reverse
  does not hold (`.qty = 7.0` against an `int` column matches nothing), and
  strings never compare equal to numbers anywhere.
- **`< > <= >=` and `between` coerce numerically.** Int and float compare by
  promoting the int to a float (monotonic even above 2^53, though promotion
  can lose precision there), against both stored columns and JSON leaves.

JSON path leaves get no schema softening: the extracted scalar keeps the exact
type in the document (a JSON `7` is int, a JSON `7.0` is float; PJ1 preserves
the distinction), and `=` compares it strictly. `.data->g = 7` does NOT match
a document holding `{"g": 7.0}`; `.data->g = 7.0` does. This is the case most
likely to bite an ORM whose language conflates int and float (JavaScript): a
driver binding a JS number against a JSON leaf must decide intentionally
whether to emit `7` or `7.0`, ideally by round-tripping the type it wrote.

The practical rule: bind every literal in the type actually stored. For
stored columns the declared type is authoritative; for JSON leaves the
document's own scalar type is. Convert stringly-typed user input before
binding rather than relying on the engine to coerce, because under `=` it
will not.

### JSON path operator `->`

For a `json` column, `->` walks into the document by object key or array index
and binds tighter than every other operator:

```
Post { author: .data->author->name }     # object key
Post { first: .data->tags->0 }            # array index (0-based)
Post filter .data->views > 10             # extract, then compare
Post order .data->score desc
Post group .data->author->name { author: .data->author->name, views: sum(.data->views) }
```

`->` works in filters, order keys, group keys, projections, and aggregate
arguments: everywhere an expression is allowed. A key that is not a bare
identifier is written as a double-quoted string: `.data->"has spaces!"`.

### Index DDL, including expression indexes

Map your schema/migration layer to these:

```
alter User add index .email                     # column index
alter User add unique .email                    # unique column index
alter Post add index (.data->author->name)      # expression (JSON path) index
alter Post add unique (.data->external_id)      # unique expression index
alter Post drop index (.data->author->name)
```

Parentheses are required for a path index and are reserved for that syntax.
`add index`/`add unique` accept `if not exists`; `drop index` accepts `if
exists`. `drop index` removes any of them, column or path
(`alter User drop index .email`), so a migration layer can model every index
as reversible. Dropping a unique column index also drops the uniqueness it
enforced, and the one on a link's target key is refused until the link is
dropped. Point lookups and range filters use an index automatically: there is
no hint syntax. Expression indexes cover equality, range, and ordered
`order path limit K` scans.

### Entity links (relationship traversal)

**As of v0.19**, PowQL has declared relationships: an ORM's `belongsTo` /
`hasMany` metadata can lower to a link declaration once, and its relation
reads can lower to a traversal instead of a hand-written join. Links are
read-only naming metadata over columns that already exist: no new storage, no
write-time enforcement. See the
[Entity Links section of POWQL.md](../POWQL.md#entity-links-relationship-traversal)
for the full language treatment; this section covers what a driver must know.

**Declaration DDL.** Two accepted spellings, both meaning
`Owner.local_key = Target.target_key`:

```
link Order.user -> User on user_id = id
alter Order add link user -> User on user_id = id
```

Declaring a link validates that both types and both columns exist and that the
name does not collide with a column or an existing link on the owner. There is
no `if not exists` form for links (redeclaring is an error), and there is no
drop-link statement yet, so a migration layer must model links as create-only,
like column indexes. While a link exists, dropping the table or column it
references is refused: the reply names the embedded `Catalog::drop_link` API,
because PowQL has no statement that removes a link. The DDL reply is an
ordinary `ResultMessage`: `link '<name>' added to '<owner>'`.

**Cardinality is derived, not declared, and not stored.** A link is **to-one**
whenever `target_key` currently carries a unique index on the target type, and
**to-many** otherwise. Nothing is snapshotted at declare time: since v0.22.0
every surface (`schema links`, `describe`, `explain`, traversal legality)
re-derives the answer on each read, so `alter <Target> add unique .<key>` after
the link was declared promotes it with no re-declaration, and declaration order
cannot change behaviour. A driver's relation metadata should not ask the user
for cardinality, and should not cache it across DDL; it falls out of the schema.
Because the check is live, a scalar hop can never silently fan out (see the
error table below).

**Traversal spellings.** A to-one link is read as a **scalar path**, including
multi-hop; a to-many link is read as a **block** that yields a native JSON
array of shaped child rows per parent and accepts per-parent
`filter` / `order` / `limit` / `offset`:

```
Order as o { o.id, o.user.name, o.user.company.name }
User as u { u.name, orders: u.orders order total desc limit 3 { total, status } }
```

**The outer alias is required.** A generated projection must qualify the path
with the table alias. A bare dotted path (`Order { .user.name }`) is a hard
parse error, because without an alias it is ambiguous with two comma-less bare
fields; the message is pinned:

```
`.user.name` is ambiguous in a projection: for a link path, alias the table
and qualify the path (`Order as o { o.user.name }`); for separate fields,
separate them with commas (`.user, .name`)
```

**Missing values never drop rows.** A NULL or dangling key at any hop of a
scalar path yields Empty (native `type_id 0`) for that field; the parent row
survives. A to-many parent with no children yields `[]`, not a missing row.
The normative contract for how Empty then behaves in comparisons is the
[NULL / missing values section of POWQL.md](../POWQL.md#null--missing-values-in-comparisons);
surface it per [Null semantics](#3-null-semantics) rather than restating it.

**Link errors a driver should map.** All arrive as ordinary `Error` frames;
match on the leading substring, the interpolated names vary:

| Misuse | Message starts with | Nature |
|---|---|---|
| Undeclared link name | `unknown link` (suggests the `link ...` DDL to declare it) | fix the schema or query |
| Scalar path through a to-many link | ``link `<name>` on type `<T>` is a to-many link`` (says to use a block) | fix the query |
| Block through a to-one link | ``link `<name>` on type `<T>` is a to-one link`` (says to use a path) | fix the query |
| Aggregate over a link projection | `aggregates over a nested or link projection are not supported` | fix the query |
| Runtime uniqueness re-check failed | ``scalar link `<name>`: key column `<T>.<col>` is not unique`` | integrity: the engine refuses rather than silently picking one row |

**No prepared-plan reuse.** Link-bearing statements (scalar paths and block
traversals) resolve against the live catalog at execution and are excluded
from the plan cache: they are neither inserted nor served from it. Do not
build a driver optimization that assumes cached-plan hits for relation reads;
every other statement shape caches as before.

**No introspection yet.** `describe <Table>` and the type listing do not
report links today; a driver cannot yet discover declared links from the
server. A link-listing introspection surface is landing in an upcoming
release and will be noted here when it ships.

### Upsert

```
upsert User on .email { name := "Alice", email := "alice@example.com", age := 30 }
  on conflict { age := 30 }
```

The `on` column must be `unique` (declared `unique` or given a unique index), or
the upsert is rejected. Without `on conflict`, a conflict replaces the row with
the given assignments; with it, only the conflict assignments are applied.

### Transactions

Transaction control is ordinary statements, not a protocol extension:

```
begin
insert Order { user_id := 1, total := 99.95 }
User filter .id = 1 update { order_count := .order_count + 1 }
commit          # or: rollback
```

Transactions are per-connection; other connections never see uncommitted rows.
Nesting is an error (`cannot begin: a transaction is already active on this
connection`, class 2). A connection that closes with an open transaction is
rolled back implicitly. Inside a transaction a statement does not fsync: the
durability point is the `commit`, so wrapping a bulk load in one transaction is
dramatically faster while staying fully durable. Surface this to your users as
the batching primitive, but do not promise them one fsync: the WAL flushes and
fsyncs every 64 records whatever the transaction state, and a written row is one
record, so a 5000-row transaction costs roughly 78.

Two more things a driver must know about an open transaction:

- **A `readonly` role cannot begin one at all.** `begin`, `commit` and
  `rollback` all classify as writes, because a transaction takes the writer
  gate, so a `readonly` principal is refused with `permission denied: role
  'readonly' cannot execute write statements` even for a transaction that would
  only read. There is no read-only transaction on this surface; a `readonly`
  connection reads in autocommit.
- **The server stops batching its replies while a transaction is open**, because
  the connection is holding the transaction gate. Do not tune your driver's read
  loop on the assumption that reply batching is always on.

If your driver pipelines statements, do **not** embed your own `begin`/`commit`
in a pipelined script: a trailing `commit` is already on the wire when an
earlier statement's error reply arrives, so it would commit partial work. Drive
transaction control by waiting for each reply, or model it the way the reference
client's `execScript({ transactional: true })` does.

---

## 3. Null semantics

There are three distinct "nothing" values a driver must handle, and they are
only fully distinguishable on the native surface.

1. **Empty**: an absent value / SQL-style null. Native `type_id 0`.
2. **JSON `null`**: a `json` cell whose document is the literal `null`. Native
   `type_id 8` (Json) with a PJ1 `null` body.
3. **The string `"null"`**: an ordinary `str` cell. Native `type_id 4`.

On the legacy string frame all three render as the identical string `null`
(see above). On the native frame they are three different cells. If your driver
needs to tell them apart, read via the native frames and expose the raw cell
tags: mirror the reference client's `queryNativeRaw`, which returns the raw
tagged union without collapsing Empty / JSON-null / `"null"` to one value.

### The scalarized path-leaf collapse affects every API

One collapse happens **inside the engine, before any wire format**, native
included: extracting a scalar with `->` maps both a *missing* path and an
*explicit JSON `null`* at the leaf to Empty.

```
Post { kind: json_type(.data->author) }
Post filter .data->views > 10
```

So `.data->maybe->leaf` yields the same Empty whether the key was absent or
present-but-null. Two escape hatches recover the distinction, and a driver
should document both:

- **`json_type(.data->maybe->leaf)`** inspects the raw JSON node: it returns the
  string `"null"` for an explicit JSON null and the empty set for a missing
  path. It also distinguishes `"object"`, `"array"`, `"string"`, `"number"`,
  and `"bool"`.
- **Project the enclosing `json` value** instead of scalarizing past it: a whole
  `json` cell preserves `null` exactly (it comes back as a Json cell, not
  Empty).

This mirrors the "Null vs missing" section of the
[client README](../../clients/ts/README.md): do not contradict it. The engine
deliberately does not add a distinct JSON-null scalar value; `json_type()` and
whole-value projection are the supported way to recover the distinction.

---

## 4. The `explain` contract

Prefix any query with `explain` to get its plan instead of executing it:

```
explain Post filter .model_id = $1 and .is_published = true and .data->ns->value = $2 { .id }
```

`explain` returns a normal rows result with a **single column named `plan`**.
Each row is one line of the indented plan tree. Consume it like any other query
result.

**As of v0.14, `explain` reflects the lowered, executed plan**, not the raw
planner output. The engine runs the same runtime lowering it uses for execution
before formatting, so what you see is what runs. In particular, a conjunction
filter whose predicate has an indexed conjunct now shows an index scan with a
residual `Filter` on top, instead of a bare `SeqScan`:

```
Filter predicate=…
  ExprIndexScan table=Post path=.data->ns->value index_id=7 key=…
```

The residual `Filter` re-checks the remaining conjuncts on each fetched row, so
selecting an index is a pure performance decision: results are identical with
or without the index present.

**Stable** across minor versions: the plan **node names** (`SeqScan`,
`IndexScan`, `RangeScan`, `ExprIndexScan`, `ExprRangeScan`,
`OrderedExprIndexScan`, `Filter`, `Project`, `Sort`, `Limit`, `Offset`,
`Aggregate`, `GroupBy`, `Distinct`, `NestedLoopJoin`, `AliasScan`) and the
**tree-shape semantics** (which node sits above which). A join line also reports
its `strategy` as `hash`, `hash+residual`, or `nested-loop-bounded`.

**Not a stable API**: the exact spacing, indentation, and the order or spelling
of a node's key=value fields may change between minor versions. Parse `explain`
defensively: match on node names and structure, never on exact byte layout.
`explain` is a diagnostic surface, not a machine contract; treat it as
human-readable.

---

## 5. Admission and execution semantics to surface

A driver should surface these behaviors to its users rather than hide them,
because they change how an application should retry and pool connections.

- **Single-writer admission.** Writes on one server process funnel through an
  admission gate: a write acquires exclusive admission, readers do not.
  Contended writes **queue** behind the in-flight writer rather than failing;
  a contended write is a wait, not an error. In the current implementation the
  gate admits in FIFO order, so a queued writer is not starved by later
  readers, but that ordering is **observed behavior, not a documented
  guarantee**: the contract is only that a wait is bounded by the configured
  timeout (below). Do not build a driver feature that depends on admission
  order. (The gate exists only in the server; it disappears for the in-process
  embedded addon, where your single handle owns the engine.)
- **Concurrent reads.** Read-classified statements admit concurrently and scan
  in parallel; they never take the writer's exclusive admission.
- **Bounded autocommit wait.** A bare (non-transaction) write that waits too
  long for the gate returns a bounded error rather than blocking forever:
  `transaction gate timeout after {ms}ms waiting for concurrent transaction to
  complete`. An explicit `begin` that waits too long for the transaction gate
  fails the same way. Treat these as transient/retryable.
- **Bounded join rejection.** A pure nested-loop join whose candidate-pair count
  exceeds the safety bound is rejected **before execution** with a message
  naming the fix: `nested-loop join would evaluate N candidate pairs, above the
  M pair limit; add an equi-key to ON, index/filter an input, reduce the joined
  row counts, or raise the cap via POWDB_MAX_NESTED_LOOP_PAIRS`. A join result
  that grows past the row limit is rejected as `join result exceeds row limit`.
- **Timeout and cancellation.** A query past its per-query deadline returns
  `query timeout after {ms}ms`. A query cancelled because the issuing client
  disconnected returns `query cancelled by client disconnect`. Both are clean
  early returns that release locks; a driver should treat a client-initiated
  cancel as final and never auto-retry it.
- **Read-only roles.** "Read-only" today is per-connection RBAC, enforced
  server-side: a write or DDL statement from a read-only role is rejected with
  `permission denied: role '<role>' cannot execute write statements` (or
  `schema-definition statements`), and the connection stays usable for reads.
  `ReadonlyNeedsWrite` is an internal execution sentinel a driver never sees on
  the wire: the server transparently escalates a read-classified statement that
  turns out to need a write when the connection's role allows it, so you do not
  handle it.
- **Read-only snapshot mode.** Distinct from RBAC: a database opened read-only
  for snapshot serving (`powdb-server --readonly`, embedded `openReadOnly`)
  rejects every mutation and DDL statement with
  `readonly mode: statement requires a writer` regardless of the connection's
  role. This refusal is terminal for the statement but the connection stays
  usable for reads. A driver should classify it separately from the RBAC
  `permission denied: role` family: RBAC means "this user may not write here",
  snapshot mode means "nothing can write here; route writes to the primary".

### Pipelining: the server's read-ahead budget, and yours

A driver may pipeline: write the next request frame before the previous reply
arrives. The server reads ahead into a bounded queue while a statement runs, and
that queue has **two** caps, both of which bind:

| Cap | Value | Constant |
|---|---|---|
| Frames in flight | 128 | `MAX_IN_FLIGHT_READ_AHEAD_FRAMES` |
| Bytes in flight | 1 MiB | `MAX_IN_FLIGHT_READ_AHEAD_BYTES` |

The byte cap is the tighter one for anything but small statements: 64 frames of
20 KiB of query text is 1.28 MiB while the frame count never approaches 128. A
driver that budgets only in frames will hit the byte cap first. The reference
client bounds itself in both, at 64 frames (`maxInFlight`) and 1 MiB
(`MAX_IN_FLIGHT_BYTES`), and always writes the head frame when the window is
empty so one oversized statement cannot deadlock the pipeline.

What happens at the cap changed in this release, and the old behaviour is worth
knowing because it is what an older server does:

- **Now**: the server pauses its read arm. A frame that does not fit the
  remaining byte budget is not consumed at all; its header stays buffered,
  read-ahead stops for the rest of the running statement, and the main loop
  reads the whole frame at the full 64 MiB wire limit as soon as that statement
  finishes. Nothing is refused and nothing is lost. The client sees no error.
- **Before**: the server cancelled the running statement and closed the
  connection with no `Error` frame. A burst of 200 concurrent queries answered
  22 and the rest took `ECONNRESET`. If your driver must work against a
  pre-0.28.0 server, bound your own in-flight window as above rather than
  relying on the server to push back.

Separately, a **frame-level** refusal (a payload past the 64 MiB wire limit, too
many parameters) now answers with an `Error` frame carrying its class rather
than only being logged before the close.

### Cancellation is client-side only

There is no cancel frame in this protocol. A driver that "aborts" a request can
only stop caring about the reply: the statement is already on the wire, the
server runs it to completion, and its reply must still be read off the socket
and discarded. Consequences to surface:

- An aborted write is **not** rolled back by the abort. It commits.
- The in-flight slot is not freed early, so an abort does not make room in your
  pipelining window sooner.
- The one cancellation the server does perform is cooperative and is triggered
  by the client **disconnecting**: the statement returns `query cancelled by
  client disconnect`. Closing the connection is the only way to stop a running
  statement, and it costs the connection.

The reference client models this as rejecting the caller's promise with a
`PowDBError` coded `aborted`, carrying the abort reason on `.cause`, while
leaving the entry in its queue so the eventual reply is decoded and dropped.

### A too-large result need not cost the connection

A driver that caps result size (the reference client caps at
`MAX_RESULT_CELLS`, 2,000,000 rows times columns) should treat that cap as the
one decode failure it can recover from: the frame's length prefix is intact, so
the whole frame can be consumed and discarded, only the query that asked for it
failed (the reference client codes it `size_exceeded`), and the connection stays
usable. Every other decode failure means the byte stream is no longer trusted
and the connection must be dropped.

### Connection ceiling, shutdown, and reload

- **Concurrent connections** are capped at 1024 by default
  (`--max-connections` / `POWDB_MAX_CONNECTIONS`). A peer past the ceiling is
  **not refused**: its TCP connection is established and then waits, unserved,
  for a slot. No bytes are read from it and the 10 s pre-auth deadline does not
  start until a slot is granted. A driver cannot distinguish this from a slow
  server; use your own connect timeout.
- **The pre-auth deadline is 10 s and is not configurable.** It bounds the whole
  phase before CONNECT, pings included: a pre-auth `Ping` is answered but does
  not extend the deadline. A health check that connects, pings and closes fits
  comfortably; one that parks a pre-auth connection and pings it forever must
  reconnect per check.
- **The idle timeout is 300 s** (`POWDB_IDLE_TIMEOUT`), and `0` is refused
  rather than meaning "disabled".
- **SIGTERM and SIGINT drain.** The server stops accepting, then each connection
  is closed **between frames** with an `Error` frame reading `server shutting
  down` (class 0). A statement already executing is not interrupted, so
  in-flight work finishes. The drain is bounded by `--shutdown-timeout`
  (30 s default); on expiry the server logs and exits non-zero.
- **SIGHUP reloads the user store and nothing else.** It re-reads `auth.json`,
  so a rotated password takes effect and a deleted user stops being able to log
  in without a restart. It does not reload TLS material, the shared password, or
  any other setting.

### Unix-domain sockets

`powdb-server --socket <path>` (env `POWDB_SOCKET`) publishes an additional
listener alongside the TCP one. The socket is bound at a private staging name in
the same directory (`.<name>.staging-<pid>`), restricted to `0660`, and renamed
into place, so the published path only ever names an already-restricted socket
and is never briefly absent. That directory must be writable and on the same
filesystem; nothing observes the staging name and it is removed on failure.

Which surfaces can connect over one:

| Surface | Unix socket |
|---|---|
| `powdb-cli --remote <path>` | Yes. An argument containing a path separator, starting `~`, or ending `.sock` is read as a socket path |
| `@zvndev/powdb-client` | Yes, via `{ path }` instead of `{ host, port }`. `Pool` inherits it |
| `@zvndev/powdb-sync` | Transport-agnostic: it takes an injected client, so it reaches a socket through a `Client` constructed with `{ path }` |
| `@zvndev/powdb-embedded` | Not applicable: in-process, no server and no socket |

Two protocol consequences a driver must handle: TLS over a Unix socket is
refused (it is local and same-host), and a socket peer has no address, so **all
socket peers share one auth rate-limit bucket** rather than being limited
per address.

### Version compatibility

Three separate things, in decreasing order of how load-bearing they are:

1. **The negotiated protocol version and feature set.** This is the binding
   one, and it is checked during the handshake. See
   [Protocol version negotiation](#protocol-version-negotiation).
2. **The catalog format ceiling.** The server states the highest catalog format
   it writes in its hello (`catalog_version`); a driver that cannot read that
   format must refuse during the handshake. It is *also* carried in the
   sync-bootstrap metadata for the replica product. In the reference client
   this ceiling is `CLIENT_CAPABILITIES.catalogVersion` (currently `7`, the
   entity-links format, activated lazily by the first `link` declaration), and
   `SUPPORTED_CATALOG_VERSION` is derived from it.
3. **The server's semver string** in `ConnectOk`. Advisory only. The reference
   client warns once per host when the **major** version differs from its own
   and connects anyway; a driver should follow the same best-effort posture
   rather than hard-gating on it. Gate on the negotiated feature set instead:
   it says what the server can actually do.

---

## 6. Error taxonomy

Every failure arrives as an `Error` (`0x0A`) frame carrying one human-readable
message string. **The messages are prose, not error codes.** Only the families
below are documented and quasi-stable enough to match on; treat every other
message as opaque and surface it to the caller unparsed.

| Family | Match on | Nature |
|---|---|---|
| Query timeout | `query timeout after` | transient |
| Client cancellation | `query cancelled by client disconnect` | final (do not retry) |
| Admission-gate timeout | `transaction gate timeout after` | transient |
| Bounded join | `nested-loop join would evaluate` / `join result exceeds row limit` | not transient: fix the query |
| Unique constraint | `unique constraint violation on` | not transient |
| Permission (RBAC) | `permission denied: role` | not transient |
| Read-only snapshot mode | `readonly mode: statement requires a writer` | not transient: route writes to the primary |
| Protocol negotiation | error class `10`, `unsupported wire protocol` | not transient: upgrade whichever side the message names |

The protocol-negotiation family is the one case where the **class byte** is the
reliable signal rather than the substring: it arrives only in place of
`ConnectOk`, and a driver should surface it as its own code rather than folding
it into "authentication failed". The reference client uses the code
`protocol_version`.

Match by a stable **substring**, not the whole message: the variable parts
(millisecond counts, pair counts, table/column/role names) are interpolated and
will differ per occurrence. If a message does not match one of these families,
do not attempt to classify it; pass it through. The reference client maps these
onto a small stable `.code` set (`timeout`, `aborted`, `query_failed`, …); a
driver in another language should expose an equivalent code set backed by these
substrings.

---

## Versioning

This document is versioned with the PowDB workspace, and behavior added in a
given release is called out inline (for example, `explain` reflecting the
lowered plan "as of v0.14"). When a release changes anything on this surface,
the change is noted here per release.

Driver-visible surface changes in **v0.22.0**: wire protocol version
negotiation ([Section 1](#protocol-version-negotiation)). `Connect` and
`ConnectOk` each gained an optional trailing hello block carrying a protocol
version range, a catalog format ceiling, and a named feature set; a new error
class `10` (`ProtocolVersion`) reports a handshake that cannot agree. Both
directions stay compatible with v0.21.0 peers, which are read as protocol
version `1`. No existing frame changed shape.

Driver-visible surface changes in **v0.19.0**: entity links
([Section 2](#entity-links-relationship-traversal)): new link DDL and
traversal syntax, pinned link-misuse error messages, plan-cache exclusion for
link-bearing statements, and the catalog format ceiling moving from `6` to `7`
(v7 activates lazily on the first link declaration; a link-free database stays
on its current format). No wire frame changed shape.

The wire protocol evolves **additively only**. New capability is added as a new
message tag or as fields appended to the end of an existing frame's payload
(the way `username` was appended to `Connect`, and the way the native `0x13`–
`0x17` frames were added beside the frozen legacy ones). An existing frame's
shape is never mutated: a tag's meaning, field order, and encoding are fixed
once shipped. A decoder that does not recognize a new tag rejects it with a
clean "unknown message type" error rather than misreading it. Build on this: a
driver written against a given version keeps decoding every frame that version
understood, indefinitely.

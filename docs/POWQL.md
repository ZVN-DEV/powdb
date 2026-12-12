# PowQL Language Reference

> Looking for SQL syntax? See [`docs/SQL.md`](SQL.md). SQL is an explicit frontend that lowers to the existing PowDB AST; native PowQL remains the default wire/query language.

PowQL is the query language for PowDB, a Rust-native embedded database with compiled query execution. PowQL is designed to be modern, concise, and pipeline-oriented while remaining immediately familiar to anyone who knows SQL.

---

## Table of Contents

1. [Comments](#comments)
2. [Quick Start](#quick-start)
3. [Schema Definition](#schema-definition)
4. [Queries](#queries)
5. [Expressions](#expressions)
6. [Aggregates](#aggregates)
7. [GROUP BY and HAVING](#group-by-and-having)
8. [Joins](#joins)
9. [Nested Projections (Shaped Results)](#nested-projections-shaped-results)
10. [Entity Links (Relationship Traversal)](#entity-links-relationship-traversal)
11. [Set Operations](#set-operations)
12. [Subqueries](#subqueries)
13. [Functions](#functions)
14. [JSON Documents](#json-documents)
15. [Mutations](#mutations)
16. [Transactions](#transactions)
17. [DDL](#ddl)
18. [Introspection](#introspection)
19. [Reserved Words and Quoting](#reserved-words-and-quoting)
20. [Materialized Views](#materialized-views)
21. [Window Functions](#window-functions)
22. [UPSERT](#upsert)
23. [EXPLAIN](#explain)
24. [Prepared Queries](#prepared-queries)
25. [Type System](#type-system)
26. [PowQL vs SQL Cheat Sheet](#powql-vs-sql-cheat-sheet)

---

## Comments

A `#` starts a comment that runs to the end of the line. This is the only
comment syntax PowQL has: `--`, which is a comment in SQL, is a parse error in
PowQL because `-` is the subtraction operator.

```
# A whole-line comment
User filter .age > 30 { .name }   # a trailing comment
```

Note that PowDB's SQL frontend is a separate language surface and does accept
`--`, so a snippet copied between the two needs its comments translated. See
[SQL.md](SQL.md).

## Quick Start

PowQL reads left to right. You name the table, apply operations, and project fields -- all in one pipeline.

```
# Define a schema
type User {
  required name: str,
  required email: str,
  age: int,
  status: str
}

# Insert a row
insert User { name := "Alice", email := "alice@example.com", age := 30, status := "active" }

# Scan all users
User

# Filter, order, limit, project -- one pipeline
User filter .age > 25 order .age desc limit 10 { .name, .age }

# Count rows matching a condition
count(User filter .age > 30)

# Group and aggregate
User group .status having count(.name) > 5 { .status, n: count(.name) }
```

**PowQL vs SQL at a glance:**

| PowQL | SQL |
|---|---|
| `User filter .age > 30 { .name }` | `SELECT name FROM User WHERE age > 30` |
| `count(User filter .active = true)` | `SELECT COUNT(*) FROM User WHERE active = true` |
| `User order .age desc limit 5` | `SELECT * FROM User ORDER BY age DESC LIMIT 5` |
| `insert User { name := "Alice" }` | `INSERT INTO User (name) VALUES ('Alice')` |
| `User filter .id = 1 update { age := 31 }` | `UPDATE User SET age = 31 WHERE id = 1` |
| `User filter .id = 1 delete` | `DELETE FROM User WHERE id = 1` |

---

## Schema Definition

Tables are defined using the `type` keyword. Each field has a name and a type, optionally prefixed with the modifiers `required` (enforce non-null values) and/or `unique` (enforce that no two non-null rows share a value). The modifiers may appear in either order.

Declaring a field `unique` automatically creates a unique B+tree index on that column; duplicate inserts/updates/upserts are then rejected with a `unique constraint violation` error.

The type and its unique indexes are created as one change. If the server crashes or the statement fails part way, the type either does not exist afterwards or exists with every unique index it declared, so retrying the statement is safe. Before v0.31.0 a crash at the wrong moment could leave the type without its unique index, and the retry then failed with "already exists" while uniqueness went unenforced.

A field may declare a literal **`default`** after its type: the value applied when an insert (or upsert-insert) omits that column. The default is applied before the required-column check, so a `required` column with a default may be omitted. Defaults must be scalar literals (`int`, `float`, `str`, `bool`); expression defaults (e.g. a generated timestamp) are not yet supported. A default whose type does not match the column is rejected at `type`-creation time.

An integer field may declare the **`auto`** modifier (typically `unique auto id: int`): when an insert omits it, the engine assigns the next value from a per-table sequence. The assigned id comes back through `insert ... returning`. The sequence resumes above the highest existing id after a restart (recovered from the data, so a process crash never reuses an id of a committed row). An explicit value is allowed and pushes the sequence past it. `auto` requires an `int` column and cannot be combined with `default`. Auto-assignment applies on `insert` and on the insert branch of `upsert`; an `upsert` that matches an existing row updates it and leaves that row's auto column unchanged.

```powql
type Account {
    unique auto id: int,
    status: str default "active",
    credits: int default 0,
    verified: bool default false
}
```

### Syntax

```
type <TableName> {
  [required] [unique] <field>: <type>,
  [required] [unique] <field>: <type>,
  ...
}
```

### Examples

```
# A simple user table; email must be unique across all rows
type User {
  required name: str,
  required unique email: str,
  age: int
}

# A table with all supported types
type Record {
  required id: int,
  required title: str,
  score: float,
  active: bool,
  created_at: datetime,
  ref_id: uuid,
  payload: bytes
}
```

Fields without `required` are nullable -- they can hold empty/null values. Null values are exempt from the `unique` constraint (multiple rows may be null).

Type names are case-sensitive, but two types whose names differ only in letter case cannot both exist. A type's rows live in `<TypeName>.heap`, and on a case-insensitive file system (the macOS and Windows default) `T.heap` and `t.heap` are one file. Before v0.31.0, creating `t` next to `T` there silently wiped out `T`'s rows. The second type is now refused on every platform, so a data directory moved between Linux and macOS keeps working:

```
cannot create type 't': its file 't.heap' is the same file as 'T.heap', which type
'T' uses, on a case-insensitive file system (the macOS and Windows default), where
creating it would wipe out 'T'. Names that differ only in letter case are refused
on every platform so a data directory stays portable; choose a name that differs
from 'T' by more than letter case
```

The same holds for SQL `CREATE TABLE`.

### Supported Types

| Type | Description | Storage |
|---|---|---|
| `str` | UTF-8 text | Variable-length |
| `int` | 64-bit signed integer | 8 bytes fixed |
| `float` | 64-bit floating point (IEEE 754) | 8 bytes fixed |
| `bool` | Boolean (true/false) | 1 byte fixed |
| `datetime` | Timestamp as 64-bit integer (epoch microseconds) | 8 bytes fixed |
| `uuid` | 128-bit UUID | 16 bytes fixed |
| `bytes` | Raw binary data | Variable-length |
| `json` | JSON document (object, array, or scalar) | Variable-length |

`json` columns store a whole JSON document and support path extraction with
the `->` operator. See [JSON Documents](#json-documents) for the storage
semantics you need to know (keys are sorted, not insertion-ordered) and a
worked example.

---

## Queries

Queries in PowQL are pipeline-oriented: start with a table name, then chain operations left to right.

### Full Scan

Read every row from a table:

```
User
```

### Filter

Apply a predicate to keep only matching rows:

```
User filter .age > 30
User filter .name = "Alice"
User filter .age > 25 and .status = "active"
User filter .age < 20 or .age > 60
```

### Projection

Select specific fields using `{ }` braces. Reference fields with the `.field` dot syntax:

```
User { .name, .email }
User filter .age > 30 { .name, .age }
```

Projections can include aliases:

```
User { full_name: .name, years: .age }
```

Projections can include computed expressions:

```
User { .name, double_age: .age * 2 }
User { .name, info: concat(.name, " age=", .age) }
```

**An unaliased column is named after what it computes.** A bare field drops its
dot (`User { .name }` is headed `name`); anything else is headed by the
expression as written, dot included:

| Projection | Column name |
|---|---|
| `{ .id }` | `id` |
| `{ .j->a }` | `.j->a` |
| `{ .n + 1 }` | `.n + 1` |
| `{ upper(.s) }` | `upper(.s)` |
| `{ cast(.n, "str") }` | `str(.n)` |
| `group .s { count(.n) }` | `count(.n)` |

Before this release an unaliased expression was headed `?` and an unaliased
grouped aggregate was headed by the planner's internal `__agg_0`. Two shapes to
know about: a single-table alias is dropped before naming, so `D as d { d.id }`
is headed `id` rather than `d.id`; and a subquery, a window function or a `case`
expression still comes back as `?`. Alias explicitly if you depend on the
header.

The SQL frontend names an unaliased **aggregate** with the SQL spelling instead
(`count(n)`, `count(*)`); every other unaliased expression inherits the PowQL
spelling above. See [SQL.md](SQL.md#result-column-names).

### Ordering

Sort results using `order` with one or more expressions. Default direction is ascending. Use `asc` or `desc` explicitly:

```
User order .age
User order .age desc
User order .name asc
User order .age asc, .name desc
Post order .data->score desc
```

### Limit and Offset

Restrict the number of returned rows and skip rows:

```
User limit 10
User order .age desc limit 5
User order .age offset 20 limit 10
```

### Distinct

Remove duplicate rows from the result:

```
User distinct { .name }
User filter .age > 20 distinct { .status }
```

### Pipeline Composition

Operations compose naturally left to right. The full pipeline order is:

```
<Table> [distinct] [filter <expr>] [group <keys> [having <expr>]] [order <keys>] [limit <n>] [offset <n>] { <projection> }
```

A complete example:

```
User filter .age > 18 order .name asc limit 100 offset 20 { .name, .email, .age }
```

SQL equivalent:

```sql
SELECT name, email, age FROM User WHERE age > 18 ORDER BY name ASC LIMIT 100 OFFSET 20
```

**Each clause is written once.** `filter`, `order`, `limit`, `offset`, `group`
and the projection block may each appear at most once in a pipeline; writing one
twice is a parse error:

```
User filter .a = 1 filter .b = 2
# at position 19: 'filter' appears more than once in one pipeline;
# each clause is written once, so combine them into one
```

Before this release the second one silently won and the first was answered as if
it had never been written. Combine them instead: `filter .a = 1 and .b = 2`,
`order .a, .b`. The rule holds in a nested pipeline and in an aggregate's
argument pipeline as well.

`having` is the exception and still chains with `and` when written more than
once. `distinct` may also be repeated, because repeating it changes nothing.

---

## Expressions

PowQL supports a full expression language for filters, projections, and assignments.

### Field References

Fields are referenced with a dot prefix:

```
.name
.age
.email
```

In join queries, use qualified references with the alias:

```
u.name
o.total
```

### Literals

| Type | Examples |
|---|---|
| Integer | `42`, `-7`, `0` |
| Float | `3.14`, `-0.5`, `1e9`, `1.5E-3`, `2e+10` |
| String | `"hello"`, `"Alice"` |
| Boolean | `true`, `false` |

A float may be written with an exponent: `e` or `E`, an optional sign, and at
least one digit. `1e` on its own is not a float; it lexes as `1` followed by the
identifier `e`. A literal whose value is not finite is refused at lex time
rather than becoming `inf`: `float literal out of range: 1e400`.

There is **no literal spelling for NaN or infinity**. `nan`, `inf` and
`infinity` are read as column names. Both values are still storable, because
float arithmetic produces them: `update F set { f := .f / .z }` with `.z` holding
`0.0` writes `inf`, and `0.0 / 0.0` writes NaN. Both survive a restart. Their
comparison behaviour is under
[Comparison Operators](#comparison-operators).

**Negative zero is its own float.** `-0.0` is a literal, and `-0.0 = 0.0` is
false, because two floats are compared by their total order. But `-0.0 = 0` is
**true**, because an int compared with a float is compared numerically and
exactly, and `-0.0` denotes the number zero. So `= 0` and `= 0.0` select
different rows from the same float column. `-0.0` also sorts strictly below
`+0.0`, and `distinct` and `group` treat the two as separate values.

#### String escapes

The escape set is `\"`, `\\`, `\n`, `\t`, `\r`, `\0` and `\uXXXX` (exactly
four hex digits, case-insensitive). **Any other escape is a parse error**:
``unknown escape '\x' in string literal; PowQL supports \" \\ \n \t \r \0 and \uXXXX``.

Until this release an unrecognized escape silently dropped its backslash and
kept the rest, so `"a\Ab"` was stored as `aAb` and `"\u0041"` as `u0041`. There
is no reading under which that was what the author wrote.

`\uXXXX` must name a real Unicode character, so an unpaired surrogate is
refused: `\uD800` gives ``invalid \u escape in string literal: expected four hex
digits naming a Unicode character, got "D800"``.

PowQL has no single-quoted string, so it has no `\'`. The SQL frontend's set is
this one plus `\'`; see [SQL.md](SQL.md).

**Consequence for `bytes` literals.** A `bytes` value is written as
Postgres-style hex with a doubled backslash, `"\\x0a0b"`, which was always the
only form that worked and is now the only form that parses: a single `\x0a` is
an unknown escape. The column's own refusal names the format it wants:
``column 'b' is bytes -- expected Postgres bytea hex (\x-prefixed, even length), got "..."``.

### Parameters

Positional placeholders `$1`, `$2`, … bind untrusted values without string
interpolation. They are 1-based (`?` is not a placeholder, because `??` is
the COALESCE operator):

```
User filter .name = $1
User filter .age > $1 and .age <= $2
insert User { name := $1, email := $2, age := $3 }
```

Binding happens at the **token level**: each `$N` is replaced with the
literal token for the supplied value *before* parsing, so an
injection-shaped string is inert data and can never change the query's
shape. A `null` parameter binds PowQL `null`. A placeholder with no
matching argument (or a `$0`) is a clean parse error.

**A supplied parameter the query never references is also an error**, so a
caller's off-by-one is reported rather than hidden. Binding three parameters to
a query that mentions `$1` and `$2` gives `3 parameters supplied but the query
references only $2`; a gap in the middle gives `2 parameters supplied but the
query never references $1`; binding to a query with no placeholders at all
gives `1 parameter supplied but the query references none`. All three are
parse-time errors, so they arrive with wire error class 1. The same placeholder
written twice counts as referenced once. Supplying too few is unchanged:
`query references $2 but only 1 parameter(s) were supplied`.

Over the wire this is the `client.query(powql, params)` form (see
[AGENTS.md](../AGENTS.md) for the client API and the `QueryWithParams`
message). For the in-process Rust execution API, see
[Prepared Queries](#prepared-queries).

### Comparison Operators

| Operator | Meaning |
|---|---|
| `=` | Equal |
| `!=` | Not equal |
| `<` | Less than |
| `>` | Greater than |
| `<=` | Less than or equal |
| `>=` | Greater than or equal |

```
User filter .age > 30
User filter .name = "Alice"
User filter .score != 0
```

**Typing rule for numbers.** `int` and `float` compare numerically and
exactly: an int and a float are equal only when they denote the same number,
with no precision loss at any magnitude (`.v = 9223372036854775808.0`
matches no int, because 2^63 exceeds every int), and all six operators
follow that single total order on every access path (compiled, interpreted,
or through an index). This applies to comparisons only: `group by`,
`distinct`, and join keys keep int and float distinct, so `1` and `1.0` are
one value to a filter and two values to a grouping. Other type pairs are not
coerced; use `cast` where you need one.

**An ordered comparison between two different types is false.** `<`, `<=`, `>`
and `>=` on values of unlike type match nothing, rather than falling back on an
ordering by type name. Before this release `.j->v > 99.5` returned the rows
whose value was the string `"deep"` and the bool `true`, because that fallback
ranked them by type. `=` and `!=` are separate: they compare strictly per
variant, except for the two documented pairs, int against float (numeric) and
json against str (parsed as a document). Where an operand's type is known before
the query runs, a mismatch is a typed error rather than an empty result:
`.n like "abc"` on an int column gives
`type mismatch for column 'n': 'like' matches str, not int`, and `.s like 5`
gives `type mismatch: the 'like' pattern must be str, got int`. The same holds
in `having`. A cast, a json path or a bound parameter is left to run, because
its type is not fixed until then.

#### NaN

A comparison against NaN follows IEEE 754. `=`, `<`, `>`, `<=` and `>=` against
NaN are **false**, including `nan = nan`, and `!=` is **true**. That holds on
every access path: the interpreter, the compiled predicate, the compiled JSON
leaf, and an index range scan, which routes each bound through the same
evaluator. An index equality probe cannot be faithful for a non-finite key, so
the index is withdrawn and the scan answers instead.

Ordering is separate from comparison, and still places NaN in one definite
position: it is the **largest** float, so it sorts last ascending and first
descending. A missing value is separate again and sorts last in **both**
directions. `distinct` and `group` treat NaNs as one value (bit patterns that
differ count as different values), and a join on NaN keys **does** match,
because a join key is matched on identity rather than by the IEEE rule.

#### NULL / missing values in comparisons

A missing (null) field value **never matches a comparison**. A row whose
compared field is null is excluded from every one of the six comparison
operators -- `<`, `<=`, `>`, `>=`, `=`, and `!=` -- for any present value on
the other side. This matches SQL NULL semantics: a comparison against a null
is neither true nor false, so the row does not pass the filter.

```
# rows with a null .age are excluded from ALL of these:
User filter .age < 30
User filter .age >= 30
User filter .age = 30
User filter .age != 30      # a null .age is NOT "not equal to 30"; it is excluded
```

The same rule applies when both sides are fields: `.a = .b` (and `.a != .b`)
does not match a row where either `.a` or `.b` is missing. To test presence,
use `is null` / `is not null` (or `exists` / `not exists`), never a comparison:

```
User filter .age is not null           # rows where age is present
User filter .age is null               # rows where age is missing
```

This rule holds identically on every execution path (indexed scans, compiled
predicate fast paths, generic evaluation, JSON `->` path comparisons, and
nested-projection residual filters) and in both the PowQL and SQL frontends.

**Two-valued `not`.** PowQL filter logic is two-valued: `not (p)` is the plain
complement of `p`. Because a comparison against a missing value is *false* (not
a third "unknown" value), `not (.age > 30)` **includes** rows where `.age` is
missing (the inner `.age > 30` is false, so its complement is true). Standard
SQL three-valued logic would instead exclude those rows. If you want only rows
with a present, non-matching value, guard presence explicitly:

```
User filter .age is not null and not (.age > 30)
```

**Per-operator contract.** The complete rule set, one line per operator, for a
row whose tested value is missing:

| Operator form | When the tested value is missing |
|---|---|
| `= x` | Never matches. |
| `!= x` | Never matches (missing is not "not equal"). |
| `< x`, `<= x`, `> x`, `>= x` | Never matches. |
| `in (v1, v2, ...)` | Never matches. |
| `not in (v1, v2, ...)` | Never matches (operator form, parity with `!=`). Applies to the subquery form `not in (Table { .col })` too. |
| `between lo and hi` | Never matches (sugar for `>= lo and <= hi`). |
| `not between lo and hi` | Never matches (sugar for `< lo or > hi`). |
| `like "pat"` | Never matches. |
| `not like "pat"` | **Matches.** `not like` is sugar for `not (x like "pat")`, the two-valued complement below. Guard with `is not null` to exclude missing rows. |
| `not ( p )` | Matches whenever `p` is false, so a missing value inside `p`'s comparison makes the complement match. |
| `is null` | Matches (this is the presence test for missing). |
| `is not null` | Never matches. |
| `x ?? y` (coalesce) | Not a predicate: evaluates to `y` when `x` is missing. A comparison on the result then follows that comparison's rule. |

In short: every operator-level form except `not like` never matches a missing
value; explicit `not ( ... )` (and its `not like` sugar) is the plain
complement and does match missing rows.

### Arithmetic Operators

| Operator | Meaning | Precedence |
|---|---|---|
| `*` | Multiply | Higher |
| `/` | Divide | Higher |
| `+` | Add | Lower |
| `-` | Subtract | Lower |

Standard precedence applies -- `*` and `/` bind tighter than `+` and `-`:

```
User { .name, double_age: .age * 2 }
User filter .age / 10 > 2
User filter .price * .quantity > 100
User filter .a + .b * .c > 0   # parsed as .a + (.b * .c)
```

Use parentheses to override precedence:

```
User filter (.a + .b) * .c > 0
```

#### Integer division, overflow, and division by zero

`int / int` divides and truncates toward zero (`5 / 2` is `2`, `-5 / 2` is `-2`).
Mixing an `int` with a `float` produces a `float` (`5.0 / 2` is `2.5`).

Integer arithmetic that leaves the `int64` range does **not** wrap, and it is
**not** the missing value either. `+`, `-`, `*` and `/` fail the statement:

```
# .x is 9223372036854775807
User { v: .x + 1 }   # cannot compute a sum: the integer result overflows int64
User { v: .x * 2 }   # cannot compute a product: the integer result overflows int64
```

The label names the operation: `a sum`, `a difference`, `a product`, or
`a quotient` (the quotient case is `i64::MIN / -1`, the one division that
overflows). Before this release each of these evaluated to the missing value for
that row, which is indistinguishable from a missing column, and an `update` wrote
it into a required column. An `update` that hits one now writes no row at all.

Division by zero splits three ways:

- **A literal zero divisor is refused before the query runs**, because it can
  never be anything else: `cannot divide by zero: the divisor is the literal 0`.
  This holds for `0` and for `0.0`, so `.f / 0.0` is refused too.
- **An integer divisor that is zero for some row** fails the statement:
  `cannot divide by zero: the divisor is zero for at least one row`. It used to
  yield the missing value.
- **A float divisor that is zero for some row yields `inf`**, which is what
  IEEE 754 says and what every float path in the engine does. Only the literal
  spelling is refused.

PowQL has no modulo operator: there is no `%`, in either frontend.

`sum` was already a hard error on integer overflow, and stays one:
`cannot compute sum: the integer total overflows int64`. Silently returning
`null` from an aggregate reads as "no rows".

#### NaN and infinity

Float columns hold the full IEEE 754 range, `NaN` and the infinities included.
Neither has a literal spelling, but both are storable: an `update` assignment
that produces one stores it (`update { a := .a / .b }` with `.b` zero gives
`inf`, or `NaN` when `.a` is zero too), and it survives a restart.

What they do once stored, all of it deliberate and none of it configurable:

| | `inf` | `NaN` |
|---|---|---|
| `order .a asc` | after every finite number | **last, after `inf`** |
| `order .a desc` | before every finite number | **first** |
| `max` | beats every finite number | beats `inf` |
| `min` | loses to every finite number | never wins `min` either: a column holding `NaN`, `inf` and `5` has `min` `5` |
| `sum` / `avg` over the column | `inf` | `NaN`, for the whole aggregate |
| `cast(.a, "str")` | `"inf"` | `"NaN"` |
| `cast(.a, "int")` | saturates to `9223372036854775807` | **`0`** |

`NaN` sorting last rather than being excluded is what makes ordering a total
order, so paging is deterministic. `cast(NaN, "int")` being `0` is Rust's
saturating float-to-int conversion, not a decision PowQL makes separately: `NaN`
has no integer value and `0` is what the conversion produces.

*Comparing* against `NaN` is a separate rule and follows IEEE rather than this
ordering: see [NaN](#nan) under Comparison Operators.

### Logical Operators

| Operator | Meaning |
|---|---|
| `and` | Logical AND |
| `or` | Logical OR |
| `not` | Logical NOT |

```
User filter .age > 25 and .status = "active"
User filter .age < 20 or .age > 60
User filter not .active
```

**`not` over a missing value is the plain complement.** PowQL's filter logic is
two-valued, so `not X` keeps exactly the rows `X` drops. On a row where `.x` is
missing, `.x = 1` is false, so `not (.x = 1)` is **true** and the row is kept.
Before this release `not` over a missing value was itself missing, and the row
was dropped.

This is why `not (.x = 1)` and `.x != 1` are not the same predicate. They agree
on every row that has an `.x`, and differ on exactly the rows that do not: `!=`
excludes them (see [NULL / missing values in
comparisons](#null--missing-values-in-comparisons)), `not` keeps them.

```
# .x present on rows 1 and 2, missing on row 3
User filter not (.x = 1)   # rows 2 and 3
User filter .x != 1        # row 2 only
```

### NULL Checks

```
User filter .age is null
User filter .age is not null
User filter .age is null and .name = "Diana"
```

### IN Lists

Check if a value is in a set of literals:

```
User filter .name in ("Alice", "Bob")
User filter .age in (25, 30, 35)
User filter .name not in ("Alice")
User filter .age not in (1, 2, 3)
```

### BETWEEN

Range check (inclusive on both ends). Desugars to `>= low AND <= high`:

```
User filter .age between 25 and 35
User filter .age not between 10 and 20
```

### LIKE

Pattern matching with `%` (any sequence) and `_` (single character):

```
User filter .name like "Ali%"        # starts with "Ali"
User filter .name like "_ob"         # 3 chars ending in "ob"
User filter .name like "Alice"       # exact match
User filter .name not like "A%"      # does NOT start with "A"
```

Matching is case-sensitive and counts characters, not bytes.

A backslash is the escape character: in a pattern, `\%` matches a literal `%`,
`\_` a literal `_`, and `\\` one literal backslash. This is the PostgreSQL and
MySQL convention, and the one an ORM uses for `startsWith`, `endsWith` and
`contains` over user text. Remember that the PowQL string literal takes one
backslash escape of its own first, so the pattern `px\_%` is written
`"px\\_%"` in PowQL source (a bound `$1` parameter carries the pattern as-is):

```
User filter .handle like "px\\_%"    # starts with "px_" (not "pxz")
User filter .note like "%50\\%%"     # contains "50%"
User filter .path like "%\\\\%"      # contains a backslash
```

To turn arbitrary text into a literal pattern, put a backslash before every
`%`, `_` and backslash in it, then add the wildcards you want around it.

A backslash before any other character, or at the very end of the pattern,
escapes nothing and is refused with an `invalid LIKE pattern` error, rather
than guessed at. Through v0.29.2 PowDB's LIKE had no escape character, so a
backslash only ever matched itself and `"px\\_%"` silently matched nothing.

### Coalesce

The `??` operator returns the left operand if non-null, otherwise the right:

```
User { .name, display_age: .age ?? 0 }
```

### Operator Precedence

From highest to lowest binding:

| Precedence | Operators |
|---|---|
| 1 (tightest) | `*`, `/` |
| 2 | `+`, `-`, `??` |
| 3 | `=`, `!=`, `<`, `>`, `<=`, `>=`, `like`, `in`, `between`, `is null`, `is not null` |
| 4 | `not` |
| 5 | `and` |
| 6 (loosest) | `or` |

Use parentheses to override: `(.age > 25 or .role = "admin") and .active = true`

---

## Aggregates

PowQL supports five aggregate functions. They wrap a query in a function-call syntax.

### Standalone Aggregates

```
count(User)                              # count all rows
count(User filter .age > 30)             # count with filter
sum(User { .age })                       # sum a column
sum(User filter .age > 30 { .age })      # sum with filter
avg(User { .age })                       # average
min(User { .age })                       # minimum
max(User { .age })                       # maximum
```

### count(distinct ...)

Count unique values in a column:

```
count(distinct User { .name })
count(distinct User { .age })
```

### Aggregate Functions Reference

| Function | Description | Syntax |
|---|---|---|
| `count` | Number of rows, or non-null values of a projected column | `count(Table [filter ...])`, `count(Table { .field })` |
| `count(distinct ...)` | Number of unique values | `count(distinct Table { .field })` |
| `sum` | Sum of numeric column | `sum(Table { .field })` |
| `avg` | Average of numeric column | `avg(Table { .field })` |
| `min` | Minimum value | `min(Table { .field })` |
| `max` | Maximum value | `max(Table { .field })` |

`sum`, `avg`, `min`, and `max` ignore null (`empty`) inputs, and when no non-null value contributes at all (no rows, or every value null) they return `empty`, not zero. This matches SQL's `SUM`/`AVG`/`MIN`/`MAX` over an empty set: "no rows" and "a total of zero" are different answers. `count` is the aggregate that answers `0` for no rows.

For `sum`, `avg`, `min`, and `max`, the target expression is specified via the projection. For `count`, the projection is optional and it changes the question being asked: `count(Table)` counts rows, while `count(Table { .field })` counts rows whose `.field` is not null. `count(distinct Table { .field })` counts unique non-null values. The expression may be a stored field, a computed value, or a JSON path:

```powql
sum(Post { .data->price })
avg(Post { .data->score + 1 })
```

---

## GROUP BY and HAVING

Group rows by one or more keys and compute aggregate values per group.

### Syntax

```
<Table> [filter ...] group <.key1>, <.key2> [having <expr>] { <.key>, <agg(...)> }
```

### Basic Grouping

```
# Count users per name
User group .name { .name, n: count(.name) }

# Group by multiple keys
User group .status, .age { .status, .age }
```

### Aggregates in GROUP BY Projections

Inside a GROUP BY projection, you can use any aggregate function:

```
User group .status {
  .status,
  total: count(.name),
  avg_age: avg(.age),
  youngest: min(.age),
  oldest: max(.age),
  total_age: sum(.age)
}
```

### count(*) in GROUP BY

Count all rows per group including nulls:

```
User group .age { .age, count(*) }
```

### count(distinct) in GROUP BY

Count distinct values within each group:

```
Sale group .dept { .dept, count(distinct .item) }
```

### HAVING

Filter groups after aggregation:

```
User group .status having count(.name) > 5 { .status, n: count(.name) }
User group .age having count(*) > 1 { .age, count(*) }
```

### Filter + Group

Filter rows before grouping:

```
User filter .age >= 30 group .name { .name, n: count(.name) }
```

SQL equivalent:

```sql
SELECT name, COUNT(name) AS n FROM User WHERE age >= 30 GROUP BY name
```

### Qualified Group Keys and Aggregate Arguments

Over a join, group keys and aggregate arguments may be qualified with a source
alias (`alias.field`), exactly like projections and filters:

```
User as u join Order as o on u.id = o.user_id
  group u.status { u.status, orders: count(o.total), revenue: sum(o.total) }
```

A qualified group key is emitted as an `alias.field` output column, so a
qualified HAVING reference and downstream projections line up with it:

```
User as u join Order as o on u.id = o.user_id
  group u.status having u.status = "active" { u.status, n: count(*) }
```

Unqualified keys and arguments still work over a join as long as the bare name
is unambiguous. `group .status` resolves to `u.status` when only one joined
column ends in `.status`. A name that matches no column is an error, and a name
that matches more than one (for example `.id`, present on both sides) is an
ambiguity error that names the candidate columns; qualify the key to resolve it.

### Grouped Aggregates over Joins: symmetric and raw semantics

A one-to-many join repeats each row of the "one" side once per matching row on
the "many" side. PowQL aggregates are symmetric by default: `sum`, `count`, and
`avg` count each contributing source row once per group, identified by its row
ID. Join fan-out therefore cannot inflate an aggregate from one source.

Toy example. Three accounts in one tier, joined one-to-many to their orders:

```
type Account { required id: int, required tier: str, required balance: float }
type Ord     { required id: int, required account_id: int }

# tier "gold" holds all three accounts
# balances: A = 10.0, B = 10.0, C = 40.0    (true average balance = 20.0)
# orders:   A has 4, B has 1, C has 1        (6 joined rows in total)

Account as a join Ord as o on a.id = o.account_id
  group a.tier { a.tier, avg_bal: avg(a.balance) }
```

`avg(a.balance)` returns `20.0`: accounts A, B, and C each contribute once even
though A has four matching orders. To aggregate the joined rows directly, add
`raw` immediately inside the aggregate call:

```powql
Account as a join Ord as o on a.id = o.account_id
  group a.tier { a.tier, joined_avg: avg(raw a.balance) }
# joined_avg = (10*4 + 10 + 40) / 6 = 15.0
```

The same modifier works for top-level aggregate queries:

```powql
avg(raw Account as a join Ord as o on a.id = o.account_id { a.balance })
```

`count(*)` always counts joined output rows. `min` and `max` have the same
result under symmetric and raw evaluation because duplicates do not change an
extreme. `count(distinct ...)` still counts distinct values rather than source
rows:

```
# distinct accounts per group, unaffected by order counts
Account as a join Ord as o on a.id = o.account_id
  group a.balance { a.balance, accounts: count(distinct a.id) }
```

The argument of a symmetric aggregate must resolve to exactly one source.
Expressions such as `sum(a.balance + 1)` use `a`'s row identity. Constants,
ambiguous unqualified fields, and expressions that mix sources require
explicit raw semantics, for example `sum(raw a.balance + o.total)`.

The SQL frontend always uses raw joined-row semantics, so SQL aggregate results
remain SQL-compatible.

---

## Joins

PowQL supports inner, left outer, right outer, and cross joins. Aliases are used to disambiguate fields from different tables.

### Example Schemas

The join examples below assume these table definitions:

```
type User { required id: int, required name: str, required email: str, age: int }
type Order { required id: int, required user_id: int, required total: float, product_id: int }
type Product { required id: int, required name: str, price: float }
```

Every column must be explicitly defined: there are no hidden/implicit columns. An id is still its own declared column, but an integer column marked `auto` (see the `auto` modifier above) is assigned from a per-table sequence when omitted, so callers don't have to generate ids themselves.

### Syntax

```
<Table1> as <alias1> [inner|left|right|cross] join <Table2> as <alias2> on <expr>
```

### Inner Join

Returns only rows that match in both tables. `join` without a modifier defaults to inner:

```
User as u join Order as o on u.id = o.user_id
User as u inner join Order as o on u.id = o.user_id
```

### Left Outer Join

Returns all rows from the left table. Unmatched right-side columns are null:

```
User as u left join Order as o on u.id = o.user_id
User as u left outer join Order as o on u.id = o.user_id
```

### Right Outer Join

Returns all rows from the right table. Unmatched left-side columns are null:

```
User as u right join Order as o on u.id = o.user_id
```

### Cross Join

Produces the Cartesian product of both tables. No `on` clause:

```
User as u cross join Product as p
```

### Qualified Field References

In join queries, reference fields with the alias prefix:

```
User as u join Order as o on u.id = o.user_id { u.name, o.total }
```

### Filter and Projection on Joins

Joins compose with the full query pipeline:

```
User as u join Order as o on u.id = o.user_id
  filter o.total > 75 { u.name, o.total }
```

### Multi-Table Joins

Chain multiple joins left to right:

```
User as u join Order as o on u.id = o.user_id
  join Product as p on o.product_id = p.id
```

```
User as u join Order as o on u.id = o.user_id
  cross join Product as p
```

### Hash Join vs Nested Loop

PowQL automatically selects the best join strategy:

- **Hash join** (O(L + R)) -- used when `ON` contains an equi-key, including
  compound predicates such as `a.id = b.a_id and b.active = true`; residual
  conditions are evaluated only inside matching hash buckets.
- **Nested loop** (O(L x R)) -- fallback for pure non-equi predicates or cross
  joins. PowDB rejects a pure nested-loop shape before execution when its
  candidate-pair count exceeds the server safety bound.

No hint syntax is needed. Use `EXPLAIN` to inspect the selected strategy. Query
deadlines and client disconnects also cooperatively stop allowed join work.

**The two caps a join can hit, and what to do about each.**

| Error | Cap | Configurable |
|---|---|---|
| `nested-loop join would evaluate ... candidate pairs` | 6,400,000 candidate pairs, checked *before* execution | Yes, `POWDB_MAX_NESTED_LOOP_PAIRS` |
| `join result exceeds row limit` | 1,000,000 output rows, checked *during* execution | No. It is a compile-time constant that exists to stop a Cartesian blow-up from exhausting memory |

There is no knob for the second one, and the message deliberately does not
promise one. A join producing more than a million rows is almost always a
missing or wrong `on` predicate; narrow it, or aggregate instead of
materializing. Sorting has the same shape of cap at 10,000,000 input rows
(`sort input exceeds row limit`), and its message names the fix: add a `limit`.

---

## Nested Projections (Shaped Results)

A one-to-many join answers "users and their orders" with one flat row per
order: the parent's columns repeat once per child, childless parents need an
outer join and NULL checks, and the client has to regroup the rows by hand. A
nested projection asks for the shape you actually want -- one row per parent,
with the matching children assembled into a JSON array inside that row.

### Example Schemas

The examples below assume these table definitions and rows:

```
type Company { required unique id: int, required name: str }
type User { required unique id: int, required name: str, required email: str, age: int, company_id: int }
type Order { required id: int, required user_id: int, required total: float, product_id: int }
type Item { required id: int, required order_id: int, required sku: str }

# Alice (id 1, company 10) has two orders, Bob (id 2) has one (with no
# product_id), Cara (id 3) has none. Order 1 has items "a" and "b"; order 2
# has item "c". Company 10 is "acme".
```

`User.id` and `Company.id` are `unique`, which is what makes a link onto them a
to-one link in the [entity links](#entity-links-relationship-traversal) examples
below. `Order.id` and `Item.id` are deliberately not unique, so a link onto
`Order.user_id` or `Item.order_id` is to-many.

### Syntax

Inside a projection on an aliased table scan, a field may be a whole child
query bound to a field name:

```
<Table> as <p> {
  <parent fields>,
  <name>: <ChildTable> as <c>
    filter <correlation> [and <child conditions> ...]
    [order <c>.<col> [asc|desc], ...] [limit <n>] [offset <n>]
    { <child fields> }
}
```

### Basic Nesting

```
User as u { u.name, orders: Order as o filter o.user_id = u.id { o.total, o.product_id } }
# Alice, [{"product_id":101,"total":9.5},{"product_id":102,"total":20.25}]
# Bob,   [{"product_id":null,"total":5.5}]
# Cara,  []
```

Every parent row appears exactly once -- there is no join fan-out to undo. A
parent with zero matching children gets an empty array `[]`, never NULL and
never a dropped row. A child column that is null (Bob's missing `product_id`)
maps to JSON `null` inside its object.

The nested field is a native `json` value: an array of objects keyed by the
child projection names. It follows the canonical JSON semantics described in
[JSON Documents](#json-documents), so object keys come back bytewise sorted,
not in projection order.

### The Correlation Rule

The nested `filter` must contain **exactly one** equi-correlation predicate
linking a child column to a parent column. Either side may be written first:

```
orders: Order as o filter o.user_id = u.id { o.total }
orders: Order as o filter u.id = o.user_id { o.total }    # same query
```

Zero correlation predicates, or more than one, is an error:

```
User as u { u.name, orders: Order as o filter o.total > 1.0 { o.total } }
# Error: nested projection `orders` requires an equi-correlation predicate
# linking `o` to the outer query (o.<col> = u.<col>) somewhere in its filter
```

### Child Conditions

Beyond the correlation predicate, the filter may chain any number of `and`
conditions on child columns. The correlation predicate can sit anywhere in the
`and` chain. Conditions on parent columns belong on the outer query, not
inside the nested block, and are rejected there:

```
User as u {
  u.name,
  orders: Order as o filter o.user_id = u.id and o.total > 10.0 { o.total }
}
# Alice, [{"total":20.25}]
# Bob,   []      -- Bob's only order (5.5) is filtered out; he still gets []
# Cara,  []
```

### Per-Parent order, limit, and offset

`order`, `limit`, and `offset` inside a nested block apply to each parent's
array independently -- "top N per parent", not N rows overall:

```
User as u {
  u.name,
  orders: Order as o filter o.user_id = u.id and o.total > 10 order o.total desc limit 3 { o.total, o.product_id }
}
# Alice, [{"product_id":102,"total":20.25}]
# Bob,   []
# Cara,  []
```

A `limit 1` keeps the single best child for every parent rather than leaving
all but one parent childless:

```
User as u { u.name, orders: Order as o filter o.user_id = u.id order o.total desc limit 1 { o.total } }
# Alice, [{"total":20.25}]
# Bob,   [{"total":5.5}]
# Cara,  []
```

Order keys must be child columns; rows that compare equal keep their stable
scan order. Write `limit` before `offset` (the same order as the top-level
pipeline); the reverse order is accepted and correct, but only the
`limit ... offset ...` spelling is plan-cacheable.

### Multi-Level Nesting

A nested block may itself contain nested blocks, each with its own
correlation, child conditions, and per-parent `order`/`limit`/`offset`:

```
User as u {
  u.name,
  orders: Order as o filter o.user_id = u.id {
    o.total,
    items: Item as i filter i.order_id = o.id { i.sku }
  }
}
# Alice, [{"items":[{"sku":"a"},{"sku":"b"}],"total":9.5},{"items":[{"sku":"c"}],"total":20.25}]
# Bob,   [{"items":[],"total":5.5}]   -- an order with no items gets [], not a missing key
# Cara,  []
```

Nesting depth is bounded by the parser's shared nesting-depth guard (64
levels); pathological depth is a clean parse error, not a crash. The same budget
also bounds flat operator chains, so a predicate built from many `and`, `or`, or
arithmetic terms in sequence (as query builders sometimes generate) is rejected
past the same limit. Both shapes are bounded because both produce a deep
expression tree, which is what the guard exists to prevent.

### Restrictions

- The parent must be a plain aliased table scan (`User as u { ... }`). A
  joined parent is rejected; nest instead of joining.
- Every nested block needs a field name (`orders: Order as o ...`).
- The outer query composes with its own `filter`/`order`/`limit`/`offset` on
  parent columns, but not with `group`, `distinct`, or aggregation. Wrapping
  the whole projection in an aggregate (`count(Order as o { o.user.name })`)
  is likewise an error, never a silent parent-row count; aggregate the parent
  directly (`count(Order)`) instead.
- Not available through the SQL frontend (see below).

### Execution and EXPLAIN

Execution is hash-based: one pass over the child table to bucket rows by
correlation key, one pass over the parent table to assemble arrays --
O(parent + child), never O(parent x child). `EXPLAIN` shows the nested
structure, one indented line per level:

```
explain User as u { u.name, orders: Order as o filter o.user_id = u.id and o.total > 1.0 order o.total desc limit 3 { o.total, o.product_id } }
```

```
NestedProject fields=[QualifiedField { qualifier: "u", field: "name" }, orders]
  nested orders: Order as o on o.user_id = u.id residual=BinaryOp(Field("total"), Gt, Literal(Float(1.0))) order [total desc] limit 3
  AliasScan table=User alias=u
```

### PowQL Only

Nested projections have no spelling in **PowDB's SQL frontend**. SQL's `SELECT`
list is flat, and PowDB does not invent a dialect extension for it: in SQL, use
a join and regroup client-side, or run the PowQL query directly.

They are not something SQL as a language cannot express. An engine with JSON
aggregate functions produces the same shape with a correlated subquery, for
example SQLite's
`(SELECT json_group_array(json_object('total', o.total)) FROM "Order" o WHERE o.user_id = u.id)`,
empty array for a childless parent included. What PowQL offers over that
spelling is brevity, a correlation the catalog can declare once (see
[Entity Links](#entity-links-relationship-traversal)), and a result that stays a
typed binary value on the wire instead of JSON text the client re-parses.

---

## Entity Links (Relationship Traversal)

An **entity link** is named relationship metadata declared once on the schema,
then traversed by name in queries. It is PowQL's answer to the JOIN you write
over and over just to follow a foreign key. Links are read-only naming metadata
over columns that already exist: no new storage, no write-time enforcement.

Links are persisted in the catalog (on-disk format v7). A database that never
declares a link stays at the older format; the first link declaration activates
v7 automatically. See [docs/FORMAT.md](FORMAT.md).

### Declaring a link

```
link <Owner>.<name> -> <Target> on <local_key> = <target_key>
```

The bare statement names its owner explicitly. `on <local_key> = <target_key>`
means `Owner.local_key = Target.target_key`.

```
link Order.user -> User on user_id = id
link User.orders -> Order on id = user_id
```

You can also add a link to an existing type with `alter`:

```
alter Order add link user -> User on user_id = id
```

Declaring a link validates that both types and both columns exist, and that the
name does not collide with a column or another link on the owner.

### Dropping a link

Two spellings, both accepting `if exists`:

```
drop link Post.author                 # note the dot: <Owner>.<name>
drop link if exists Post.author       # `if exists` goes before the owner
alter Post drop link author           # bare name, no dot
alter Post drop link if exists author
```

Success reports `link 'author' dropped from 'Post'`. Without `if exists`, a link
that is not there is an error (`link 'nope' not found on owner type 'Post'`);
with it, the statement reports `link 'nope' on 'Post' does not exist (skipped)`.

Until this release a declared link could be created but never removed short of
dropping the table.

### Cardinality is derived, not declared

PowDB infers whether a link is **to-one** or **to-many** from the target key:

- If `target_key` is **unique** on the target type, the link is **to-one** and
  is traversed as a **scalar path** (`o.user.name`).
- Otherwise it is **to-many** and is traversed as a **labeled block**
  (`orders: u.orders { ... }`). The label names the JSON array the block
  returns and is required: `u.orders { ... }` on its own is a parse error.

You do not annotate the cardinality; the schema already knows it. To see the
declared links (and their derived cardinality), use
[`schema links`](#schema-links) or [`describe <Type>`](#describe).

**Derived means re-derived.** The cardinality is read from the schema every
time, not frozen at the moment the link was declared, so DDL order does not
matter. Declaring the link first and adding the unique index afterwards reaches
exactly the same place as doing it the other way round:

```
type User { required id: int, required name: str }
type Order { required id: int, user_id: int }
link Order.user -> User on user_id = id       # to-many: User.id is not unique yet
alter User add unique .id                     # now to-one, with no re-declaration
Order as o { o.id, o.user.name }              # the scalar hop works
```

This is why a to-many refusal names `alter <Target> add unique .<key>` as the
first remedy: it is a one-statement schema fix, not a reason to rewrite the
query. Note that a target key carrying a **plain** (non-unique) index is a
different case: PowDB does not upgrade an index in place, so `alter T add
unique .c` is refused on an already-indexed column and the link stays to-many.
Add uniqueness on a column that is either unindexed or already unique.

### Scalar path (to-one)

A to-one link reads a column from the related row inline. Multi-hop is
supported.

```
Order as o { o.id, o.total, o.user.name }
Order as o { o.id, o.user.company.name }     # multi-hop
```

The multi-hop line assumes a second link on the type the first hop reaches
(`link User.company -> Company on company_id = id`); every hop in the path must
be a to-one link on the type reached so far.

Result: one value per row, read through the relationship. In SQL this is a JOIN
written solely to read one column.

The outer alias is required. A bare dotted path (`Order { .user.name }`) is a
parse error, not a link traversal: without an alias the spelling is ambiguous
with two comma-less fields (`.user, .name`), so PowDB asks you to alias the
table and qualify the path (`Order as o { o.user.name }`).

### Block (to-many)

A to-many link returns a native JSON array of shaped child rows per parent,
exactly like a [nested projection](#nested-projections-shaped-results), but the
correlation predicate comes from the link instead of being written by hand. The
block accepts the same per-parent `filter` / `order` / `limit` / `offset`.

```
User as u {
  u.name,
  orders: u.orders order total desc limit 3 { total, product_id }
}
```

A parent with no children yields `[]`.

### Correct by default: a scalar hop never silently fans out

Traversing a **to-many** link as a scalar path is an **error**, not a silent
row multiplication:

```
Order as o { o.user.name }
# if `user`'s target key is not unique:
# Error: link `user` on type `Order` is a to-many link: its target key
#        `User.id` is not unique, so a hop can match many rows. To read one
#        value per row, make the target key unique with
#        `alter User add unique .id`. To read every match, traverse it with
#        a block (`user: o.user { ... }`)
```

The refusal leads with the schema fix because that is usually what was meant: a
block turns a foreign-key lookup into a one-element array the caller unwraps on
every row. The block form is offered second, for when the fan-out is real. If
the target key already carries a plain index, the message says so instead of
naming a statement that would be refused.

The reverse (a block through a to-one link) is likewise a clean error. This is
the guarantee SQL does not make: an inner join through a non-unique key quietly
duplicates rows. PowDB refuses.

### Missing values

A missing or NULL key at any hop yields **Empty** (the same Empty that never
matches a filter comparison); rows are never dropped. A childless to-many parent
yields `[]`. This avoids SQL's three-valued-logic surprises.

### A link path is only usable in a projection

`filter`, `order` and `group` cannot traverse a link. Join the target type and
use its own columns instead. The refusal names the limitation:

```
Post as p filter p.author.name = "ann" { p.title }
# at position 25: link traversal 'p.author.name' is only supported in a
# projection; `filter`, `order` and `group` cannot traverse a link, so join
# the target type and use its own columns
```

Before this release that reported an unexpected trailing token, which said
nothing about what was wrong. The unqualified spelling of the same mistake,
`Post filter .author.name = "ann"`, gives the same explanation, quoting its own
path. The two spellings lex differently and are parsed in different places, so
the wording lives in one function both of them call.

### PowQL Only

Entity links have no spelling in **PowDB's SQL frontend**: it has no equivalent
declaration or traversal syntax, so use an explicit join there. The relationship
itself is of course expressible in SQL, by writing the join condition out in
every query. What the link changes is where the condition lives (the catalog,
declared once) and what happens when a to-one hop is not actually to-one, which
a join answers by silently multiplying rows and a link refuses outright.

---

## Set Operations

### UNION

Combine results from two queries, removing duplicates:

```
User filter .dept = "eng" union User filter .dept = "sales"
A union B
```

### UNION ALL

Combine results keeping all duplicates:

```
X union all Y
```

### Chaining

UNION is left-associative and can be chained:

```
T1 union T2 union T3
```

### With Filters

Each side of a UNION can have its own filter/projection pipeline:

```
User filter .age > 50 union User filter .status = "vip"
```

---

## Subqueries

### IN Subquery

Filter rows where a field's value exists in the result of another query:

```
User filter .name in (VIP { .name })
User filter .name in (VIP filter .active = true { .name })
```

### NOT IN Subquery

Exclude rows where a field's value exists in another query's result:

```
User filter .name not in (VIP { .name })
User filter .id not in (Order { .user_id })
```

### Subquery with Filter

The subquery can include its own pipeline:

```
User filter .name in (Score filter .points > 70 { .name }) { .name }
```

SQL equivalent:

```sql
SELECT name FROM User WHERE name IN (SELECT name FROM Score WHERE points > 70)
```

### EXISTS / NOT EXISTS

Check whether a subquery returns any rows:

```
User filter exists (Order filter .user_id = 1)
User filter not exists (Order filter .status = "pending")
```

`exists` evaluates to true if the inner query matches at least one row. `not exists` is the negation.

Correlated `exists` / `not exists` queries should alias the outer table and
qualify outer fields with that alias, matching nested projection syntax:

```
User as u filter exists (Order as o filter o.user_id = u.id) { u.id }
User as u filter not exists (Order as o filter o.user_id = u.id) { u.id }
```

The older bare outer-field spelling still works only when the name is
unambiguous in the inner table:

```
User filter exists (Order filter .user_uid = .uid)
```

If the inner and outer scopes both expose the same bare name, PowQL now refuses
the query instead of guessing. Write the inner side with its inner alias and the
outer side with its outer alias:

```
# Ambiguous: both tables have `id`
User as u filter exists (Order as o filter o.user_id = .id)

# Supported
User as u filter exists (Order as o filter o.user_id = u.id)
```

---

## Functions

### Scalar Functions

Scalar functions operate on individual values and can be used in projections and filters.

#### upper / lower

Convert string to upper or lower case:

```
User filter upper(.name) = "ALICE"
User { low: lower(.email) }
```

#### length

Return the length of a string in **characters**, not bytes:

```
User { .name, len: length(.name) }
```

`length("café")` is 4, not 5. It is counted in Unicode scalar values, the
same unit `substring` indexes in, so the two agree: `substring(.s, 1, length(.s))`
is the whole string for any text. Before this release `length` counted bytes and
`substring` counted characters, so they disagreed on anything outside ASCII.

`length` of a `bytes` value is its byte count. A `bytes` value has exactly one
length and there is no unit to confuse it with, so the two units cannot meet: no
single value is ever both text and bytes.

Every other type has no length, and asking for one is refused rather than
answered:

```
User { n: length(.age) }
# type mismatch for column 'age': 'length' measures str or bytes, not int
```

`int`, `float`, `bool`, `datetime`, `uuid` and `json` are all refused this way. A
`json` document is refused rather than measured because it has no one obvious
length (the array's? the key count? the serialized text?), and the `->` paths
already spell each of those. Only operands whose type is fixed before the query
runs are judged, so a cast, a bound parameter or a json path is still left to
run. Before this release all of these answered null on every row, with no error.

#### trim

Remove leading and trailing whitespace:

```
User { clean: trim(.name) }
```

#### substring

Extract a substring. Arguments: `(expr, start, length)` -- 1-indexed:

```
User { sub: substring(.name, 1, 3) }
# Alice -> "Ali", Bob -> "Bob", Charlie -> "Cha"
```

#### concat

Concatenate multiple values. Non-string types are coerced to strings:

```
User { full: concat(.name, " - ", .email) }
# "Alice - alice@example.com"

User { info: concat(.name, " age=", .age) }
# "Alice age=30"
```

#### json_type

Return the JSON type of a value extracted from a `json` column as one of
`'null'`, `'string'`, `'number'`, `'bool'`, `'object'`, or `'array'`. A path
that is missing (or extracts nothing) returns the empty set. This is the way
to distinguish a JSON `null` from a missing key, since `->` scalarizes both to
the empty set:

```
Post { kind: json_type(.data->author) }
# "object" when author is present, empty when the key is absent

Post filter json_type(.data->tags) = "array"
```

See [JSON Documents](#json-documents) for the full `->` extraction rules.

#### json_text

Render a JSON value (or the node addressed by a `->` path) as text, with SQL
`->>` semantics: strings come back without JSON quotes, numbers and booleans
use their canonical JSON spelling, and objects and arrays return canonical
JSON text. A missing path and a JSON `null` both return the empty set (use
[`json_type`](#json_type) to tell them apart):

```
Post { title: json_text(.data->title) }
# "Hello" (not "\"Hello\"")

Post { meta: json_text(.data->meta) }
# canonical JSON text of the whole object, e.g. "{\"lang\":\"en\"}"
```

### Math Functions

#### abs

Return the absolute value of a number:

```
User { .name, abs_score: abs(.score) }
```

#### round

Round a float to the nearest integer (or to N decimal places with a second argument):

```
User { .name, rounded: round(.score) }
User { .name, rounded: round(.score, 2) }
```

#### ceil / floor

Round up or down to the nearest integer:

```
User { .name, up: ceil(.score), down: floor(.score) }
```

#### sqrt

Return the square root:

```
User { .name, root: sqrt(.score) }
```

#### pow

Raise a value to a power:

```
User { .name, squared: pow(.score, 2) }
```

### Date/Time Functions

#### now

Return the current timestamp, for use in filters, projections, and update assignments:

```
Event filter .ts < now() { .name }
Event { .name, checked_at: now() }
Event filter .name = "login" update { ts := now() }
```

`now()` is a runtime function, so it can only appear where expressions are
evaluated (filters, projections, `having`, `update` assignments). **Insert**
assignments accept literal values only: `insert Event { ts := now() }` fails
with `expected literal value`. A `datetime` column is stored as **epoch
microseconds** (see [Supported Types](#supported-types)), so seed inserted rows
with a microsecond literal, `ts := 1767225600000000` rather than the
seconds-since-epoch `ts := 1767225600`, and stamp them afterwards with
`update { ts := now() }` if needed. A seconds value is accepted and stores
cleanly, it just lands in January 1970: `extract("year", .ts)` on a row seeded
with `1752000000` returns `1970`.

Because a timestamp literal is written as that plain integer, a comparison
against a `datetime` column compares the underlying microseconds:
`Event filter .ts > 1752000000` means what it reads as, and agrees with the same
comparison on an `int` column. In the development build, an index on a
`datetime` column can serve integer equality and range predicates as well as
ordered pages. For example:

```powql
alter Event add index .ts
Event filter .ts >= 1767225600000000 order .ts desc limit 10
```

This asks for the latest ten events since 2026-01-01 00:00 UTC. Write epoch
**microseconds**, not milliseconds. Without the index, the engine can still
compare timestamps directly in encoded rows. Releases through v0.30.0 use
that scan for integer timestamp predicates even when an index exists.

#### extract

Extract a component from a datetime value. Supported components: `year`, `month`, `day`, `hour`, `minute`, `second`:

```
Event { .name, yr: extract("year", .ts) }
Event filter extract("month", .created_at) = 6
```

#### date_add

Add a duration to a datetime value. Units: `years`, `months`, `days`, `hours`, `minutes`, `seconds`:

```
Event { .name, next_week: date_add(.ts, 7, "days") }
```

#### date_diff

Return the difference between two datetime values in the given unit. The result
is **the first argument minus the second**, so it is negative when the first is
the earlier of the two:

```
Event { .name, age_days: date_diff(now(), .created_at, "days") }
# a row created 10 days ago: 10

Event { .name, backwards: date_diff(.created_at, now(), "days") }
# the same row: -10
```

The difference is computed in microseconds and then truncated toward zero by the
unit, so a 23-hour gap is `0` days.

Units, for both `date_diff` and `date_add`: `microsecond`, `millisecond`,
`second`, `minute`, `hour`, `day`, each also accepted in the plural and as
`us` / `ms` / `s` / `m` / `h` / `d`. There is no week, month or year unit; an
unrecognised unit yields the empty set rather than an error.

### CAST

Convert a value to a different type. The target type is given as a quoted
string after a comma: `cast(<expr>, "<type>")`.

```
User { .name, age_str: cast(.age, "str") }
User filter cast(.score, "int") > 50
```

Supported target types: `"int"`, `"float"`, `"str"`, `"bool"`.

### CASE WHEN

Conditional expression with multiple branches:

```
User {
  .name,
  label: case
    when .age > 30 then "senior"
    when .age >= 30 then "exactly30"
    else "young"
  end
}
```

CASE in a filter:

```
User filter case when .age > 30 then true else false end
```

CASE without ELSE returns null (Empty) when no branch matches:

```
User { .name, label: case when .age > 100 then "old" end }
# all labels will be null since no one is over 100
```

---

## JSON Documents

A `json` column stores a whole JSON document -- an object, an array, or a
scalar -- as a single value. You insert JSON as a string literal; PowDB
validates it, rejects malformed input, and stores a canonical binary form.

```
type Post {
  required id: int,
  data: json
}

insert Post {
  id := 1,
  data := "{\"author\": {\"name\": \"Ada\"}, \"tags\": [\"db\", \"powql\"], \"views\": 12}"
}
```

### Whole-document equality

A json column compares against a string literal as a *document*: the literal
is parsed and canonicalized exactly as it would be on insert, so key order
and whitespace in the literal do not matter, and a literal that is not valid
JSON is a typed error rather than an empty result.

```
Post filter .data = "{ \"views\": 12, \"author\": {\"name\": \"Ada\"} }"
# matches documents equal to {"author":{"name":"Ada"},"views":12}
```

Only `=` and `!=` compare documents; ordered comparisons (`<`, `>`, ...)
between a json column and text are refused. Scalars inside a document
compare through `->` paths and `json_text`.

### Path extraction with `->`

The `->` operator walks into a JSON document by object key or array index. It
binds tighter than any other operator, so `.data->author->name = "Ada"`
extracts first and compares second. A key that is not a bare identifier can be
written as a string:

```
Post { author: .data->author->name }        # object key
Post { first_tag: .data->tags->0 }           # array index (0-based)
Post { weird: .data->"has spaces!" }         # string-form key (double-quoted)
Post filter .data->views > 10                # extract, then compare
```

`->` extracts and scalarizes the value it lands on:

| JSON value at the path | PowQL value |
|---|---|
| string | `str` |
| integral number | `int` |
| non-integral number | `float` |
| `true` / `false` | `bool` |
| object or array | `json` (a sub-document) |
| JSON `null` | empty set |
| missing key or index | empty set |

Because both JSON `null` and a missing path scalarize to the empty set, use
[`json_type`](#json_type) when you need to tell them apart. Numeric JSON
values follow the numeric comparison rule: `.data->views = 10.0` matches an
integer node `10`, and the ordering operators behave the same way. There is
no coercion between numbers and strings; use `cast` for stringly numbers.

### Canonicalization semantics (important)

PowDB stores JSON in a canonical binary form, not as the text you typed. This
has user-visible consequences you must know:

- **Object key order is not preserved.** Keys are sorted bytewise on write, so
  `{"b":2,"a":1}` reads back as `{"a":1,"b":2}`. Do not depend on insertion
  order (this matches PostgreSQL's `jsonb`).
- **Duplicate keys are de-duplicated, last value wins.** `{"a":1,"a":2}`
  becomes `{"a":2}`.
- **Equal documents have equal bytes.** Two documents that differ only in key
  order or whitespace are equal, group together, and compare equal.
- **Numbers keep their int/float distinction** from the input text. Floating
  point values are IEEE 754 `f64`, with the usual precision limits.
- **Limits.** A single JSON value may not exceed 64MB, and nesting may not
  exceed a depth of 128 levels. Exceeding either is a typed error on insert.
- Invalid JSON or invalid UTF-8 is rejected on insert with a typed error; the
  value is never stored.

### Worked example

```
type Post { required id: int, data: json }

insert Post { id := 1, data := "{\"tags\":[\"db\"],\"author\":{\"name\":\"Ada\"},\"views\":12}" }
insert Post { id := 2, data := "{\"author\":{\"name\":\"Grace\"},\"views\":3}" }

# Extract nested fields. Note the canonical (sorted-key) output.
Post { .id, author: .data->author->name, views: .data->views }
# 1, "Ada",   12
# 2, "Grace", 3

# Filter on an extracted scalar.
Post filter .data->views > 10 { .id }
# 1

# Group, aggregate, and order by extracted values.
Post group .data->author->name {
  author: .data->author->name,
  views: sum(.data->views)
}
Post order .data->views desc limit 10 { .id, views: .data->views }

# Distinguish a missing key from a present one.
Post { .id, has_tags: json_type(.data->tags) }
# 1, "array"
# 2, (empty)   -- post 2 has no "tags" key

# Extract a sub-document (object/array come back as json text).
Post filter .id = 1 { sub: .data->author }
# {"name":"Ada"}
```

### JSON path indexes

Create a persistent B+tree index over an extracted scalar path by wrapping the
path in parentheses:

```powql
alter Post add index (.data->author->name)
alter Post add unique (.data->external_id)
```

Path indexes support equality and range filters. An index can also provide an
ascending or descending `order path limit K` scan without sorting the table.
Missing paths and explicit JSON null are valid indexed values and sort last in
both directions. `desc` reverses the ordering of the keys only, never the
NULLS-LAST placement: rows with a missing or JSON-null key stay at the end in
both `asc` and `desc`. Rows that share an equal key are not reordered by
direction either: an equal-key tie keeps its stable insertion (RID) order in
both `asc` and `desc`, so paging through ties is deterministic. Objects and
arrays are not valid path-index keys. Index creation, and every later write,
fails atomically if the indexed path resolves to one:
`expression index key must be scalar: v1:.data->"slug"`. Atomically means the
refused `insert` writes no row at all, so the table and the index cannot
disagree. Plan for it before indexing a path whose shape varies across
documents.
Unique path indexes ignore missing and JSON-null values, like nullable unique
column indexes.

Use `alter Post drop index (.data->author->name)` to remove a path index. If a
matching path index is absent, PowDB preserves the same query semantics with a
sequential scan.

### Current limitations

- **Ordering whole `json` columns** uses a total order (null < false < true <
  numbers < strings < arrays < objects). Numerically tied int/float values
  (`1` vs `1.0`) order deterministically with the int first; only byte-equal
  documents compare equal, so ordering, grouping, and equality always agree.
  A scalarized numeric path is different: through `->`, equality follows the
  numeric comparison rule while grouping keys stay strict, so `1` and `1.0`
  are one value to a filter and two values to a `group by`.
- The legacy string wire surface remains ambiguous for some values. Use the
  native typed client surface when exact Empty, string, Bytes, and JSON
  distinctions matter. Direct `->` intentionally maps both a missing path and
  explicit JSON null to Empty; `json_type()` is the supported way to
  distinguish them.

---

## Mutations

### INSERT

Insert a single row. Fields are assigned with `:=`:

```
insert User { name := "Alice", email := "alice@example.com", age := 30 }
insert User { name := "Bob", email := "bob@example.com" }
```

Omitted fields take their column's `default` if one is declared, otherwise null. Required fields must be provided unless they declare a default.

**Multi-row insert.** Separate row blocks with commas to insert many rows in a
single statement. Each block is independent and may set a different subset of
columns:

```
insert User
  { name := "Alice", email := "alice@example.com", age := 30 },
  { name := "Bob",   email := "bob@example.com" },
  { name := "Carol", email := "carol@example.com", age := 41 }
```

A multi-row insert is **one statement** rather than N, so it is the fastest
durable way to bulk-load, and over a network connection it is **one round trip**
instead of N. It is also one fsync: each row is its own WAL record, but the
statement's records are fsynced once, when the statement commits, so a 5000-row
batch costs one fsync against the 5000 the same rows cost as separate autocommit
statements. It's also
**all-or-nothing on validation**: if any row is invalid (missing a required
field, unknown column, bad type), the whole statement fails and *no* rows are
inserted. The result reports the number of rows inserted. (A mid-write *storage*
failure, e.g. the disk filling between rows, is the one exception and can
leave earlier rows written; wrap the insert in a transaction if you need a hard
rollback boundary.) The whole batch is also charged against
`POWDB_QUERY_MEMORY_LIMIT`, so an over-large batch errors rather than exhausting
memory.

**`returning`.** End an insert with `returning` to get the inserted row(s) back
(all columns) as a result set instead of a modified-count, so you don't need a
follow-up `SELECT` to read the row you just wrote:

```
insert User { name := "Alice", email := "alice@example.com", age := 30 } returning
```

This works for single- and multi-row inserts and returns over the same rows
path as a query, so a client gets the written rows in the same round trip.

### UPDATE

Update rows matching an optional filter. Supports both literal values and expressions:

```
# Set a literal value
User filter .name = "Alice" update { age := 31 }

# Update with an expression referencing the current row
User filter .name = "Alice" update { age := .age + 5 }

# Update all rows
User update { age := .age * 2 }

# Arithmetic in update
User filter .age > 28 update { age := .age + 1 }
```

End an update with `returning` to get the **post-update** row(s) back (all
columns) as a result set instead of a modified-count:

```
User filter .name = "Alice" update { age := 31 } returning
```

### DELETE

Delete rows matching an optional filter:

```
User filter .name = "Bob" delete
User filter .age < 18 delete
User filter .age > 60 delete
```

Delete all rows (use with care):

```
User delete
```

End a delete with `returning` to get the **pre-delete** row(s) back (all
columns) as a result set instead of a modified-count, useful for archiving or
auditing what you removed in the same round trip:

```
User filter .age < 18 delete returning
```

---

## Transactions

PowDB supports explicit transactions with `begin`, `commit`, and `rollback`. Statements executed between `begin` and `commit` are applied atomically -- either all succeed or none do. Use `rollback` to discard uncommitted changes.

**Failure handling (since v0.29.0):** a failed statement in an explicit
transaction aborts that transaction. Further queries and `commit` are refused
until `rollback`; fix the cause and begin a new transaction. This includes
parse/binding and read-query errors, not only writes. An aborted transaction
cannot commit the successful statements that preceded the error.

An autocommit data mutation has its own rollback boundary. A constraint or
execution failure does not leave an earlier matching row changed, and a later
query cannot commit that failed prefix. This live-process guarantee also applies
to WAL `off`; it does **not** add crash durability to that mode.

An I/O failure during commit is different: its outcome can be unknown. Close
and reopen/recover the database, inspect the durable state, and reconcile before
retrying. A dropped connection while waiting for a commit response is likewise
not proof that the commit failed. See [error recovery](errors.md#explicit-transaction-and-commit-recovery-errors).

### Syntax

```
begin
<statement1>
<statement2>
...
commit    # apply all changes
```

```
begin
<statement1>
<statement2>
...
rollback  # discard all changes
```

### Examples

Insert multiple rows atomically:

```
begin
insert User { name := "Alice", email := "alice@example.com", age := 30 }
insert User { name := "Bob", email := "bob@example.com", age := 25 }
commit
```

Roll back a change before it takes effect:

```
begin
insert User { name := "Charlie", email := "charlie@example.com", age := 40 }
rollback
# Charlie is not inserted
```

Mix reads and writes inside a transaction:

```
begin
insert Order { user_id := 1, total := 99.95 }
User filter .id = 1 update { order_count := .order_count + 1 }
commit
```

### Notes

- If a connection closes before `commit`, uncommitted changes are discarded (implicit rollback).
- Transactions are per-connection. Other connections do not see uncommitted rows.
- Nesting transactions is not supported -- calling `begin` inside an open transaction is an error.

### DDL is not transactional

**DDL must be run outside `begin` / `commit`.** A DDL statement issued while an
explicit transaction is open is refused with an error like:

```
cannot run create table inside an explicit transaction: DDL is not transactional
in PowDB, commit or roll back first
```

DDL applies immediately and irreversibly: `drop` unlinks the heap file and
rewrites the catalog on the spot, and `alter` rewrites every row in place.
`rollback` restores the catalog from disk, which by then already reflects the
DDL, so a `begin` / `drop` / `rollback` sequence would report success at every
step and leave the table permanently gone. Refusing the statement is the only
answer that does not silently destroy data.

Refused inside an explicit transaction:

| Statement | Refusal verb |
|---|---|
| `type T { ... }` | `create table` |
| `materialize V as ...` (creates a backing table) | `create table` |
| `alter T add column ...` | `alter table add column` |
| `alter T drop column ...` | `alter table drop column` |
| `alter T add index ...` / `alter T add unique ...` | `create index` |
| `alter T drop index ...` | `drop index` |
| `link T.x -> U on ...` / `alter T add link ...` | `create link` |
| `drop T` | `drop table` |

DML (`insert`, `update`, `delete`, `upsert`) and reads are unaffected -- those
are exactly what transactions are for. Run schema changes first, then open the
transaction:

```
type User { required name: str, age: int }   # DDL, outside the transaction
begin
insert User { name := "Alice", age := 30 }
insert User { name := "Bob", age := 25 }
commit
```

Making DDL transactional is a separate, deliberately deferred decision. Until it
lands, a migration that mixes schema changes and data changes is not atomic:
each DDL statement commits on its own, and a failure partway through leaves the
schema half-migrated. Plan migrations so each DDL step is independently safe to
re-run.

### Transaction size limit

The unflushed pages an explicit transaction accumulates cannot be spilled to
disk without breaking `rollback` (rollback works by *discarding* them), so they
are held in memory and charged against a **dirty-page budget** -- 256 MiB by
default, shared across every table. A transaction that would exceed it is
refused with:

```
cannot buffer more of this transaction: N unflushed pages exceed the
268435456 byte dirty-page budget, commit or roll back
```

This is a clean, typed refusal rather than an out-of-memory kill. `commit` (or
`rollback`) releases the buffer, so the fix is to split a very large bulk load
into several transactions. Operators can raise or lower the ceiling with the
server's `POWDB_DIRTY_PAGE_BUDGET` environment variable (bytes); see the
configuration table in the README.

### Concurrency behavior

Reads run in parallel, but PowDB has no MVCC and serializes writers through a
single write-admission gate. An **explicit** transaction holds that gate from
`begin` until `commit` or `rollback`, so every other connection that needs to
write waits for it. Reads are admitted from a separate pool until the
transaction's **first write**; that write closes the pool and drains it, waiting
for the reads already running and for nothing else, and from then on readers
wait too. Autocommit is different: an autocommit writer releases admission
before it waits on the fsync, so it does not pin the gate across a slow disk
sync.

Two rules follow:

- **Keep explicit transactions short.** Do the writes, `commit`, and get out. A
  transaction that has written and is then left open (waiting on application
  logic or a slow client) blocks every reader for as long as it stays open. A
  `begin` that has not written yet does not.
- **Prefer autocommit on read-mostly paths.** Wrap statements in `begin` /
  `commit` only when you need atomicity or bulk-load throughput. Do not hold a
  transaction open across reads.

A connection that waits on the gate longer than the server's transaction wait
timeout (5 seconds by default, set with `POWDB_TX_WAIT_TIMEOUT_MS`) fails
instead of blocking forever, returning an error like `transaction gate timeout
after 5000ms`. A client that sees this error is being told another explicit
transaction is holding the gate; the fix is a shorter transaction on the other
connection, not a longer timeout.

#### Explicit transactions have a maximum lifetime

Because one open transaction stalls every other connection, the **server** now
puts a ceiling on how long a single transaction may hold the gate. It is a
default-on behavior change, and it applies to legitimate long transactions
exactly as it applies to abusive ones.

- **Default: 300000 ms (5 minutes).** An explicit transaction that is still open
  after that is **rolled back** by the server, the gate is released, and the
  connection is sent a `Timeout`-class error and then closed:

  ```
  transaction exceeded the maximum lifetime of 300000ms and was rolled back;
  raise POWDB_TX_MAX_LIFETIME_MS if transactions on this server legitimately run longer
  ```

  The check runs at frame boundaries, so the effective ceiling is the budget
  plus whatever statement is in flight when it expires, not the budget exactly.
  If the budget expires while the server is writing a reply that cannot
  finish, the server closes the connection without sending the timeout error
  frame: the reply is already partly on the wire, and any further frame would
  be read as its payload. The client sees the connection close, usually
  mid-reply, and should treat an unexpected close during an open transaction
  exactly like a timeout. A transaction reaped while the connection is idle
  or between frames does receive the typed error. Operators see every reap in
  the server log and in `powdb_tx_reaped_total`.

  Everything the transaction had written and not committed is gone. There is no
  partial commit and no way to resume: the client must reconnect and start over.
- **The clock starts at `begin`** and is not extended by anything the client
  does afterwards. Sending more statements does not extend it, and neither does
  `PING`; the whole point is that a client cannot choose how long it holds the
  gate. It is also independent of `POWDB_IDLE_TIMEOUT`, which only bounds a
  *silent* connection.
- **The budget covers the reply, not just the statement.** A client that stops
  reading a large result set is reaped on the same deadline rather than parking
  the gate for the full response-write timeout.
- **Set `POWDB_TX_MAX_LIFETIME_MS` to raise it**, for example to `3600000` for a
  server whose migrations legitimately run for an hour.
- **Set `POWDB_TX_MAX_LIFETIME_MS=0` to turn it off entirely** and restore the
  pre-0.22 behavior, in which a client chooses how long it holds the gate. This
  is a real trade: with the bound disabled, one connection that opens a
  transaction and stops (or is killed at the wrong moment, or just loops on
  `PING`) blocks every other connection, readers included, for as long as it
  likes. Only turn it off when you control every client.
- Reaped transactions are counted at `powdb_tx_reaped_total` on the metrics
  endpoint, and each one logs a warning naming the peer and the budget. A
  non-zero and growing counter means the budget is too low for this workload, or
  some client is leaking transactions.

The embedded (in-process) API is unaffected: there is no connection and no
server-side reaper, so an embedded transaction lives until the caller ends it.

### Transactions and write throughput

By default PowDB runs in `WalSyncMode::Full`: every autocommit statement fsyncs the write-ahead log before returning, so each write is durable on its own. That fsync is the bottleneck for single-row writes -- on real disks, autocommit inserts top out around a few hundred rows per second.

Inside a transaction, a statement does not fsync: the durability point is the
`commit`, which fsyncs the WAL once before it is acknowledged. Records written
before the `commit` are not fsynced along the way. A large transaction that
outgrows the WAL's 64 KiB append buffer writes its records to the OS without
fsyncing them, and if the process or the machine dies before the `commit`,
replay skips them because they have no commit record. So a 5000-row transaction
costs one fsync instead of 5000, and it is fully durable either way:

```
begin
insert User { name := "u1", email := "u1@ex.com", age := 20 }
insert User { name := "u2", email := "u2@ex.com", age := 21 }
# ... thousands more ...
commit
```

In internal benchmarks, batching inserts this way ran roughly 50x faster than the same inserts in autocommit, with identical durability guarantees. Always wrap bulk loads in a transaction.

One caveat when you do this against a **server** (not the embedded API): the
whole load has to fit inside the maximum transaction lifetime described under
[Concurrency behavior](#concurrency-behavior), 300000 ms by default. A load that
runs longer is rolled back in full. Either split it into several transactions,
each comfortably inside the budget, or raise `POWDB_TX_MAX_LIFETIME_MS` on the
server for the duration of the load. Splitting is usually the better answer: the
gate is held for the entire transaction either way, so an hour-long transaction
means an hour with no other writer and no reader that needs the gate.

---

## DDL

### CREATE TABLE (type)

Create a new table. See [Schema Definition](#schema-definition):

```
type User {
  required name: str,
  required email: str,
  age: int
}
```

Re-declaring an existing type is an error (`type 'User' already exists`). Add
`if not exists` after the type name to make it a no-op instead, useful for
idempotent migrations:

```
type User if not exists {
  required name: str,
  age: int
}
```

`if not exists` never redefines an existing type; the original schema is left
untouched.

**A type no row of which could ever be stored is refused at declaration.** A
row must fit one 4 KB page, which leaves 4070 bytes for its data, and a row
carries a fixed per-column cost even when every value is missing. Declaring more
columns than that budget allows used to succeed and then fail on every insert,
including an insert that set no value at all. The refusal names both numbers:

```
cannot store any row of 'W': its 601 columns need 4894 bytes even with every
value missing, and a row must fit 4070 bytes; declare fewer columns
```

Nothing is created when it fires. The same check runs on
`alter <T> add column`, so a table cannot be widened past the budget either, and
the SQL frontend inherits it. A row whose *values* are large is a different
matter and is handled by overflow pages; this is about the columns themselves.

### ALTER TABLE

Add or drop columns on an existing table.

#### Add Column

```
alter User add column status: str
alter User add required active: bool       # only on an empty table (see note)
alter User add status: str                 # "column" keyword is optional
```

> A `required` column can only be added to an **empty** table: there is no
> default clause to backfill existing rows, so on a non-empty table it fails with
> `cannot add required column '…' to non-empty table '…': no default value to
> backfill existing rows with`. Add the column nullable, populate it, then tighten
> the constraint if needed.
>
> A refused ALTER changes nothing, on disk or in the log: every check runs before
> the statement is written to the WAL, so a later crash or `rollback` cannot
> apply it. Before this was fixed, the refused column was already in the log and
> the next crash or failed statement added it anyway.

#### Drop Column

```
alter User drop column email
alter User drop email                      # "column" keyword is optional
alter User drop column if exists email     # no-op if the column is absent
```

Dropping a column that does not exist is an error unless you add `if exists`,
in which case it is a clean no-op.

#### Add Index

Create a B+tree index on a column. Point lookups and range scans use indexes automatically, with no query hints:

```
alter User add index .email
alter User add index .age
alter User add index if not exists .email  # accepted for symmetry
```

Indexes are persistent (BIDX format in the data directory) and survive restart. Re-running `add index` on an existing index is already a no-op, so `if not exists` is accepted but does not change behavior.

**Two indexes cannot share a file name.** A column index is stored in
`<table>_<column>.idx`, so an index on `a.b_c` and one on `a_b.c` would both be
`a_b_c.idx`, and each would overwrite the other. Whichever comes second is
refused:

```
cannot create an index on 'a_b.c': its file 'a_b_c.idx' is already used by the
index on 'a.b_c'. Index files are named '<table>_<column>.idx', so these two
names collide; use a table or column name that does not produce the same file name
```

File names that differ only in letter case collide too, because they are one
file on a case-insensitive file system (macOS, Windows): an index on `T.A` and one
on `T.a` would both be `T_A.idx` there. The second is refused on every platform,
and the error names both files.

This covers every way a column index is made: `add index`, `add unique`, a
`unique` field in a `type` declaration, and the SQL frontend's `UNIQUE` columns
and `CREATE [UNIQUE] INDEX`. A `type` with a colliding `unique` field is refused
whole, so the type is not created without its uniqueness. A data directory
written by an earlier version can already hold such a pair, or two types whose
names differ only in letter case: it still opens, and the server logs an error
naming both. Drop one and re-create it under a name that does not collide.

**One exception to "range scans use indexes automatically": a `bytes` column.**
Index keys for a variable-length type carry a length prefix, so the index orders
bytes keys by length before content, while every other path orders them
bytewise. That disagreement made an index-backed `.y >= "\\x0102"` silently drop
every stored value of a different length, the row holding `\\xff` included. `<`,
`<=`, `>` and `>=` on a bytes column are therefore answered by the scan, which
gets the order right, and the plan is a filtered scan rather than a range scan.
Equality still uses the index: that encoding is injective, so a point lookup
keeps its plan and its speed. A `uuid` column is unaffected and keeps its index
for bounds, because a uuid key is a fixed 16 bytes with no length prefix.

Index a scalar JSON path by parenthesizing the complete expression:

```powql
alter Post add index (.data->author->name)
alter Post add index if not exists (.data->score)
```

The base must be an unqualified stored `json` column, and every segment must be
an object key or non-negative array index. Parentheses are required for path
indexes and are reserved for that syntax in v0.13.

#### Add Unique

Create a unique B+tree index on a column, enforcing that no two non-null rows share a value:

```
alter User add unique .email
alter User add unique if not exists .email  # no-op if already indexed
alter Post add unique (.data->external_id)
```

The command first scans the existing data: if any duplicate (non-null) value is already present, it fails and the index is not created. Without `if not exists` it also fails if the column already has an index, since there is no in-place index upgrade (drop and recreate the table to change an existing index's uniqueness); with `if not exists` an already-indexed column is a no-op. Once created, the constraint is enforced on every subsequent insert/update/upsert and survives restart.

#### Drop Index

Remove any index `add index` or `add unique` can create, on a stored column or
on a JSON path:

```powql
alter User drop index .email
alter User drop index if exists .email
alter Post drop index (.data->author->name)
alter Post drop index if exists (.data->author->name)
```

Without `if exists`, dropping an index that does not exist is an error
(`index on 'User.email' does not exist`). Queries keep their answers: a filter
the index served falls back to a sequential scan, which `explain` shows. The
drop is durable across a restart and crash recovery, and a later backup no
longer carries the index file.

A unique index is also the column's uniqueness constraint, so dropping it lets
later writes store duplicates, and an `upsert ... on` that column is refused
until a unique index is back. This holds for a field declared `unique` in its
type too. Re-adding it with `alter User add unique .email` checks the existing
rows first and fails if duplicates have appeared.

One unique index cannot be dropped while a link uses it: the one on a link's
target key, because the link reads that key as a to-one relationship. The
refusal names the link; drop it first with `drop link Post.author`. Dropping
an index is refused inside an explicit transaction, like all DDL.

### DROP TABLE

Remove a table entirely:

```
drop User
drop if exists User                        # no-op if the type is absent
```

Dropping a type that does not exist is an error unless you add `if exists`.

**`drop` will not remove a materialized view.** `drop V` on a view is refused
with `'V' is a materialized view; use 'drop view V'`, and `drop if exists V`
gives the same refusal rather than treating it as absent. Before this release it
removed the view's backing table and left the definition behind, so the view
stayed registered, still went dirty on writes to its source, and reported a
missing table on every read, across restarts. See
[Materialized Views](#materialized-views).

---

## Introspection

Discover what exists in the database without any protocol extensions. The
commands below return ordinary result rows, so any client consumes them like a
normal query.

### schema

List every type (table). One row per type: its name and its column count.

```
schema
```

| name | columns |
|------|---------|
| User | 3       |
| Post | 2       |

### schema links

List every declared [entity link](#entity-links-relationship-traversal). One row per link, ordered by
owner then link name, so output is stable across runs and restarts.

```
schema links
```

| owner | name   | target  | local_key  | target_key | cardinality |
|-------|--------|---------|------------|------------|-------------|
| Order | user   | User    | user_id    | id         | to-one      |
| User  | orders | Order   | id         | user_id    | to-many     |

- **cardinality** is `to-one` when the target key is unique, `to-many`
  otherwise, re-derived from the schema as it stands now. Adding or removing
  uniqueness on the target key changes this column without re-declaring the
  link, so it never disagrees with what a traversal does.
- An empty catalog (or one with no links) returns zero rows, not an error.
- `links` is matched contextually, not reserved: `describe links` still
  describes a table named `links`, and only the exact spelling `schema links`
  is the link listing.

### describe

Describe one type: its columns with type and nullability, plus which columns are
indexed. `describe <Type>` and `schema <Type>` are equivalent.

```
describe User
schema User        # alias for `describe User`
```

| column | type | nullable | index  |
|--------|------|----------|--------|
| id     | int  | false    | unique |
| name   | str  | false    |        |
| email  | str  | true     | index  |

- **nullable** is `false` for `required` columns, `true` otherwise.
- **index** is `unique` for a unique index, `index` for a plain index, empty
  when the column is not indexed.

Entity links touching the type are **appended after the column rows** with
`type = "link"`, so the column rows stay byte-identical to a link-free
catalog. Outgoing links come first, ordered by name; links declared on other
types that target this one follow, ordered by owner then name and written as
`Owner.name`:

```
describe User
```

| column      | type | nullable | index                             |
|-------------|------|----------|-----------------------------------|
| id          | int  | false    | unique                            |
| name        | str  | false    |                                   |
| company_id  | int  | true     |                                   |
| company     | link | NULL     | -> Company (to-one, company_id -> id) |
| orders      | link | NULL     | -> Order (to-many, id -> user_id) |
| Order.user  | link | NULL     | <- Order (to-one, user_id -> id)  |

- The direction marker in **index** is `->` for the type's own (outgoing)
  links and `<-` for links targeting it; the keys shown are always the
  owner's `local_key -> target_key` as declared.
- **nullable** is Empty on link rows (the CLI prints it as `NULL`):
  nullability does not apply to a link.
- The `to-one` / `to-many` label is re-derived from the target key's current
  uniqueness on every call, so it cannot contradict the `unique` shown on the
  target key's own row, or what a traversal actually does.

Describing a type that does not exist is an error (`table 'Ghost' not found`).
Introspection always reflects the **current** schema: it is never served from a
stale cached plan.

---

## Reserved Words and Quoting

PowQL keywords cannot be used **bare** as type or column names. For example,
`type Post { type: str }` fails with:

```
syntax error: 'type' is a reserved word and cannot be used as a field name;
rename it or quote it as `type`
```

> **Breaking change (v0.10):** `schema` and `describe` are now keywords.
> A lowercase bare identifier named `schema` or `describe` that parsed in
> earlier releases must now be backtick-quoted (`` `schema` ``). Keyword
> matching is case-sensitive, so capitalized names like `type Schema { … }`
> are unaffected.

To use a reserved word as an identifier anyway, wrap it in **backticks**. A
backtick-quoted identifier is always a plain name, never a keyword, and works
everywhere an identifier is accepted: DDL field lists, `insert`/`update`/
`upsert` assignments, filters, projections, ordering, and index DDL:

```
type Post { required `type`: str, `order`: int }
insert Post { `type` := "news", `order` := 1 }
Post filter .`type` = "news" { .`type`, .`order` }
Post order .`order` asc
alter Post add index .`order`
```

Backticks quote a reserved word so it can be used as an identifier. They do
not widen what a **stored** name may contain: the catalog accepts letters,
digits and underscores only, so `` type Person { `full name`: str } `` is
refused with `invalid column name 'full name': must contain only letters,
digits, and underscores`, and a table name is checked the same way. Backticks
do carry arbitrary characters in a **projection alias**, which is not stored:
`` Post { `full name`: .title } `` returns a column headed `full name`.

> In filter/projection/order positions, a plain dotted reference like `.type`
> also works, because dotted field references bypass keyword lookup. Backtick
> quoting is required in bare-identifier positions (DDL field names, assignment
> targets) and is accepted everywhere for consistency.

### Complete keyword list

The following words are reserved (derived from the lexer's keyword table). This
includes the boolean literal words `true` and `false`:

```
abs, add, alter, and, as, asc, auto, avg, begin, between, case, cast, ceil,
column, commit, concat, conflict, count, cross, date_add, date_diff, default,
delete, dense_rank, desc, describe, distinct, drop, else, end, exists,
explain, extract, false, filter, floor, group, having, in, index, inner,
insert, is, join, json_text, json_type, left, length, let, like, limit, link,
lower, match, materialize, materialized, max, min, multi, not, now, null,
offset, on, or, order, outer, over, partition, pow, rank, raw, refresh,
required, returning, right, rollback, round, row_number, schema, select, sqrt,
substring, sum, then, transaction, trim, true, type, union, unique, update,
upper, upsert, view, when
```

---

## Materialized Views

Materialized views store the result of a query as a physical table. PowDB automatically refreshes views when underlying data changes.

### Create

Define a view with `materialize ... as`:

```
materialize OldUsers as User filter .age > 28
materialize UserNames as User { .name }
materialize ActiveUsers as User filter .status = "active" { .name, .email }
```

The view's backing table types each column from the values across ALL result
rows; a null never constrains the type, and a column that is null in every
row (or a view with no rows) stores as `str`. A projection is typed per row,
so an expression like `.tags ?? 0` can yield json in one row and int in
another: that statement is rejected with a typed error rather than stored,
and a `refresh` whose fresh rows no longer fit the types frozen at create
time fails the same way, keeping the view's previous contents. Drop and
recreate the view to change its column types.

### Query

Query a materialized view exactly like a table:

```
OldUsers
OldUsers filter .name = "Alice"
count(OldUsers)
```

### Auto-Refresh

When the underlying table changes (insert, update, or delete), PowDB marks dependent views as dirty. The next time you query a dirty view, it is automatically refreshed before returning results. No stale reads.

### Manual Refresh

Force a refresh explicitly:

```
refresh OldUsers
```

### Drop

Remove a materialized view:

```
drop view OldUsers
drop view if exists OldUsers               # no-op if the view is absent
```

Note: `drop view` removes the view. Plain `drop` (without `view`) drops a table. As with `drop table`, `if exists` turns a missing view into a no-op instead of an error.

---

## Window Functions

Window functions compute a value for each row based on a window of rows. They do not reduce the number of rows.

### Syntax

```
<Table> { .field, <func> over (partition .key order .sort_key) }
```

### ROW_NUMBER

Assign a sequential number to each row within its partition:

```
User { .name, .dept, rn: row_number() over (partition .dept order .age) }
```

### RANK / DENSE_RANK

Assign a rank based on the ORDER BY expression. `RANK` leaves gaps for ties; `DENSE_RANK` does not:

```
User { .name, r: rank() over (order .score desc) }
User { .name, dr: dense_rank() over (partition .dept order .score desc) }
```

### Aggregate Windows

SUM, AVG, MIN, MAX can be used as window functions:

```
User { .name, .salary, dept_avg: avg(.salary) over (partition .dept) }
User { .name, running_total: sum(.amount) over (order .date) }
```

---

## UPSERT

Insert a row or update it if a conflict occurs on a specified key column.

### Syntax

```
upsert <Table> on .<key_column> { <assignments> } [on conflict { <conflict_assignments> }]
```

The key column (specified after `on`) is used to detect conflicts. If a row with a matching key already exists, the row is updated with the provided assignments (or the conflict-specific assignments if `on conflict` is given). If no match exists, a new row is inserted.

> **Breaking change (since 0.4.7):** the `on` column must be **unique**: declare it with the `unique` modifier (`unique email: str`) or `alter <Table> add unique .<col>`. Upserting on a non-unique column is rejected with an error. This closes a prior bug where `upsert` on a non-unique column could silently create duplicate-key rows.

### Examples

These examples assume `email` is declared `unique` (`unique email: str`). The
`on` column must be unique, per the note above, or the upsert is rejected.

Basic upsert (insert or replace all fields on conflict):

```
upsert User on .email { name := "Alice", email := "alice@example.com", age := 30 }
```

Upsert with explicit conflict handling (only update specific fields on conflict):

```
upsert User on .email { name := "Alice", email := "alice@example.com", age := 30 }
  on conflict { age := 30 }
```

If a row with `email = "alice@example.com"` already exists, only the `age` field is updated instead of replacing the entire row.

---

## EXPLAIN

Inspect the query plan without executing it:

```
explain User filter .age > 25 order .age desc limit 10 { .name, .age }
```

Returns the plan tree that the executor would run. Useful for understanding whether indexes are being used and how the engine structures a query.

---

## Prepared Queries

PowDB supports prepared queries for high-performance repeated operations. The query is parsed and planned once, then executed repeatedly with different literal values.

### How It Works

1. **Prepare** -- Parse and plan the query once. The engine counts the literal slots.
2. **Execute** -- Supply new literal values for each execution. The engine substitutes them into the cached plan.

Prepared queries skip the lexer, parser, planner, and plan-cache lookup on every execution after the first. This is PowDB's equivalent of SQLite's `prepare_cached`.

### Literal Slot Order

Literals are substituted in the order they appear in the source query, left to right. For example:

```
insert User { name := "seed", email := "seed@ex.com", age := 0 }
# 3 literal slots: [0] = name, [1] = email, [2] = age
```

```
User filter .name = "seed" update { age := 0 }
# 2 literal slots: [0] = filter value, [1] = assignment value
```

### Fast Paths

PowDB detects common prepared-query shapes and optimizes them:

- **Insert fast path** -- When all assignment values are plain literals, column indices are resolved once at prepare time. Each execution builds the row directly from the literal slice with zero plan cloning.
- **Point update fast path** -- When the query is `T filter .pk = ? update { col := ? }` with an indexed primary key and a fixed-size target column, the engine performs a single B-tree lookup and patches raw bytes in place. No plan clone, no allocations.

### API Usage (Rust)

```rust
let prep = engine.prepare(
    r#"insert User { name := "x", email := "x@e.com", age := 0 }"#
)?;

for i in 0..1000 {
    engine.execute_prepared(&prep, &[
        Literal::String(format!("user{i}")),
        Literal::String(format!("u{i}@ex.com")),
        Literal::Int(20 + i),
    ])?;
}
```

---

## Type System

PowQL has eight data types plus a null representation.

| Type | PowQL Name | Rust Mapping | Size | Description |
|---|---|---|---|---|
| Integer | `int` | `i64` | 8 bytes | 64-bit signed integer |
| Float | `float` | `f64` | 8 bytes | IEEE 754 double precision |
| Boolean | `bool` | `bool` | 1 byte | `true` or `false` |
| String | `str` | `String` | Variable | UTF-8 text |
| DateTime | `datetime` | `i64` (epoch microseconds) | 8 bytes | Unix timestamp in microseconds |
| UUID | `uuid` | `[u8; 16]` | 16 bytes | 128-bit identifier |
| Bytes | `bytes` | `Vec<u8>` | Variable | Raw binary data |
| JSON | `json` | canonical binary | Variable | JSON document; see [JSON Documents](#json-documents) |
| Null | (empty) | `Value::Empty` | 0 bytes | Absence of a value |

### Nullability

- Fields marked `required` in the schema cannot be null.
- All other fields are nullable by default.
- Use `is null` / `is not null` to check for null values.
- The `??` coalesce operator provides a fallback for null values.
- Aggregate functions skip null values (except `count(*)` which counts all rows).

### Type Coercion

- `concat` coerces all arguments to strings: `concat(.name, " age=", .age)` produces `"Alice age=30"`.
- Arithmetic on mixed int/float promotes to float.
- Ordered comparisons (`<`, `<=`, `>`, `>=`) between incompatible types evaluate
  to false. `=` and `!=` compare strictly per type, except int against float
  (numeric) and json against str (parsed as a document).
- **An `int` column refuses a float that is not exactly that integer**, on
  insert and on update alike: `column 'n' is int and 30.7 is not a whole number
  in range; write an integer`. Before this release `30.7` was stored as `30`,
  `-0.5` as `0`, and `1e300` as `i64::MAX`. `30.0` is still accepted and stores
  `30`.
- A literal compared against a `datetime`, `uuid` or `bytes` column is coerced
  once, before execution, so the scan, the compiled predicate, the index probe
  and a mutation's discovery scan all read the same value. A literal that cannot
  be coerced is a typed error rather than a filter that quietly matches nothing.

---

## PowQL vs SQL Cheat Sheet

| Operation | PowQL | SQL |
|---|---|---|
| **Select all** | `User` | `SELECT * FROM User` |
| **Select columns** | `User { .name, .age }` | `SELECT name, age FROM User` |
| **Alias** | `User { full_name: .name }` | `SELECT name AS full_name FROM User` |
| **Where** | `User filter .age > 30` | `SELECT * FROM User WHERE age > 30` |
| **AND / OR** | `User filter .a > 1 and .b < 5` | `... WHERE a > 1 AND b < 5` |
| **Order** | `User order .age desc` | `... ORDER BY age DESC` |
| **Multi-sort** | `User order .age asc, .name desc` | `... ORDER BY age ASC, name DESC` |
| **Limit** | `User limit 10` | `... LIMIT 10` |
| **Offset** | `User offset 20 limit 10` | `... LIMIT 10 OFFSET 20` |
| **Distinct** | `User distinct { .name }` | `SELECT DISTINCT name FROM User` |
| **Count** | `count(User)` | `SELECT COUNT(*) FROM User` |
| **Count where** | `count(User filter .age > 30)` | `SELECT COUNT(*) FROM User WHERE age > 30` |
| **Count distinct** | `count(distinct User { .name })` | `SELECT COUNT(DISTINCT name) FROM User` |
| **Sum** | `sum(User { .age })` | `SELECT SUM(age) FROM User` |
| **Avg** | `avg(User { .age })` | `SELECT AVG(age) FROM User` |
| **Min / Max** | `min(User { .age })` | `SELECT MIN(age) FROM User` |
| **Group By** | `User group .status { .status, count(.name) }` | `SELECT status, COUNT(name) FROM User GROUP BY status` |
| **Having** | `User group .status having count(.name) > 5 { .status }` | `... GROUP BY status HAVING COUNT(name) > 5` |
| **Inner Join** | `User as u join Order as o on u.id = o.user_id` | `SELECT * FROM User u JOIN Order o ON u.id = o.user_id` |
| **Left Join** | `User as u left join Order as o on u.id = o.user_id` | `... LEFT JOIN Order o ON u.id = o.user_id` |
| **Right Join** | `User as u right join Order as o on u.id = o.user_id` | `... RIGHT JOIN Order o ON u.id = o.user_id` |
| **Cross Join** | `User as u cross join Product as p` | `... CROSS JOIN Product p` |
| **IN list** | `User filter .age in (25, 30)` | `... WHERE age IN (25, 30)` |
| **NOT IN** | `User filter .name not in ("Alice")` | `... WHERE name NOT IN ('Alice')` |
| **IN subquery** | `User filter .name in (VIP { .name })` | `... WHERE name IN (SELECT name FROM VIP)` |
| **BETWEEN** | `User filter .age between 20 and 30` | `... WHERE age BETWEEN 20 AND 30` |
| **LIKE** | `User filter .name like "A%"` | `... WHERE name LIKE 'A%'` |
| **IS NULL** | `User filter .age is null` | `... WHERE age IS NULL` |
| **IS NOT NULL** | `User filter .age is not null` | `... WHERE age IS NOT NULL` |
| **Coalesce** | `.age ?? 0` | `COALESCE(age, 0)` |
| **CASE WHEN** | `case when .age > 30 then "old" else "young" end` | `CASE WHEN age > 30 THEN 'old' ELSE 'young' END` |
| **UNION** | `A union B` | `A UNION B` |
| **UNION ALL** | `A union all B` | `A UNION ALL B` |
| **Insert** | `insert User { name := "Alice", age := 30 }` | `INSERT INTO User (name, age) VALUES ('Alice', 30)` |
| **Update** | `User filter .id = 1 update { age := 31 }` | `UPDATE User SET age = 31 WHERE id = 1` |
| **Update expr** | `User update { age := .age + 1 }` | `UPDATE User SET age = age + 1` |
| **Delete** | `User filter .id = 1 delete` | `DELETE FROM User WHERE id = 1` |
| **Create table** | `type User { required name: str }` | `CREATE TABLE User (name TEXT NOT NULL)` |
| **Drop table** | `drop User` | `DROP TABLE User` |
| **Alter add** | `alter User add column status: str` | `ALTER TABLE User ADD COLUMN status TEXT` |
| **Alter drop** | `alter User drop column status` | `ALTER TABLE User DROP COLUMN status` |
| **Create index** | `alter User add index .email` | `CREATE INDEX ON User (email)` |
| **Unique column** | `type User { unique email: str }` | `CREATE TABLE User (email TEXT UNIQUE)` |
| **Add unique** | `alter User add unique .email` | `CREATE UNIQUE INDEX ON User (email)` |
| **Create view** | `materialize V as User filter .active = true` | `CREATE MATERIALIZED VIEW V AS SELECT * FROM User WHERE active` |
| **Refresh view** | `refresh V` | `REFRESH MATERIALIZED VIEW V` |
| **Drop view** | `drop view V` | `DROP MATERIALIZED VIEW V` |
| **Upper** | `upper(.name)` | `UPPER(name)` |
| **Lower** | `lower(.email)` | `LOWER(email)` |
| **Length** | `length(.name)` | `LENGTH(name)` |
| **Trim** | `trim(.name)` | `TRIM(name)` |
| **Substring** | `substring(.name, 1, 3)` | `SUBSTRING(name, 1, 3)` |
| **Concat** | `concat(.name, " ", .email)` | `CONCAT(name, ' ', email)` |

### Key Syntactic Differences

| Concept | PowQL | SQL |
|---|---|---|
| Field reference | `.field` (dot prefix) | `field` (bare identifier) |
| Assignment | `:=` | `=` or `SET col = val` |
| Table definition | `type Name { ... }` | `CREATE TABLE Name (...)` |
| Required/NOT NULL | `required field: type` | `field TYPE NOT NULL` |
| Unique constraint | `unique field: type` | `field TYPE UNIQUE` |
| String literals | `"double quotes"` | `'single quotes'` |
| Query shape | Pipeline: `Table verb verb { proj }` | Clausal: `SELECT proj FROM Table WHERE ... ORDER BY ...` |
| Aggregates | Wrapping: `count(Table filter ...)` | Inline: `SELECT COUNT(*) FROM Table WHERE ...` |
| Materialized views | `materialize Name as Query` | `CREATE MATERIALIZED VIEW Name AS Query` |

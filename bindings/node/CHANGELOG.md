# Changelog

Changes to `@zvndev/powdb-embedded`, the embedded PowDB native addon for Node.

Releases before this file existed are recorded in the [repository
CHANGELOG](https://github.com/ZVN-DEV/powdb/blob/main/CHANGELOG.md), which
covers every PowDB crate and package in one place. The embedded package and
engine versions move together.

## Unreleased

## 0.30.0 - 2026-12-11

### Changed

- The bundled engine is PowDB 0.30.0. A backslash in a `like` pattern now
  escapes the next `%`, `_` or backslash, so a pattern that relied on a
  backslash matching itself must double it, and a full scan over a corrupt
  overflow chain now fails instead of reading the row as empty. See the
  upgrade notes in the [repository
  CHANGELOG](https://github.com/ZVN-DEV/powdb/blob/main/CHANGELOG.md).
- Built with `@napi-rs/cli` 3.12. Its generated binding exports
  `__napiBindingTarget` (`'native'` for the prebuilt addon), which
  `index.d.ts` now declares. The package entry re-exports it by name, so an
  ESM named import sees the same exports as `require`.

## 0.29.2 - 2026-11-06

### Performance

- Eligible unindexed integer membership filters compile their bounded key set
  once, and inline scans reuse immutable decoding metadata. Query results,
  JavaScript APIs, stored formats, memory limits and default durability are
  unchanged. Unsupported shapes retain their existing execution paths.

## 0.29.1 - 2026-11-04

### Performance

- Eligible indexed membership reads avoid full-table scans, and eligible
  fixed-width multiaggregate reports use streaming state instead of retaining
  input rows. Point queries and integer filters also do less repeated work.
  The JavaScript API, stored formats, memory allowance and default durability
  are unchanged; unsupported query shapes retain their existing paths.

## 0.29.0 - 2026-10-08

### Changed

- The embedded addon version moves in lockstep with the 0.29.0 engine.
  The JavaScript API shape is unchanged, but engine errors now include the new
  transaction-safety cases: after a failed statement in an explicit transaction,
  callers must `ROLLBACK` before doing more work, and an uncertain commit outcome
  should be reconciled rather than blindly retried.

## 0.28.0 - 2026-09-07

### Fixed

- Engine failures now carry the classification the server puts on the wire.
  Every one of them reached JavaScript as a flat `query_failed` with no class,
  so an embedded caller could not tell a unique-constraint violation from a
  parse error without matching on message text, while a caller of the networked
  `@zvndev/powdb-client` could read the error class for the identical failure.
  Six codes were added (`parse_error`, `timeout`, `size_exceeded`,
  `readonly_refused`, `constraint_violation`, `cancelled`), and every error now
  also carries `errorClass`, numbered exactly as `docs/errors.md` numbers it.
- `Database.open("")` and `Database.open("/some/regular/file")` surfaced the raw
  OS error ("No such file or directory", "Not a directory"), which says nothing
  about what the argument was for. Both are `invalid_argument` now, with a
  message naming the problem.
- `Database.openWithMemoryLimit(dir, NaN)` opened the database with a silently
  coerced zero-byte budget. A non-integer, negative or non-finite budget is
  refused as `invalid_argument`.
- An `undefined` parameter bound a PowQL `null`, so a caller who read a missing
  property off an object silently ran a different query. It is refused with a
  message saying to pass `null` for a null.
- `Database.open` and its three sibling factories carry `errorClass` too, and
  napi's coercion statuses are rewritten there as well. The loader wrapped only
  writable function properties, and napi defines `#[napi(factory)]` statics as
  non-writable, so the four ways to obtain a handle were the one surface with no
  classification while the shipped `.d.ts` promised it on every entry point. A
  host branching on `err.errorClass`, or on a rewritten `err.code`, around
  `Database.open(configuredPath)` matched no branch. The exported class is now a
  subclass owning classifying statics, with `Symbol.hasInstance` kept pointing at
  the native class so `instanceof` is unchanged.
- Errors raised by generated argument coercion carried napi's own status names
  (`StringExpected`, `InvalidArg`) rather than any of this package's codes. They
  are reported as `invalid_argument`.
- The "cannot find native binding" message on an unsupported platform blamed a
  known npm bug with optional dependencies. This package ships no optional
  dependencies, so that advice sent readers to reinstall forever. The message
  now names the platforms that have prebuilt binaries and says to build from
  source elsewhere, under the code `unsupported_platform`.
- The README's typed-results sample read `.rows` off `NativeQueryResult` without
  narrowing on `kind`, so it could not be pasted into a TypeScript project.

### Changed

- The package entry point is `loader.js` rather than the generated `index.js`.
  It is what attaches `errorClass`, rewrites napi's coercion status names, and
  replaces the load-failure message; the generated file cannot be hand-edited.
  It re-exports everything `index.js` exports, plus `SUPPORTED_PLATFORMS` and
  `ERROR_CLASS_BY_CODE`.

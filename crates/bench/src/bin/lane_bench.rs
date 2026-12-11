//! Per-lane paired performance harness, frozen at the v0.30.0 baseline.
//!
//! Four lanes, each a list of named workloads over deterministic, seeded
//! fixtures:
//!
//! * Lane A, ordered reads and paging (`a.*`), on the `Post` fixture.
//! * Lane B, grouped aggregates (`b.*`), on the `Post` fixture.
//! * Lane C, nested and indexed access (`c.*`), on the `Note` fixture.
//! * Lane D, the write path with default durability plus a mixed read/write
//!   load through a real `powdb-server` process (`d.*`).
//!
//! The `Post` fixture comes in two row shapes: `narrow` (about 270 bytes per
//! row) and `wide` (about 1 KB per row). Every query runs with the engine's
//! default 256 MiB query memory budget and default WAL durability. A query
//! that fails (for example with a memory-budget error) is recorded as an
//! `error` outcome with its message and time-to-error; it is the measurement,
//! not a harness failure.
//!
//! # Modes
//!
//! Orchestrate (the default): seed the fixtures once, then run `--rounds`
//! alternating rounds. In each round every fixture is measured by the control
//! binary and by this binary in separate subprocesses, the order flipping
//! between rounds, so both engines see the same files and the same machine
//! minutes apart.
//!
//! ```text
//! lane-bench --preset quick --lanes a,b,c,d \
//!     --baseline-bin /path/to/control/lane_bench \
//!     --baseline-server-bin /path/to/control/powdb-server \
//!     --server-bin /path/to/candidate/powdb-server \
//!     --work-dir /path/on/a/real/disk --output lanes.json
//! ```
//!
//! Without `--baseline-bin` it measures this binary alone. Without server
//! binaries the mixed-load workloads are recorded as `skipped`.
//!
//! The `--measure` mode is what the orchestrator runs in each subprocess; it
//! prints one JSON object per sample on stdout.
//!
//! Presets (`--preset`): `tiny` (smoke test, 2K rows), `quick` (100K only),
//! `standard` (100K/250K/1M narrow, 100K/250K wide, 1M note parents) and
//! `full` (standard plus 1M wide). `--posts narrow:1000000,wide:250000`,
//! `--notes 1000000` and `--write-rows 100000` override the preset lists.
//!
//! # Output
//!
//! One JSON document: `schema`, `config`, `fixtures` (seed timings), every
//! sample (`samples`), and per-workload `summaries` with medians, spread,
//! error kinds, the control/candidate improvement factor and whether the
//! control and candidate returned the same answers (`answers_match`, a hash
//! of the canonical result rows; float values are rounded to 9 significant
//! digits so a reordered summation does not count as a different answer).

use powdb_query::executor::Engine;
use powdb_query::result::QueryResult;
use powdb_server::protocol::Message;
use powdb_storage::types::Value;
use serde_json::{json, Value as Json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const SCHEMA: u64 = 1;
const BASE_TS: i64 = 1_700_000_000_000_000;
const STATUSES: [&str; 5] = ["active", "pending", "archived", "draft", "flagged"];
const WORDS: [&str; 16] = [
    "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india", "juliet",
    "kilo", "lima", "mike", "november", "oscar", "papa",
];
const POST_DDL: &str = "type Post { required id: int, required user_id: str, required title: str, required status: str, required score: int, required rating: float, required created_at: datetime, required updated_at: datetime, required body: str }";
const NARROW_BODY: usize = 160;
const WIDE_BODY: usize = 900;
/// Per-op samples for the point-lookup batch and the per-statement writes.
const POINT_LOOKUPS: usize = 20_000;
const WRITE_OPS: usize = 500;
const OVERFLOW_VALUE_BYTES: usize = 5_000;
/// Budget for the one untimed reference run of a query that exceeds the
/// default budget on every timed run (see `run_read_workload`).
const REFERENCE_BUDGET_BYTES: usize = 4 << 30;

// ───── Small utilities ──────────────────────────────────────────────────────

fn mix(x: u64) -> u64 {
    // SplitMix64 finalizer: a fixed, dependency-free hash for the fixtures.
    let mut z = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn gcd(a: usize, b: usize) -> usize {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

/// A multiplier coprime with `n`, so `(i * m) % n` is a permutation of 0..n.
fn permutation_multiplier(n: usize) -> usize {
    [7919, 7927, 7933, 7937, 7949, 7951, 7963]
        .into_iter()
        .find(|m| gcd(*m, n) == 1)
        .unwrap_or(1)
}

fn arg(args: &[String], key: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == key).map(|w| w[1].clone())
}

fn arg_or<T: std::str::FromStr>(args: &[String], key: &str, default: T) -> Result<T> {
    match arg(args, key) {
        Some(v) => v
            .parse::<T>()
            .map_err(|_| format!("invalid value for {key}: {v}").into()),
        None => Ok(default),
    }
}

fn fnv1a(hash: &mut u64, bytes: &[u8]) {
    for b in bytes {
        *hash ^= u64::from(*b);
        *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

fn render_value(v: &Value) -> String {
    match v {
        Value::Float(f) => format!("{f:.8e}"),
        other => format!("{other:?}"),
    }
}

/// Canonical fingerprint of a query result: row order is kept for ordered
/// workloads and sorted away for the rest.
fn fingerprint(result: &QueryResult, ordered: bool) -> (usize, String) {
    let mut rendered: Vec<String> = match result {
        QueryResult::Rows { columns, rows } => {
            let mut out = vec![columns.join(",")];
            let mut body: Vec<String> = rows
                .iter()
                .map(|r| r.iter().map(render_value).collect::<Vec<_>>().join("|"))
                .collect();
            if !ordered {
                body.sort();
            }
            out.extend(body);
            out
        }
        QueryResult::Scalar(v) => vec![render_value(v)],
        QueryResult::Modified(n) => vec![format!("modified {n}")],
        QueryResult::Created(s) => vec![format!("created {s}")],
        QueryResult::Executed { message } => vec![format!("executed {message}")],
    };
    let rows = result.row_count();
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for line in rendered.drain(..) {
        fnv1a(&mut hash, line.as_bytes());
        fnv1a(&mut hash, b"\n");
    }
    (rows, format!("{hash:016x}"))
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &s[..end])
}

/// A short, number-free label for an error message, so the summary can say
/// "memory budget" without quoting byte counts that differ per fixture.
fn error_kind(message: &str) -> String {
    let lower = message.to_ascii_lowercase();
    if lower.contains("memory budget") || lower.contains("memory limit") {
        return "memory_budget".into();
    }
    let stripped: String = lower
        .chars()
        .map(|c| if c.is_ascii_digit() { '#' } else { c })
        .collect();
    truncate(&stripped, 80)
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let rank = ((p / 100.0) * (sorted.len() as f64 - 1.0)).round() as usize;
    sorted[rank.min(sorted.len() - 1)]
}

fn sorted(mut xs: Vec<f64>) -> Vec<f64> {
    xs.sort_by(f64::total_cmp);
    xs
}

fn median(xs: &[f64]) -> f64 {
    percentile(&sorted(xs.to_vec()), 50.0)
}

fn emit(line: Json) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

// ───── Fixture definitions ──────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    Narrow,
    Wide,
}

impl Shape {
    fn label(self) -> &'static str {
        match self {
            Shape::Narrow => "narrow",
            Shape::Wide => "wide",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        match s {
            "narrow" => Ok(Shape::Narrow),
            "wide" => Ok(Shape::Wide),
            other => Err(format!("unknown shape {other}").into()),
        }
    }

    fn body_len(self) -> usize {
        match self {
            Shape::Narrow => NARROW_BODY,
            Shape::Wide => WIDE_BODY,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Post(Shape),
    Note,
    Writes,
}

#[derive(Clone, Copy, Debug)]
struct Fixture {
    kind: Kind,
    rows: usize,
}

impl Fixture {
    fn label(&self) -> String {
        match self.kind {
            Kind::Post(shape) => format!("post-{}-{}", shape.label(), self.rows),
            Kind::Note => format!("note-{}", self.rows),
            Kind::Writes => format!("writes-{}", self.rows),
        }
    }

    fn kind_arg(&self) -> &'static str {
        match self.kind {
            Kind::Post(_) => "post",
            Kind::Note => "note",
            Kind::Writes => "writes",
        }
    }

    fn shape_arg(&self) -> &'static str {
        match self.kind {
            Kind::Post(shape) => shape.label(),
            _ => "narrow",
        }
    }
}

fn post_users(n: usize) -> usize {
    (n / 50).max(10)
}

fn post_body(i: usize, len: usize) -> String {
    let mut s = format!("post {i} ");
    while s.len() < len {
        s.push_str("lorem ipsum dolor sit amet ");
    }
    s.truncate(len);
    s
}

/// Deterministic `Post` row `i` of an `n`-row fixture. `created_at` is a
/// permutation of 0..n (unique, not insertion ordered); `updated_at` holds the
/// same values in an unindexed column.
fn post_row(i: usize, n: usize, shape: Shape, mult: usize) -> Vec<Value> {
    let h = mix(i as u64);
    let ts = BASE_TS + ((i * mult) % n) as i64 * 1_000_000;
    vec![
        Value::Int(i as i64),
        Value::Str(format!("u{}", h % post_users(n) as u64)),
        Value::Str(format!("{} {:07}", WORDS[((h >> 40) % 16) as usize], i)),
        Value::Str(STATUSES[((h >> 16) % 5) as usize].to_string()),
        Value::Int(((h >> 24) % 1000) as i64),
        Value::Float(((h >> 34) % 50) as f64 / 10.0),
        Value::DateTime(ts),
        Value::DateTime(ts),
        Value::Str(post_body(i, shape.body_len())),
    ]
}

fn post_insert_block(i: usize, n: usize, shape: Shape, mult: usize) -> String {
    let row = post_row(i, n, shape, mult);
    let s = |v: &Value| match v {
        Value::Str(s) => format!("{s:?}"),
        Value::Int(x) => x.to_string(),
        Value::DateTime(x) => x.to_string(),
        Value::Float(f) => format!("{f:.1}"),
        other => format!("{other:?}"),
    };
    format!(
        "{{ id := {}, user_id := {}, title := {}, status := {}, score := {}, rating := {}, created_at := {}, updated_at := {}, body := {} }}",
        s(&row[0]),
        s(&row[1]),
        s(&row[2]),
        s(&row[3]),
        s(&row[4]),
        s(&row[5]),
        s(&row[6]),
        s(&row[7]),
        s(&row[8])
    )
}

fn table_insert(engine: &mut Engine, table: &str, row: &[Value]) -> Result<()> {
    engine
        .catalog_mut()
        .get_table_mut(table)
        .ok_or_else(|| format!("missing table {table}"))?
        .insert(&row.to_vec())?;
    Ok(())
}

/// Offline fixture construction followed by a checkpoint. This bypasses
/// statement dispatch and the WAL; it is setup, never a measured write.
fn seed_post(path: &Path, rows: usize, shape: Shape) -> Result<()> {
    let mut engine = Engine::new(path)?;
    engine.execute_powql(POST_DDL)?;
    let mult = permutation_multiplier(rows);
    for i in 0..rows {
        table_insert(&mut engine, "Post", &post_row(i, rows, shape, mult))?;
    }
    let catalog = engine.catalog_mut();
    catalog.create_index_unique("Post", "id", true)?;
    catalog.create_index_unique("Post", "user_id", false)?;
    catalog.create_index_unique("Post", "created_at", false)?;
    catalog.checkpoint()?;
    Ok(())
}

fn note_users(p: usize) -> usize {
    (p / 20).max(5)
}

fn kv_keys(p: usize) -> usize {
    (p / 8).max(40)
}

fn seed_note(path: &Path, parents: usize) -> Result<()> {
    let mut engine = Engine::new(path)?;
    engine.execute_powql(
        "type Note { required id: int, required user_id: str, required title: str, required body: str }",
    )?;
    engine.execute_powql(
        "type Comment { required id: int, required note_id: int, required body: str }",
    )?;
    engine.execute_powql("type KvClean { required id: int, required k: str, required v: str }")?;
    engine
        .execute_powql("type KvOverflow { required id: int, required k: str, required v: str }")?;
    let users = note_users(parents);
    for i in 0..parents {
        table_insert(
            &mut engine,
            "Note",
            &[
                Value::Int(i as i64),
                Value::Str(format!("u{}", i % users)),
                Value::Str(format!("note {i:07}")),
                Value::Str(post_body(i, 120)),
            ],
        )?;
    }
    for i in 0..parents / 2 {
        table_insert(
            &mut engine,
            "Comment",
            &[
                Value::Int(i as i64),
                Value::Int((mix(i as u64 ^ 0xC0FFEE) % parents as u64) as i64),
                Value::Str(post_body(i, 60)),
            ],
        )?;
    }
    let keys = kv_keys(parents);
    for i in 0..parents {
        let k = Value::Str(format!("k{}", i % keys));
        let v = format!("value {i:09} {}", "v".repeat(24));
        table_insert(
            &mut engine,
            "KvClean",
            &[Value::Int(i as i64), k.clone(), Value::Str(v.clone())],
        )?;
        let v = if i == 0 {
            "o".repeat(OVERFLOW_VALUE_BYTES)
        } else {
            v
        };
        table_insert(
            &mut engine,
            "KvOverflow",
            &[Value::Int(i as i64), k, Value::Str(v)],
        )?;
    }
    let catalog = engine.catalog_mut();
    catalog.create_index_unique("Note", "id", true)?;
    catalog.create_index_unique("Note", "user_id", false)?;
    catalog.create_index_unique("Comment", "id", true)?;
    catalog.create_index_unique("Comment", "note_id", false)?;
    catalog.create_index_unique("KvClean", "k", false)?;
    catalog.create_index_unique("KvOverflow", "k", false)?;
    catalog.checkpoint()?;
    Ok(())
}

/// Write back every dirty page before a measurement. A fixture is seeded
/// right before it is measured; without this, the kernel flushes the seed's
/// tens of megabytes during the timed region, and on ext4 a durable write's
/// fsync waits for that flush. The first hosted lane D runs showed bimodal
/// write latencies (20 ms against 380 ms for the same 1,000-row insert) from
/// exactly this. Best effort: a missing `sync` binary only costs noise.
fn flush_os_writeback() {
    let _ = Command::new("sync").status();
}

fn seed(fixture: &Fixture, path: &Path) -> Result<()> {
    match fixture.kind {
        Kind::Post(shape) => seed_post(path, fixture.rows, shape),
        Kind::Note => seed_note(path, fixture.rows),
        Kind::Writes => Ok(()),
    }
}

// ───── Read workloads (lanes A, B, C) ───────────────────────────────────────

struct ReadWorkload {
    name: &'static str,
    lane: &'static str,
    ordered: bool,
    /// Builds the query for one timed iteration; `key` varies per iteration
    /// identically for both roles.
    query: Box<dyn Fn(usize) -> String>,
}

fn rw(
    name: &'static str,
    lane: &'static str,
    ordered: bool,
    query: impl Fn(usize) -> String + 'static,
) -> ReadWorkload {
    ReadWorkload {
        name,
        lane,
        ordered,
        query: Box::new(query),
    }
}

fn post_workloads(n: usize, lanes: &str) -> Vec<ReadWorkload> {
    let users = post_users(n);
    let deep = if n >= 20_000 { 10_000 } else { n / 2 };
    let mut out = Vec::new();
    if lanes.contains('a') {
        out.push(rw("a.latest_indexed", "a", true, |_| {
            "Post order .created_at desc limit 10".into()
        }));
        out.push(rw("a.latest_unindexed", "a", true, |_| {
            "Post order .updated_at desc limit 10".into()
        }));
        out.push(rw("a.page_offset_20", "a", true, |_| {
            "Post order .id limit 10 offset 20".into()
        }));
        out.push(rw("a.page_offset_deep", "a", true, move |_| {
            format!("Post order .id limit 10 offset {deep}")
        }));
        out.push(rw("a.multi_key", "a", true, |_| {
            "Post order .score desc, .id desc limit 10".into()
        }));
        out.push(rw("a.string_order", "a", true, |_| {
            "Post order .title limit 10".into()
        }));
        // Guard: already fast at v0.30.0; a lane A change must not regress it.
        out.push(rw("a.user_latest_guard", "a", true, move |k| {
            format!(
                "Post filter .user_id = \"u{}\" order .created_at desc limit 10",
                (k * 7 + 1) % users
            )
        }));
    }
    if lanes.contains('b') {
        out.push(rw("b.group_user_count", "b", false, |_| {
            "Post group .user_id { .user_id, n: count(*) }".into()
        }));
        out.push(rw("b.group_score_count", "b", false, |_| {
            "Post group .score { .score, n: count(*) }".into()
        }));
        out.push(rw("b.group_status_multi", "b", false, |_| {
            "Post group .status { .status, n: count(*), total: sum(.score), mean: avg(.rating), lo: min(.created_at), hi: max(.created_at) }".into()
        }));
        out.push(rw("b.max_title", "b", false, |_| {
            "Post group 1 { top: max(.title) }".into()
        }));
        out.push(rw("b.filtered_group_user", "b", false, |_| {
            "Post filter .score < 500 group .user_id { .user_id, n: count(*) }".into()
        }));
        out.push(rw("b.filtered_group_status", "b", false, |_| {
            "Post filter .rating >= 2.5 group .status { .status, n: count(*), total: sum(.score), mean: avg(.rating), lo: min(.score), hi: max(.score) }".into()
        }));
        // Guard: the constant-group streaming path that already works.
        out.push(rw("b.const_group_guard", "b", false, |_| {
            "Post group 1 { n: count(*), total: sum(.score), mean: avg(.rating), hi: max(.created_at) }".into()
        }));
    }
    out
}

fn in_keys(p: usize, k: usize) -> String {
    let keys = kv_keys(p);
    let first = (k * 37) % keys.saturating_sub(20).max(1);
    (first..first + 20)
        .map(|i| format!("\"k{}\"", i % keys))
        .collect::<Vec<_>>()
        .join(", ")
}

fn note_workloads(p: usize) -> Vec<ReadWorkload> {
    let users = note_users(p);
    vec![
        rw("c.nested_alias_indexed", "c", false, move |k| {
            format!(
                "Note as t0 filter t0.user_id = \"u{}\" {{ t0.id, t0.title, comments: Comment as c filter c.note_id = t0.id {{ c.id, c.body }} }}",
                (k * 7 + 1) % users
            )
        }),
        // Reference: the same parent rows without nesting (an index lookup).
        rw("c.plain_indexed_ref", "c", false, move |k| {
            format!(
                "Note filter .user_id = \"u{}\" {{ .id, .title }}",
                (k * 7 + 1) % users
            )
        }),
        rw("c.in_overflow_table", "c", false, move |k| {
            format!("KvOverflow filter .k in ({}) {{ .id }}", in_keys(p, k))
        }),
        // Reference: the identical lookup on a table with no overflow row.
        rw("c.in_clean_ref", "c", false, move |k| {
            format!("KvClean filter .k in ({}) {{ .id }}", in_keys(p, k))
        }),
    ]
}

struct MeasureOpts {
    fixture: String,
    round: usize,
    iters: usize,
    max_workload_ms: u128,
}

fn run_read_workload(engine: &mut Engine, w: &ReadWorkload, opts: &MeasureOpts) {
    // One untimed warmup run per workload (plan cache, page cache).
    let _ = engine.execute_powql(&(w.query)(opts.round * 1000));
    let started = Instant::now();
    let mut only_budget_errors = true;
    for iter in 0..opts.iters {
        let key = opts.round * opts.iters + iter;
        let query = (w.query)(key);
        let t = Instant::now();
        let result = engine.execute_powql(&query);
        let ns = t.elapsed().as_nanos() as f64;
        let mut sample = json!({
            "fixture": opts.fixture, "lane": w.lane, "workload": w.name, "metric": "ns",
            "better": "lower", "round": opts.round, "iter": iter, "value": ns,
            "query": truncate(&query, 400),
        });
        match result {
            Ok(r) => {
                let (rows, fp) = fingerprint(&r, w.ordered);
                sample["outcome"] = json!("ok");
                sample["rows"] = json!(rows);
                sample["fingerprint"] = json!(fp);
            }
            Err(e) => {
                let msg = e.to_string();
                sample["outcome"] = json!("error");
                sample["error_kind"] = json!(error_kind(&msg));
                sample["error"] = json!(truncate(&msg, 300));
            }
        }
        if sample["outcome"] == "ok" || sample["error_kind"] != "memory_budget" {
            only_budget_errors = false;
        }
        emit(sample);
        if started.elapsed().as_millis() > opts.max_workload_ms {
            break;
        }
    }
    // Reference answer for a query this engine cannot finish within the
    // default budget: rerun it once, untimed, with a much larger budget. A
    // candidate that newly completes the query is checked against this
    // answer (`answers_match`), since the control has no in-budget answer to
    // compare with. Round 0 only, to bound the cost.
    if only_budget_errors && opts.round == 0 {
        let original = engine.query_memory_limit();
        engine.set_query_memory_limit(REFERENCE_BUDGET_BYTES);
        let query = (w.query)(opts.round * opts.iters);
        let t = Instant::now();
        let result = engine.execute_powql(&query);
        let ns = t.elapsed().as_nanos() as f64;
        engine.set_query_memory_limit(original);
        let mut sample = json!({
            "fixture": opts.fixture, "lane": w.lane, "workload": w.name, "metric": "ns",
            "better": "lower", "round": opts.round, "iter": 0, "value": ns,
            "outcome": "reference", "reference_budget_bytes": REFERENCE_BUDGET_BYTES,
            "query": truncate(&query, 400),
        });
        match result {
            Ok(r) => {
                let (rows, fp) = fingerprint(&r, w.ordered);
                sample["rows"] = json!(rows);
                sample["fingerprint"] = json!(fp);
            }
            Err(e) => {
                let msg = e.to_string();
                sample["error_kind"] = json!(error_kind(&msg));
                sample["error"] = json!(truncate(&msg, 300));
            }
        }
        emit(sample);
    }
}

fn run_point_lookups(engine: &mut Engine, p: usize, opts: &MeasureOpts) {
    let queries: Vec<String> = (0..POINT_LOOKUPS)
        .map(|j| {
            let key = mix((opts.round * POINT_LOOKUPS + j) as u64) % p as u64;
            format!("Note filter .id = {key}")
        })
        .collect();
    for q in queries.iter().take(1000) {
        let _ = engine.execute_powql(q);
    }
    for iter in 0..opts.iters {
        let mut op_ns = Vec::with_capacity(queries.len());
        let mut error: Option<String> = None;
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for q in &queries {
            let t = Instant::now();
            let r = engine.execute_powql(q);
            op_ns.push(t.elapsed().as_nanos() as f64);
            match r {
                Ok(r) => fnv1a(&mut hash, fingerprint(&r, true).1.as_bytes()),
                Err(e) => {
                    error.get_or_insert(e.to_string());
                }
            }
        }
        let s = sorted(op_ns);
        let mean = s.iter().sum::<f64>() / s.len() as f64;
        let mut sample = json!({
            "fixture": opts.fixture, "lane": "c", "workload": "c.point_lookup_int", "metric": "ns",
            "better": "lower", "round": opts.round, "iter": iter, "value": percentile(&s, 50.0),
            "ops": s.len(), "mean_ns": mean, "p50_ns": percentile(&s, 50.0),
            "p90_ns": percentile(&s, 90.0), "p99_ns": percentile(&s, 99.0),
            "max_ns": s.last().copied().unwrap_or(f64::NAN),
            "query": "Note filter .id = <key>",
        });
        match error {
            None => {
                sample["outcome"] = json!("ok");
                sample["rows"] = json!(queries.len());
                sample["fingerprint"] = json!(format!("{hash:016x}"));
            }
            Some(msg) => {
                sample["outcome"] = json!("error");
                sample["error_kind"] = json!(error_kind(&msg));
                sample["error"] = json!(truncate(&msg, 300));
            }
        }
        emit(sample);
    }
}

fn measure_reads(fixture: &Fixture, dir: &Path, lanes: &str, opts: &MeasureOpts) -> Result<()> {
    let opened = Instant::now();
    let mut engine = Engine::new(dir)?;
    emit(json!({
        "fixture": opts.fixture, "lane": "-", "workload": "open", "metric": "ns", "better": "lower",
        "round": opts.round, "iter": 0, "value": opened.elapsed().as_nanos() as f64, "outcome": "ok",
        "query_memory_limit": engine.query_memory_limit(),
    }));
    match fixture.kind {
        Kind::Post(_) => {
            for w in post_workloads(fixture.rows, lanes) {
                run_read_workload(&mut engine, &w, opts);
            }
        }
        Kind::Note => {
            for w in note_workloads(fixture.rows) {
                run_read_workload(&mut engine, &w, opts);
            }
            run_point_lookups(&mut engine, fixture.rows, opts);
        }
        Kind::Writes => unreachable!("writes are measured by measure_writes"),
    }
    Ok(())
}

// ───── Lane D: writes with default durability ───────────────────────────────

/// One fresh write fixture: a seeded `Post` table opened with the engine's
/// default WAL mode (no `set_wal_sync_mode` call anywhere in this harness).
fn fresh_write_engine(work: &Path, rows: usize, tag: &str) -> Result<(Engine, PathBuf)> {
    let dir = work.join(format!("w-{tag}-{}", std::process::id()));
    if dir.exists() {
        std::fs::remove_dir_all(&dir)?;
    }
    seed_post(&dir, rows, Shape::Narrow)?;
    flush_os_writeback();
    let engine = Engine::new(&dir)?;
    Ok((engine, dir))
}

fn count_posts(engine: &mut Engine) -> i64 {
    match engine.execute_powql("count(Post)") {
        Ok(QueryResult::Scalar(Value::Int(n))) => n,
        _ => -1,
    }
}

struct WriteSample {
    value_ns: f64,
    op_ns: Option<Vec<f64>>,
    outcome: std::result::Result<String, String>,
}

/// Runs `ops` single-statement autocommit writes and times each one.
fn per_op(engine: &mut Engine, queries: &[String]) -> WriteSample {
    let mut op_ns = Vec::with_capacity(queries.len());
    let mut affected = 0u64;
    for q in queries {
        let t = Instant::now();
        let r = engine.execute_powql(q);
        op_ns.push(t.elapsed().as_nanos() as f64);
        match r {
            Ok(QueryResult::Modified(n)) => affected += n,
            Ok(other) => {
                return WriteSample {
                    value_ns: f64::NAN,
                    op_ns: Some(op_ns),
                    outcome: Err(format!("unexpected result {other:?}")),
                }
            }
            Err(e) => {
                return WriteSample {
                    value_ns: f64::NAN,
                    op_ns: Some(op_ns),
                    outcome: Err(e.to_string()),
                }
            }
        }
    }
    let posts = count_posts(engine);
    WriteSample {
        value_ns: median(&op_ns),
        op_ns: Some(op_ns),
        outcome: Ok(format!("affected={affected} posts={posts}")),
    }
}

fn one_statement(engine: &mut Engine, statements: &[String]) -> WriteSample {
    let t = Instant::now();
    let mut affected = 0u64;
    for s in statements {
        match engine.execute_powql(s) {
            Ok(QueryResult::Modified(n)) => affected += n,
            Ok(_) => {}
            Err(e) => {
                return WriteSample {
                    value_ns: t.elapsed().as_nanos() as f64,
                    op_ns: None,
                    outcome: Err(e.to_string()),
                }
            }
        }
    }
    let ns = t.elapsed().as_nanos() as f64;
    let posts = count_posts(engine);
    WriteSample {
        value_ns: ns,
        op_ns: None,
        outcome: Ok(format!("affected={affected} posts={posts}")),
    }
}

const WRITE_WORKLOADS: [&str; 8] = [
    "d.insert_single",
    "d.insert_multirow_1k",
    "d.insert_multirow_10k",
    "d.insert_txn_1k",
    "d.update_by_key",
    "d.update_by_filter",
    "d.delete_by_key",
    "d.delete_by_filter",
];

fn write_statements(name: &str, n: usize, round: usize) -> Vec<String> {
    let mult = permutation_multiplier(n);
    let key = |j: usize| (mix((round * WRITE_OPS + j) as u64 ^ 0xD00D) % n as u64) as usize;
    let block = |i: usize| post_insert_block(i, n, Shape::Narrow, mult);
    match name {
        "d.insert_single" => (n..n + WRITE_OPS)
            .map(|i| format!("insert Post {}", block(i)))
            .collect(),
        "d.insert_multirow_1k" | "d.insert_multirow_10k" => {
            let count = if name.ends_with("10k") { 10_000 } else { 1_000 };
            let blocks: Vec<String> = (n..n + count).map(block).collect();
            vec![format!("insert Post {}", blocks.join(", "))]
        }
        "d.insert_txn_1k" => {
            let mut v = vec!["begin".to_string()];
            v.extend((n..n + 1_000).map(|i| format!("insert Post {}", block(i))));
            v.push("commit".into());
            v
        }
        "d.update_by_key" => (0..WRITE_OPS)
            .map(|j| {
                format!(
                    "Post filter .id = {} update {{ score := {} }}",
                    key(j),
                    j % 1000
                )
            })
            .collect(),
        "d.update_by_filter" => {
            vec!["Post filter .score < 100 update { status := \"flagged\" }".into()]
        }
        "d.delete_by_key" => {
            // Distinct keys so every statement deletes exactly one row.
            let m = permutation_multiplier(n);
            (0..WRITE_OPS.min(n))
                .map(|j| {
                    format!(
                        "Post filter .id = {} delete",
                        ((round * WRITE_OPS + j) * m) % n
                    )
                })
                .collect()
        }
        "d.delete_by_filter" => vec!["Post filter .score >= 900 delete".into()],
        other => unreachable!("unknown write workload {other}"),
    }
}

fn measure_writes(rows: usize, work: &Path, opts: &MeasureOpts) -> Result<()> {
    for name in WRITE_WORKLOADS {
        let statements = write_statements(name, rows, opts.round);
        let per_op_workload = matches!(
            name,
            "d.insert_single" | "d.update_by_key" | "d.delete_by_key"
        );
        for iter in 0..opts.iters {
            let (mut engine, dir) = fresh_write_engine(work, rows, &name.replace('.', "_"))?;
            let s = if per_op_workload {
                per_op(&mut engine, &statements)
            } else {
                one_statement(&mut engine, &statements)
            };
            drop(engine);
            let _ = std::fs::remove_dir_all(&dir);
            let mut sample = json!({
                "fixture": opts.fixture, "lane": "d", "workload": name, "metric": "ns",
                "better": "lower", "round": opts.round, "iter": iter, "value": s.value_ns,
                "durability": "default", "statements": statements.len(),
                "query": truncate(&statements[statements.len().min(2) - 1], 300),
            });
            if let Some(op_ns) = &s.op_ns {
                let srt = sorted(op_ns.clone());
                sample["per_op"] = json!(true);
                sample["p50_ns"] = json!(percentile(&srt, 50.0));
                sample["p99_ns"] = json!(percentile(&srt, 99.0));
                sample["max_ns"] = json!(srt.last().copied().unwrap_or(f64::NAN));
                sample["op_ns"] = json!(op_ns);
            }
            match s.outcome {
                Ok(fp) => {
                    sample["outcome"] = json!("ok");
                    let mut hash = 0xcbf2_9ce4_8422_2325u64;
                    fnv1a(&mut hash, fp.as_bytes());
                    sample["fingerprint"] = json!(format!("{hash:016x}"));
                    sample["result"] = json!(fp);
                }
                Err(msg) => {
                    sample["outcome"] = json!("error");
                    sample["error_kind"] = json!(error_kind(&msg));
                    sample["error"] = json!(truncate(&msg, 300));
                }
            }
            emit(sample);
        }
    }
    Ok(())
}

// ───── Lane D: mixed load through a real powdb-server process ───────────────

struct ServerProcess {
    child: std::process::Child,
    port: u16,
    log: PathBuf,
}

impl ServerProcess {
    fn start(bin: &Path, data_dir: &Path, work: &Path) -> Result<Self> {
        let port_file = work.join(format!("port-{}", std::process::id()));
        let _ = std::fs::remove_file(&port_file);
        let log = work.join(format!("server-{}.log", std::process::id()));
        let log_file = std::fs::File::create(&log)?;
        if !bin.is_file() {
            return Err(format!("server binary {} does not exist", bin.display()).into());
        }
        let child = Command::new(bin)
            .args([
                "--port",
                "0",
                "--bind",
                "127.0.0.1",
                "--data-dir",
                data_dir.to_str().ok_or("non-UTF-8 path")?,
                "--port-file",
                port_file.to_str().ok_or("non-UTF-8 path")?,
            ])
            .env_remove("POWDB_PASSWORD")
            .env_remove("POWDB_ADMIN_USER")
            .env_remove("POWDB_ADMIN_PASSWORD")
            .stdout(Stdio::from(log_file.try_clone()?))
            .stderr(Stdio::from(log_file))
            .spawn()?;
        let mut server = ServerProcess {
            child,
            port: 0,
            log,
        };
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            if let Ok(text) = std::fs::read_to_string(&port_file) {
                if let Some(port) = text
                    .lines()
                    .find_map(|l| l.strip_prefix("port="))
                    .and_then(|p| p.trim().parse::<u16>().ok())
                {
                    server.port = port;
                    return Ok(server);
                }
            }
            if let Some(status) = server.child.try_wait()? {
                return Err(format!(
                    "server exited before listening ({status}): {}",
                    server.log_tail()
                )
                .into());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Err(format!("server did not publish a port: {}", server.log_tail()).into())
    }

    fn log_tail(&self) -> String {
        let text = std::fs::read_to_string(&self.log).unwrap_or_default();
        let start = text.len().saturating_sub(1500);
        let mut start_at = start;
        while !text.is_char_boundary(start_at) {
            start_at += 1;
        }
        text[start_at..].to_string()
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.log);
    }
}

#[derive(Default)]
struct ClientStats {
    read_us: Vec<f64>,
    write_us: Vec<f64>,
    errors: usize,
    first_error: Option<String>,
}

async fn wire_connect(port: u16) -> Result<tokio::net::TcpStream> {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
    stream.set_nodelay(true)?;
    Message::Connect {
        db_name: "default".into(),
        password: None,
        username: None,
    }
    .write_to(&mut stream)
    .await?;
    match Message::read_from(&mut stream).await? {
        Some(Message::ConnectOk { .. }) => Ok(stream),
        other => Err(format!("expected CONNECT_OK, got {other:?}").into()),
    }
}

async fn wire_query(stream: &mut tokio::net::TcpStream, query: String) -> Result<()> {
    Message::QueryNative { query }.write_to(stream).await?;
    match Message::read_from(stream).await? {
        Some(Message::Error { message }) => Err(message.into()),
        Some(Message::ErrorWithClass { message, .. }) => Err(message.into()),
        Some(_) => Ok(()),
        None => Err("server closed the connection".into()),
    }
}

struct MixSpec {
    read_pct: u64,
    clients: usize,
    window: Duration,
    rows: usize,
    round: usize,
}

async fn mixed_client(
    port: u16,
    idx: usize,
    spec: &MixSpec,
    warm_until: Instant,
    end: Instant,
) -> ClientStats {
    let mut stats = ClientStats::default();
    let mut stream = match wire_connect(port).await {
        Ok(s) => s,
        Err(e) => {
            stats.errors += 1;
            stats.first_error = Some(e.to_string());
            return stats;
        }
    };
    let n = spec.rows;
    let mult = permutation_multiplier(n);
    let mut state = mix((spec.round as u64) << 32 | idx as u64);
    let mut next_insert = n + 10_000_000 * (idx + 1) + spec.round * 1_000_000;
    let mut writes = 0usize;
    while Instant::now() < end {
        state = mix(state);
        let is_read = state % 100 < spec.read_pct;
        let query = if is_read {
            format!("Post filter .id = {}", (state >> 8) % n as u64)
        } else {
            writes += 1;
            if writes.is_multiple_of(2) {
                next_insert += 1;
                format!(
                    "insert Post {}",
                    post_insert_block(next_insert, n, Shape::Narrow, mult)
                )
            } else {
                format!(
                    "Post filter .id = {} update {{ score := {} }}",
                    (state >> 8) % n as u64,
                    (state >> 40) % 1000
                )
            }
        };
        let t = Instant::now();
        let r = wire_query(&mut stream, query).await;
        let us = t.elapsed().as_nanos() as f64 / 1000.0;
        if t < warm_until {
            continue;
        }
        match r {
            Ok(()) => {
                if is_read {
                    stats.read_us.push(us);
                } else {
                    stats.write_us.push(us);
                }
            }
            Err(e) => {
                stats.errors += 1;
                stats.first_error.get_or_insert(e.to_string());
            }
        }
    }
    let _ = Message::Disconnect.write_to(&mut stream).await;
    stats
}

fn run_mix(server_bin: &Path, work: &Path, spec: &MixSpec) -> Result<Json> {
    let dir = work.join(format!("mixed-{}", std::process::id()));
    if dir.exists() {
        std::fs::remove_dir_all(&dir)?;
    }
    seed_post(&dir, spec.rows, Shape::Narrow)?;
    flush_os_writeback();
    let server = ServerProcess::start(server_bin, &dir, work)?;
    let port = server.port;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let warm = Duration::from_millis(1000);
    let stats: Vec<ClientStats> = runtime.block_on(async {
        let start = Instant::now();
        let warm_until = start + warm;
        let end = warm_until + spec.window;
        let mut handles = Vec::new();
        for idx in 0..spec.clients {
            let spec = MixSpec {
                read_pct: spec.read_pct,
                clients: spec.clients,
                window: spec.window,
                rows: spec.rows,
                round: spec.round,
            };
            handles.push(tokio::spawn(async move {
                mixed_client(port, idx, &spec, warm_until, end).await
            }));
        }
        let mut out = Vec::new();
        for h in handles {
            out.push(h.await.unwrap_or_default());
        }
        out
    });
    let server_tail = server.log_tail();
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
    let mut reads = Vec::new();
    let mut writes = Vec::new();
    let mut errors = 0;
    let mut first_error = None;
    for s in stats {
        reads.extend(s.read_us);
        writes.extend(s.write_us);
        errors += s.errors;
        if first_error.is_none() {
            first_error = s.first_error;
        }
    }
    let reads = sorted(reads);
    let writes = sorted(writes);
    let secs = spec.window.as_secs_f64();
    let ops = reads.len() + writes.len();
    let summary = |xs: &[f64]| {
        json!({"count": xs.len(), "p50_us": percentile(xs, 50.0), "p90_us": percentile(xs, 90.0),
               "p99_us": percentile(xs, 99.0), "max_us": xs.last().copied().unwrap_or(f64::NAN),
               "mean_us": if xs.is_empty() { f64::NAN } else { xs.iter().sum::<f64>() / xs.len() as f64 }})
    };
    Ok(json!({
        "ops": ops, "window_s": secs, "throughput_ops_s": ops as f64 / secs,
        "reads": summary(&reads), "writes": summary(&writes), "errors": errors,
        "first_error": first_error.map(|e| truncate(&e, 300)),
        "server_log_tail": if errors > 0 { Some(truncate(&server_tail, 1500)) } else { None },
    }))
}

fn measure_mixed(
    rows: usize,
    work: &Path,
    server_bin: Option<&Path>,
    clients: usize,
    window: Duration,
    opts: &MeasureOpts,
) {
    for (label, read_pct) in [("90_10", 90u64), ("50_50", 50u64)] {
        let base = format!("d.mixed_{label}");
        let Some(bin) = server_bin else {
            emit(json!({
                "fixture": opts.fixture, "lane": "d", "workload": format!("{base}.throughput"),
                "metric": "ops_per_s", "better": "higher", "round": opts.round, "iter": 0,
                "value": null, "outcome": "skipped", "error": "no --server-bin given",
            }));
            continue;
        };
        let spec = MixSpec {
            read_pct,
            clients,
            window,
            rows,
            round: opts.round,
        };
        let result = run_mix(bin, work, &spec);
        let common = json!({"clients": clients, "read_pct": read_pct, "durability": "default",
            "query": "reads: Post filter .id = <k>; writes: half insert Post {..}, half Post filter .id = <k> update { score := <v> }"});
        match result {
            Ok(r) => {
                // A handful of failed requests is recorded but does not void
                // the window; more than 1% of operations does.
                let errors = r["errors"].as_u64().unwrap_or(0);
                let ops = r["ops"].as_u64().unwrap_or(0);
                let outcome = if ops > 0 && errors * 100 <= ops {
                    "ok"
                } else {
                    "error"
                };
                let metrics = [
                    (
                        "throughput",
                        "ops_per_s",
                        "higher",
                        r["throughput_ops_s"].clone(),
                    ),
                    ("read_p50", "us", "lower", r["reads"]["p50_us"].clone()),
                    ("read_p99", "us", "lower", r["reads"]["p99_us"].clone()),
                    ("write_p50", "us", "lower", r["writes"]["p50_us"].clone()),
                    ("write_p99", "us", "lower", r["writes"]["p99_us"].clone()),
                ];
                for (suffix, metric, better, value) in metrics {
                    let mut sample = json!({
                        "fixture": opts.fixture, "lane": "d", "workload": format!("{base}.{suffix}"),
                        "metric": metric, "better": better, "round": opts.round, "iter": 0,
                        "value": value, "outcome": outcome, "detail": common,
                    });
                    if suffix == "throughput" {
                        sample["mix"] = r.clone();
                    }
                    sample["errors"] = json!(errors);
                    if outcome == "error" {
                        let msg = r["first_error"].as_str().unwrap_or("error").to_string();
                        sample["error_kind"] = json!(error_kind(&msg));
                        sample["error"] = json!(msg);
                    }
                    emit(sample);
                }
            }
            Err(e) => emit(json!({
                "fixture": opts.fixture, "lane": "d", "workload": format!("{base}.throughput"),
                "metric": "ops_per_s", "better": "higher", "round": opts.round, "iter": 0,
                "value": null, "outcome": "error", "error_kind": "harness", "error": truncate(&e.to_string(), 1500),
                "detail": common,
            })),
        }
    }
}

// ───── Orchestration ────────────────────────────────────────────────────────

struct Plan {
    posts: Vec<(Shape, usize)>,
    notes: Vec<usize>,
    write_rows: usize,
    window_ms: u64,
    clients: usize,
}

fn preset(name: &str) -> Result<Plan> {
    use Shape::*;
    Ok(match name {
        "tiny" => Plan {
            posts: vec![(Narrow, 2_000), (Wide, 2_000)],
            notes: vec![2_000],
            write_rows: 2_000,
            window_ms: 1_000,
            clients: 8,
        },
        "quick" => Plan {
            posts: vec![(Narrow, 100_000), (Wide, 100_000)],
            notes: vec![100_000],
            write_rows: 100_000,
            window_ms: 5_000,
            clients: 50,
        },
        "standard" => Plan {
            posts: vec![
                (Narrow, 100_000),
                (Narrow, 250_000),
                (Narrow, 1_000_000),
                (Wide, 100_000),
                (Wide, 250_000),
            ],
            notes: vec![1_000_000],
            write_rows: 100_000,
            window_ms: 10_000,
            clients: 50,
        },
        "full" => Plan {
            posts: vec![
                (Narrow, 100_000),
                (Narrow, 250_000),
                (Narrow, 1_000_000),
                (Wide, 100_000),
                (Wide, 250_000),
                (Wide, 1_000_000),
            ],
            notes: vec![100_000, 1_000_000],
            write_rows: 100_000,
            window_ms: 10_000,
            clients: 50,
        },
        other => return Err(format!("unknown preset {other}").into()),
    })
}

fn parse_posts(spec: &str) -> Result<Vec<(Shape, usize)>> {
    spec.split(',')
        .filter(|s| !s.is_empty())
        .map(|tok| {
            let (shape, rows) = tok
                .split_once(':')
                .ok_or_else(|| format!("expected shape:rows, got {tok}"))?;
            Ok((Shape::parse(shape)?, rows.parse::<usize>()?))
        })
        .collect()
}

fn parse_rows_list(spec: &str) -> Result<Vec<usize>> {
    spec.split(',')
        .filter(|s| !s.is_empty())
        .map(|s| Ok(s.parse::<usize>()?))
        .collect()
}

struct Role {
    name: &'static str,
    bin: PathBuf,
    server_bin: Option<PathBuf>,
}

#[allow(clippy::too_many_arguments)]
fn run_measure_process(
    role: &Role,
    fixture: &Fixture,
    dir: &Path,
    work: &Path,
    lanes: &str,
    round: usize,
    iters: usize,
    plan: &Plan,
    max_workload_ms: u128,
) -> Result<Vec<Json>> {
    let mut cmd = Command::new(&role.bin);
    cmd.args([
        "--measure",
        fixture.kind_arg(),
        "--shape",
        fixture.shape_arg(),
        "--rows",
        &fixture.rows.to_string(),
        "--dir",
        dir.to_str().ok_or("non-UTF-8 path")?,
        "--work-dir",
        work.to_str().ok_or("non-UTF-8 path")?,
        "--lanes",
        lanes,
        "--round",
        &round.to_string(),
        "--iters",
        &iters.to_string(),
        "--clients",
        &plan.clients.to_string(),
        "--window-ms",
        &plan.window_ms.to_string(),
        "--max-workload-ms",
        &max_workload_ms.to_string(),
    ]);
    if let Some(server) = &role.server_bin {
        cmd.arg("--server-bin").arg(server);
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let mut stderr = child.stderr.take().ok_or("no stderr")?;
    let err_thread = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });
    let mut samples = Vec::new();
    for line in BufReader::new(stdout).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Json>(&line) {
            Ok(mut v) => {
                v["role"] = json!(role.name);
                samples.push(v);
            }
            Err(_) => eprintln!("[{}] {line}", role.name),
        }
    }
    let status = child.wait()?;
    let stderr_text = err_thread.join().unwrap_or_default();
    if !status.success() {
        let tail = truncate(&stderr_text[stderr_text.len().saturating_sub(2000)..], 2000);
        samples.push(json!({
            "fixture": fixture.label(), "lane": "-", "workload": "process", "metric": "ns",
            "better": "lower", "round": round, "iter": 0, "value": null, "role": role.name,
            "outcome": "process_failed", "error_kind": "process_failed",
            "error": format!("exit {status}; stderr tail: {tail}"),
        }));
    }
    Ok(samples)
}

fn summarize(samples: &[Json], roles: &[&str]) -> Vec<Json> {
    let mut groups: BTreeMap<(String, String), Vec<&Json>> = BTreeMap::new();
    for s in samples {
        let key = (
            s["fixture"].as_str().unwrap_or("").to_string(),
            s["workload"].as_str().unwrap_or("").to_string(),
        );
        groups.entry(key).or_default().push(s);
    }
    let mut out = Vec::new();
    for ((fixture, workload), group) in groups {
        let better = group[0]["better"].as_str().unwrap_or("lower").to_string();
        let metric = group[0]["metric"].as_str().unwrap_or("ns").to_string();
        let lane = group[0]["lane"].as_str().unwrap_or("-").to_string();
        let mut per_role = serde_json::Map::new();
        let mut medians: BTreeMap<&str, f64> = BTreeMap::new();
        let mut fingerprints: BTreeMap<String, Vec<&str>> = BTreeMap::new();
        for role in roles {
            let refs: Vec<&&Json> = group
                .iter()
                .filter(|s| s["role"] == *role && s["outcome"] == "reference")
                .collect();
            let rs: Vec<&&Json> = group
                .iter()
                .filter(|s| s["role"] == *role && s["outcome"] != "reference")
                .collect();
            let ok: Vec<f64> = rs
                .iter()
                .filter(|s| s["outcome"] == "ok")
                .filter_map(|s| s["value"].as_f64())
                .collect();
            let mut kinds: BTreeMap<String, usize> = BTreeMap::new();
            for s in rs.iter().filter(|s| s["outcome"] != "ok") {
                *kinds
                    .entry(
                        s["error_kind"]
                            .as_str()
                            .or(s["outcome"].as_str())
                            .unwrap_or("error")
                            .to_string(),
                    )
                    .or_default() += 1;
            }
            for s in rs
                .iter()
                .filter(|s| s["outcome"] == "ok")
                .chain(refs.iter())
            {
                if let Some(fp) = s["fingerprint"].as_str() {
                    // Keyed by iteration so differing per-iteration keys are
                    // compared like for like across roles.
                    let k = format!("{}:{}", s["round"], s["iter"]);
                    fingerprints.entry(k).or_default().push(fp);
                }
            }
            let srt = sorted(ok.clone());
            let med = percentile(&srt, 50.0);
            if !srt.is_empty() {
                medians.insert(role, med);
            }
            let spread = if srt.is_empty() || med == 0.0 {
                json!(null)
            } else {
                json!((srt[srt.len() - 1] - srt[0]) / med * 100.0)
            };
            per_role.insert(
                role.to_string(),
                json!({
                    "samples": rs.len(), "ok": srt.len(), "errors": kinds,
                    "median": if srt.is_empty() { json!(null) } else { json!(med) },
                    "min": srt.first(), "max": srt.last(),
                    "p25": if srt.is_empty() { json!(null) } else { json!(percentile(&srt, 25.0)) },
                    "p75": if srt.is_empty() { json!(null) } else { json!(percentile(&srt, 75.0)) },
                    "spread_pct": spread,
                    "error_example": rs.iter().find(|s| s["outcome"] != "ok").map(|s| s["error"].clone()),
                    "reference_ns": refs.iter().find(|s| s["fingerprint"].is_string()).and_then(|s| s["value"].as_f64()),
                    "reference_error": refs.iter().find_map(|s| s["error"].as_str()),
                }),
            );
        }
        let answers_match = if fingerprints.is_empty() || roles.len() < 2 {
            json!(null)
        } else {
            json!(fingerprints
                .values()
                .all(|fps| fps.windows(2).all(|w| w[0] == w[1])))
        };
        let (ratio, status) = if roles.len() == 2 {
            let c = medians.get("control");
            let h = medians.get("candidate");
            let ratio = match (c, h) {
                (Some(c), Some(h)) if *c > 0.0 && *h > 0.0 => {
                    Some(if better == "higher" { h / c } else { c / h })
                }
                _ => None,
            };
            let status = match (c.is_some(), h.is_some()) {
                (true, true) => "both_ok",
                (false, true) => "control_failed_candidate_ok",
                (true, false) => "candidate_failed",
                (false, false) => "both_failed",
            };
            (ratio, status)
        } else {
            (None, if medians.is_empty() { "failed" } else { "ok" })
        };
        out.push(json!({
            "fixture": fixture, "workload": workload, "lane": lane, "metric": metric, "better": better,
            "roles": per_role, "improvement": ratio, "status": status, "answers_match": answers_match,
            "meets_1_5x": ratio.map(|r| r >= 1.5),
        }));
    }
    out
}

fn fmt_value(v: &Json, metric: &str) -> String {
    match v.as_f64() {
        None => "-".into(),
        Some(x) if metric == "ns" => {
            if x >= 1e9 {
                format!("{:.2} s", x / 1e9)
            } else if x >= 1e6 {
                format!("{:.2} ms", x / 1e6)
            } else {
                format!("{:.1} us", x / 1e3)
            }
        }
        Some(x) if metric == "us" => format!("{x:.0} us"),
        Some(x) => format!("{x:.0}/s"),
    }
}

fn print_table(summaries: &[Json], roles: &[&str]) {
    eprintln!();
    eprintln!(
        "{:<22} {:<28} {:>14} {:>14} {:>8}  status",
        "fixture",
        "workload",
        roles[0],
        roles.get(1).copied().unwrap_or(""),
        "x"
    );
    for s in summaries {
        let metric = s["metric"].as_str().unwrap_or("ns");
        let cell = |role: &str| {
            let r = &s["roles"][role];
            if r["ok"].as_u64().unwrap_or(0) == 0 {
                let kinds = r["errors"]
                    .as_object()
                    .map(|m| m.keys().cloned().collect::<Vec<_>>().join("+"))
                    .unwrap_or_default();
                format!("ERR {}", truncate(&kinds, 9))
            } else {
                fmt_value(&r["median"], metric)
            }
        };
        let ratio = s["improvement"]
            .as_f64()
            .map(|r| format!("{r:.2}"))
            .unwrap_or_else(|| "-".into());
        eprintln!(
            "{:<22} {:<28} {:>14} {:>14} {:>8}  {}{}",
            s["fixture"].as_str().unwrap_or(""),
            s["workload"].as_str().unwrap_or(""),
            cell(roles[0]),
            roles.get(1).map(|r| cell(r)).unwrap_or_default(),
            ratio,
            s["status"].as_str().unwrap_or(""),
            if s["answers_match"] == false {
                "  ANSWERS DIFFER"
            } else {
                ""
            },
        );
    }
}

fn markdown_table(summaries: &[Json], roles: &[&str]) -> String {
    let mut out = String::new();
    out.push_str("| fixture | workload |");
    for r in roles {
        out.push_str(&format!(" {r} median | {r} spread |"));
    }
    out.push_str(" improvement | status | answers |\n|---|---|");
    for _ in roles {
        out.push_str("---:|---:|");
    }
    out.push_str("---:|---|---|\n");
    for s in summaries {
        let metric = s["metric"].as_str().unwrap_or("ns");
        out.push_str(&format!(
            "| {} | {} |",
            s["fixture"].as_str().unwrap_or(""),
            s["workload"].as_str().unwrap_or("")
        ));
        for role in roles {
            let r = &s["roles"][*role];
            if r["ok"].as_u64().unwrap_or(0) == 0 {
                let kinds = r["errors"]
                    .as_object()
                    .map(|m| {
                        m.iter()
                            .map(|(k, v)| format!("{k} x{v}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default();
                out.push_str(&format!(" error: {kinds} | - |"));
            } else {
                let spread = r["spread_pct"]
                    .as_f64()
                    .map(|x| format!("{x:.1}%"))
                    .unwrap_or_else(|| "-".into());
                out.push_str(&format!(
                    " {} | {spread} |",
                    fmt_value(&r["median"], metric)
                ));
            }
        }
        let ratio = s["improvement"]
            .as_f64()
            .map(|r| format!("{r:.2}x"))
            .unwrap_or_else(|| "-".into());
        let answers = match s["answers_match"].as_bool() {
            Some(true) => "match",
            Some(false) => "DIFFER",
            None => "-",
        };
        out.push_str(&format!(
            " {ratio} | {} | {answers} |\n",
            s["status"].as_str().unwrap_or("")
        ));
    }
    out
}

fn orchestrate(args: &[String]) -> Result<()> {
    let preset_name = arg(args, "--preset").unwrap_or_else(|| "quick".into());
    let mut plan = preset(&preset_name)?;
    if let Some(p) = arg(args, "--posts") {
        plan.posts = parse_posts(&p)?;
    }
    if let Some(n) = arg(args, "--notes") {
        plan.notes = parse_rows_list(&n)?;
    }
    plan.write_rows = arg_or(args, "--write-rows", plan.write_rows)?;
    plan.window_ms = arg_or(args, "--window-ms", plan.window_ms)?;
    plan.clients = arg_or(args, "--clients", plan.clients)?;
    let lanes = arg(args, "--lanes").unwrap_or_else(|| "a,b,c,d".into());
    for lane in lanes.split(',') {
        if !["a", "b", "c", "d"].contains(&lane) {
            return Err(format!("unknown lane {lane}; expected a,b,c,d").into());
        }
    }
    let rounds: usize = arg_or(args, "--rounds", 3)?;
    let iters: usize = arg_or(args, "--iters", 5)?;
    let write_iters: usize = arg_or(args, "--write-iters", 3)?;
    let max_workload_ms: u128 = arg_or(args, "--max-workload-ms", 20_000)?;
    if rounds == 0 || rounds > 20 || iters == 0 || iters > 50 || write_iters == 0 {
        return Err("rounds must be 1..=20, iters 1..=50, write-iters >= 1".into());
    }
    let all_rows = plan
        .posts
        .iter()
        .map(|p| p.1)
        .chain(plan.notes.iter().copied())
        .chain([plan.write_rows]);
    for rows in all_rows {
        if !(100..=5_000_000).contains(&rows) {
            return Err(format!("fixture size {rows} outside 100..=5000000").into());
        }
    }

    let work_root = match arg(args, "--work-dir") {
        Some(d) => {
            let p = PathBuf::from(d);
            std::fs::create_dir_all(&p)?;
            tempfile::Builder::new()
                .prefix("lane-bench-")
                .tempdir_in(p)?
        }
        None => tempfile::Builder::new().prefix("lane-bench-").tempdir()?,
    };
    let work = work_root.path().to_path_buf();

    let candidate = Role {
        name: "candidate",
        bin: std::env::current_exe()?,
        server_bin: arg(args, "--server-bin").map(PathBuf::from),
    };
    let control = arg(args, "--baseline-bin").map(|b| Role {
        name: "control",
        bin: PathBuf::from(b),
        server_bin: arg(args, "--baseline-server-bin").map(PathBuf::from),
    });
    if control.is_some()
        && (candidate.server_bin.is_some()
            != control
                .as_ref()
                .and_then(|c| c.server_bin.as_ref())
                .is_some())
    {
        return Err("give both --server-bin and --baseline-server-bin, or neither".into());
    }
    let roles: Vec<&str> = if control.is_some() {
        vec!["control", "candidate"]
    } else {
        vec!["candidate"]
    };

    let mut fixtures: Vec<Fixture> = Vec::new();
    if lanes.contains('a') || lanes.contains('b') {
        fixtures.extend(plan.posts.iter().map(|(shape, rows)| Fixture {
            kind: Kind::Post(*shape),
            rows: *rows,
        }));
    }
    if lanes.contains('c') {
        fixtures.extend(plan.notes.iter().map(|rows| Fixture {
            kind: Kind::Note,
            rows: *rows,
        }));
    }
    if lanes.contains('d') {
        fixtures.push(Fixture {
            kind: Kind::Writes,
            rows: plan.write_rows,
        });
    }

    let started = Instant::now();
    let mut fixture_info = Vec::new();
    for f in &fixtures {
        if f.kind == Kind::Writes {
            continue;
        }
        let dir = work.join(f.label());
        let t = Instant::now();
        eprintln!("seeding {} ...", f.label());
        seed(f, &dir)?;
        flush_os_writeback();
        let bytes: u64 = std::fs::read_dir(&dir)?
            .filter_map(|e| e.ok())
            .filter_map(|e| e.metadata().ok())
            .map(|m| m.len())
            .sum();
        fixture_info.push(json!({"fixture": f.label(), "seed_ms": t.elapsed().as_millis() as u64, "bytes": bytes}));
    }

    let mut samples: Vec<Json> = Vec::new();
    for round in 0..rounds {
        for f in &fixtures {
            let mut order: Vec<&Role> = std::iter::once(&candidate).chain(control.iter()).collect();
            // Control first on even rounds, candidate first on odd rounds.
            if round.is_multiple_of(2) {
                order.reverse();
            }
            for role in order {
                eprintln!(
                    "round {round} {} {} ({:.0}s elapsed)",
                    f.label(),
                    role.name,
                    started.elapsed().as_secs_f64()
                );
                let lane_arg = match f.kind {
                    Kind::Post(_) => lanes
                        .split(',')
                        .filter(|l| *l == "a" || *l == "b")
                        .collect::<Vec<_>>()
                        .join(","),
                    Kind::Note => "c".into(),
                    Kind::Writes => "d".into(),
                };
                let it = if f.kind == Kind::Writes {
                    write_iters
                } else {
                    iters
                };
                let dir = work.join(f.label());
                samples.extend(run_measure_process(
                    role,
                    f,
                    &dir,
                    &work,
                    &lane_arg,
                    round,
                    it,
                    &plan,
                    max_workload_ms,
                )?);
            }
        }
    }

    let summaries = summarize(&samples, &roles);
    print_table(&summaries, &roles);
    let doc = json!({
        "schema": SCHEMA,
        "harness": "lane-bench",
        "config": {
            "preset": preset_name, "lanes": lanes, "rounds": rounds, "iters": iters,
            "write_iters": write_iters, "max_workload_ms": max_workload_ms as u64,
            "posts": plan.posts.iter().map(|(s, r)| format!("{}:{r}", s.label())).collect::<Vec<_>>(),
            "notes": plan.notes, "write_rows": plan.write_rows, "window_ms": plan.window_ms,
            "clients": plan.clients, "paired": control.is_some(),
            "query_memory_limit": "engine default", "durability": "engine default",
        },
        "elapsed_s": started.elapsed().as_secs_f64(),
        "fixtures": fixture_info,
        "summaries": summaries,
        "samples": samples,
    });
    let text = serde_json::to_string_pretty(&doc)?;
    match arg(args, "--output") {
        Some(path) => std::fs::write(path, text)?,
        None => println!("{text}"),
    }
    if let Some(path) = arg(args, "--markdown") {
        std::fs::write(
            path,
            markdown_table(
                &doc["summaries"].as_array().cloned().unwrap_or_default(),
                &roles,
            ),
        )?;
    }
    // The measurement itself never fails on a slow or erroring query. It
    // fails only when the two engines disagree on an answer or the candidate
    // process died, after the evidence above is written.
    let differ: Vec<String> = doc["summaries"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| s["answers_match"] == false)
        .map(|s| format!("{} {}", s["fixture"], s["workload"]))
        .collect();
    let crashed = doc["samples"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|s| s["role"] == "candidate" && s["outcome"] == "process_failed");
    if !differ.is_empty() || crashed {
        return Err(
            format!("answers differ for {differ:?}; candidate process failed: {crashed}").into(),
        );
    }
    Ok(())
}

fn measure_main(args: &[String]) -> Result<()> {
    let kind = arg(args, "--measure").ok_or("--measure needs a kind")?;
    let rows: usize = arg_or(args, "--rows", 0)?;
    let shape = Shape::parse(&arg(args, "--shape").unwrap_or_else(|| "narrow".into()))?;
    let fixture = Fixture {
        kind: match kind.as_str() {
            "post" => Kind::Post(shape),
            "note" => Kind::Note,
            "writes" => Kind::Writes,
            other => return Err(format!("unknown measure kind {other}").into()),
        },
        rows,
    };
    let opts = MeasureOpts {
        fixture: fixture.label(),
        round: arg_or(args, "--round", 0)?,
        iters: arg_or(args, "--iters", 5)?,
        max_workload_ms: arg_or(args, "--max-workload-ms", 20_000)?,
    };
    let lanes = arg(args, "--lanes").unwrap_or_else(|| "a,b,c,d".into());
    let work = PathBuf::from(arg(args, "--work-dir").ok_or("--work-dir required")?);
    match fixture.kind {
        Kind::Writes => {
            measure_writes(rows, &work, &opts)?;
            let clients: usize = arg_or(args, "--clients", 50)?;
            let window = Duration::from_millis(arg_or(args, "--window-ms", 10_000)?);
            let server = arg(args, "--server-bin").map(PathBuf::from);
            measure_mixed(rows, &work, server.as_deref(), clients, window, &opts);
        }
        _ => {
            let dir = PathBuf::from(arg(args, "--dir").ok_or("--dir required")?);
            measure_reads(&fixture, &dir, &lanes, &opts)?;
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        eprintln!("see the module documentation at the top of crates/bench/src/bin/lane_bench.rs");
        return Ok(());
    }
    if args.iter().any(|a| a == "--measure") {
        return measure_main(&args);
    }
    orchestrate(&args)
}

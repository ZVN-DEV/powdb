//! Plan-wide validation: stray-aggregate rejection, JSON path typing, column
//! resolution and type checks, and negative slice counts.
//!
//! [`validate_plan`] runs all four on every execution, plan-cache hits
//! included, because they resolve against the catalog as it is NOW: a column
//! dropped between two executions of a cached plan must still be refused
//! (`tests/unknown_column_errors.rs` holds that). What keeps that affordable
//! is that the passes share one walk of the scan columns and borrow every
//! name they resolve instead of cloning it. Each pass used to collect the scan
//! columns for itself (three walks, plus a fourth for the join ambiguity
//! check), cloning every column name into a fresh `String` and building hash
//! sets of them per execution; that alone was about a quarter of a point
//! lookup's wall time.

use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::HashMap;

use crate::result::QueryError;
use powdb_storage::catalog::Catalog;

use crate::executor::eval::{date_unit_micros, validate_like_pattern};

use super::*;

/// A scan column in scope: its output name and declared type. The name is
/// borrowed from the catalog for a plain scan and owned only for the
/// `alias.field` shape a join produces.
pub(super) type ScanColumn<'a> = (Cow<'a, str>, TypeId);

/// Every plan-wide check, in the order they have always run, sharing a single
/// walk of the scan columns. This is the one entry point both dispatchers
/// call; the individual passes below are its pieces.
pub(crate) fn validate_plan(catalog: &Catalog, plan: &PlanNode) -> Result<(), QueryError> {
    validate_no_stray_aggregates(plan)?;
    let mut scope = Vec::new();
    collect_scan_columns(catalog, plan, &mut scope);
    validate_json_path_types(plan, &scope)?;
    validate_column_references(catalog, plan, &scope)?;
    validate_slice_counts(plan)
}

/// Reject any aggregate `FunctionCall` that survives planning into an
/// evaluable position (a projection field, a filter predicate, or a HAVING
/// clause). The grouped-aggregate planner rewrites every supported aggregate
/// into a `Field` reference to a computed column, so a surviving
/// `FunctionCall` means the aggregate sits somewhere the engine cannot
/// evaluate it. `eval_expr` would otherwise silently produce `Empty` there (a
/// wrong answer); this turns that into a typed error before any row is
/// evaluated. Walks the whole plan so fused fast paths cannot bypass it.
/// Column indices a predicate reads, INCLUDING the json columns that JSON `->`
/// path bases decode from. The compiled walker `predicate_column_indices`
/// (`collect_field_indices`) does not descend into `Expr::JsonPath`, so on its
/// own it would leave the json column undecoded and every path evaluate to the
/// empty set. This augments it with each path's base column so `decode_selective`
/// materializes the value the path walks.
pub(crate) fn predicate_column_indices_json(expr: &Expr, columns: &[String]) -> Vec<usize> {
    let mut indices = predicate_column_indices(expr, columns);
    collect_json_path_base_indices(expr, columns, &mut indices);
    indices.sort_unstable();
    indices.dedup();
    indices
}

/// Add the column index of every `JsonPath` base reachable from `expr`.
fn collect_json_path_base_indices(expr: &Expr, columns: &[String], out: &mut Vec<usize>) {
    match expr {
        Expr::JsonPath { base, .. } => {
            let name = match base.as_ref() {
                Expr::Field(n) => n.clone(),
                Expr::QualifiedField { qualifier, field } => format!("{qualifier}.{field}"),
                other => {
                    collect_json_path_base_indices(other, columns, out);
                    return;
                }
            };
            if let Some(idx) = columns.iter().position(|c| *c == name) {
                out.push(idx);
            }
        }
        Expr::BinaryOp(l, _, r) | Expr::Coalesce(l, r) => {
            collect_json_path_base_indices(l, columns, out);
            collect_json_path_base_indices(r, columns, out);
        }
        Expr::UnaryOp(_, i) | Expr::FunctionCall(_, i, _) | Expr::Cast(i, _) => {
            collect_json_path_base_indices(i, columns, out);
        }
        Expr::ScalarFunc(_, args) => {
            for a in args {
                collect_json_path_base_indices(a, columns, out);
            }
        }
        Expr::InList { expr, list, .. } => {
            collect_json_path_base_indices(expr, columns, out);
            for item in list {
                collect_json_path_base_indices(item, columns, out);
            }
        }
        Expr::InSubquery { expr, .. } => collect_json_path_base_indices(expr, columns, out),
        Expr::Case { whens, else_expr } => {
            for (c, r) in whens {
                collect_json_path_base_indices(c, columns, out);
                collect_json_path_base_indices(r, columns, out);
            }
            if let Some(e) = else_expr {
                collect_json_path_base_indices(e, columns, out);
            }
        }
        _ => {}
    }
}

/// Reject a JSON `->` path whose base column is not of type `json` (e.g.
/// `.age->x` on an int column) before any row is produced, so a mistyped path
/// never silently evaluates to the empty set on every row (the "database must
/// not have silent-wrong-answer paths" rule).
///
/// Resolution is deliberately conservative to never reject a VALID query: a
/// base name a `Project` node could redefine (shadowing the scan column), a
/// base that resolves to more than one type across joined tables, or a base
/// that resolves to no scan column at all, is skipped. Such paths fall through
/// to the generic evaluator, which safely yields `Empty` for a non-JSON base.
fn validate_json_path_types(plan: &PlanNode, scope: &[ScanColumn<'_>]) -> Result<(), QueryError> {
    let shadowed = ShadowedNames::new(plan);
    check_plan_json_paths(plan, scope, &shadowed)
}

/// Gather the output column names and types of every scan leaf reachable from
/// `plan`. `SeqScan`/`IndexScan`/`RangeScan` contribute bare column names;
/// `AliasScan` contributes `alias.field` names (the join output shape).
pub(super) fn collect_scan_columns<'a>(
    catalog: &'a Catalog,
    plan: &PlanNode,
    out: &mut Vec<ScanColumn<'a>>,
) {
    match plan {
        PlanNode::SeqScan { table }
        | PlanNode::IndexScan { table, .. }
        | PlanNode::IndexMultiScan { table, .. }
        | PlanNode::RangeScan { table, .. }
        | PlanNode::ExprIndexScan { table, .. }
        | PlanNode::ExprRangeScan { table, .. }
        | PlanNode::OrderedExprIndexScan { table, .. } => {
            if let Some(schema) = catalog.schema(table) {
                out.reserve(schema.columns.len());
                for c in &schema.columns {
                    out.push((Cow::Borrowed(c.name.as_str()), c.type_id));
                }
            }
        }
        PlanNode::AliasScan { table, alias } => {
            if let Some(schema) = catalog.schema(table) {
                out.reserve(schema.columns.len());
                for c in &schema.columns {
                    out.push((Cow::Owned(format!("{alias}.{}", c.name)), c.type_id));
                }
            }
        }
        PlanNode::Alias { input, alias } => {
            let start = out.len();
            collect_scan_columns(catalog, input, out);
            for (name, _) in &mut out[start..] {
                *name = Cow::Owned(format!("{alias}.{name}"));
            }
        }
        PlanNode::Filter { input, .. }
        | PlanNode::Project { input, .. }
        | PlanNode::NestedProject { input, .. }
        | PlanNode::Sort { input, .. }
        | PlanNode::Limit { input, .. }
        | PlanNode::Offset { input, .. }
        | PlanNode::Aggregate { input, .. }
        | PlanNode::Distinct { input }
        | PlanNode::GroupBy { input, .. }
        | PlanNode::Window { input, .. }
        | PlanNode::Update { input, .. }
        | PlanNode::Delete { input, .. }
        | PlanNode::Explain { input } => collect_scan_columns(catalog, input, out),
        PlanNode::NestedLoopJoin { left, right, .. } | PlanNode::Union { left, right, .. } => {
            collect_scan_columns(catalog, left, out);
            collect_scan_columns(catalog, right, out);
        }
        _ => {}
    }
}

/// The output names of every `Project` node, so a base name a projection could
/// rebind to a different type is left unvalidated by
/// [`json_path_base_error`].
///
/// Collected on first use rather than up front: most plans carry no `->` path
/// at all, and building the set for them on every execution was pure cost.
struct ShadowedNames<'a> {
    plan: &'a PlanNode,
    names: OnceCell<Vec<Cow<'a, str>>>,
}

impl<'a> ShadowedNames<'a> {
    fn new(plan: &'a PlanNode) -> Self {
        Self {
            plan,
            names: OnceCell::new(),
        }
    }

    fn contains(&self, name: &str) -> bool {
        self.names
            .get_or_init(|| {
                let mut names = Vec::new();
                collect_projected_names(self.plan, &mut names);
                names
            })
            .iter()
            .any(|shadowed| shadowed == name)
    }
}

/// Collect the output names produced by every `Project` node; see
/// [`ShadowedNames`].
fn collect_projected_names<'a>(plan: &'a PlanNode, out: &mut Vec<Cow<'a, str>>) {
    if let PlanNode::Project { fields, .. } = plan {
        for f in fields {
            if let Some(a) = &f.alias {
                out.push(Cow::Borrowed(a.as_str()));
            } else {
                match &f.expr {
                    Expr::Field(n) => {
                        out.push(Cow::Borrowed(n.as_str()));
                    }
                    Expr::QualifiedField { qualifier, field } => {
                        out.push(Cow::Owned(format!("{qualifier}.{field}")));
                    }
                    _ => {}
                }
            }
        }
    }
    match plan {
        PlanNode::Filter { input, .. }
        | PlanNode::Alias { input, .. }
        | PlanNode::Project { input, .. }
        | PlanNode::Sort { input, .. }
        | PlanNode::Limit { input, .. }
        | PlanNode::Offset { input, .. }
        | PlanNode::Aggregate { input, .. }
        | PlanNode::Distinct { input }
        | PlanNode::GroupBy { input, .. }
        | PlanNode::Window { input, .. }
        | PlanNode::Update { input, .. }
        | PlanNode::Delete { input, .. }
        | PlanNode::Explain { input } => collect_projected_names(input, out),
        PlanNode::NestedLoopJoin { left, right, .. } | PlanNode::Union { left, right, .. } => {
            collect_projected_names(left, out);
            collect_projected_names(right, out);
        }
        _ => {}
    }
}

/// Resolve `name` in `scope` to a single column type. Returns `None` when the
/// name is absent or resolves to more than one distinct type (ambiguous across
/// joined tables) — both cases are skipped by the caller.
///
/// A bare name falls back to the field half of a join's `alias.field` columns,
/// mirroring the runtime resolution in [`crate::executor::eval::resolve_column_index`]
/// so validation types the same column the evaluator will read.
pub(super) fn resolve_scan_type(name: &str, scope: &[ScanColumn<'_>]) -> Option<TypeId> {
    let exact = resolve_scan_type_by(scope, |n| n == name);
    if exact.is_some() || name.contains('.') {
        return exact;
    }
    resolve_scan_type_by(
        scope,
        |n| matches!(n.split_once('.'), Some((_, field)) if field == name),
    )
}

fn resolve_scan_type_by(
    scope: &[ScanColumn<'_>],
    matches_name: impl Fn(&str) -> bool,
) -> Option<TypeId> {
    let mut found: Option<TypeId> = None;
    for (n, t) in scope {
        if matches_name(n) {
            match found {
                None => found = Some(*t),
                Some(prev) if prev == *t => {}
                Some(_) => return None, // ambiguous
            }
        }
    }
    found
}

/// If `base` (the base of a `JsonPath`) resolves to a non-`json` scan column,
/// return a typed error message; otherwise `None`.
fn json_path_base_error(
    base: &Expr,
    scope: &[ScanColumn<'_>],
    shadowed: &ShadowedNames<'_>,
) -> Option<String> {
    let name: Cow<str> = match base {
        Expr::Field(n) => Cow::Borrowed(n.as_str()),
        Expr::QualifiedField { qualifier, field } => Cow::Owned(format!("{qualifier}.{field}")),
        // The parser flattens nested paths, so a JsonPath base is always a
        // Field/QualifiedField; anything else is left to the generic evaluator.
        _ => return None,
    };
    if shadowed.contains(&name) {
        return None;
    }
    match resolve_scan_type(&name, scope) {
        Some(TypeId::Json) | None => None,
        Some(other) => Some(format!(
            "'{}' is a {} column, not json: the '->' path operator requires a json column",
            name,
            type_id_to_name(other)
        )),
    }
}

/// Walk `expr`, validating the base of every `JsonPath` it contains.
fn check_expr_json_paths(
    expr: &Expr,
    scope: &[ScanColumn<'_>],
    shadowed: &ShadowedNames<'_>,
) -> Result<(), QueryError> {
    match expr {
        Expr::JsonPath { base, .. } => {
            if let Some(msg) = json_path_base_error(base, scope, shadowed) {
                return Err(QueryError::TypeError(msg));
            }
            check_expr_json_paths(base, scope, shadowed)
        }
        Expr::BinaryOp(l, _, r) | Expr::Coalesce(l, r) => {
            check_expr_json_paths(l, scope, shadowed)?;
            check_expr_json_paths(r, scope, shadowed)
        }
        Expr::UnaryOp(_, inner) | Expr::FunctionCall(_, inner, _) | Expr::Cast(inner, _) => {
            check_expr_json_paths(inner, scope, shadowed)
        }
        Expr::ScalarFunc(_, args) => {
            for a in args {
                check_expr_json_paths(a, scope, shadowed)?;
            }
            Ok(())
        }
        Expr::Window {
            args,
            partition_by,
            order_by,
            ..
        } => {
            for expr in args.iter().chain(partition_by) {
                check_expr_json_paths(expr, scope, shadowed)?;
            }
            for key in order_by {
                check_expr_json_paths(&key.expr, scope, shadowed)?;
            }
            Ok(())
        }
        Expr::InList { expr, list, .. } => {
            check_expr_json_paths(expr, scope, shadowed)?;
            for item in list {
                check_expr_json_paths(item, scope, shadowed)?;
            }
            Ok(())
        }
        Expr::Case { whens, else_expr } => {
            for (c, r) in whens {
                check_expr_json_paths(c, scope, shadowed)?;
                check_expr_json_paths(r, scope, shadowed)?;
            }
            if let Some(e) = else_expr {
                check_expr_json_paths(e, scope, shadowed)?;
            }
            Ok(())
        }
        // Subquery operands validate their own paths on their own plan; only
        // the outer operand is on this plan's scope.
        Expr::InSubquery { expr, .. } => check_expr_json_paths(expr, scope, shadowed),
        _ => Ok(()),
    }
}

/// Recurse `plan`, validating JSON paths in every expression-bearing field.
fn check_plan_json_paths(
    plan: &PlanNode,
    scope: &[ScanColumn<'_>],
    shadowed: &ShadowedNames<'_>,
) -> Result<(), QueryError> {
    match plan {
        PlanNode::Filter { input, predicate } => {
            check_expr_json_paths(predicate, scope, shadowed)?;
            check_plan_json_paths(input, scope, shadowed)
        }
        PlanNode::Project { input, fields } => {
            for f in fields {
                check_expr_json_paths(&f.expr, scope, shadowed)?;
            }
            check_plan_json_paths(input, scope, shadowed)
        }
        PlanNode::GroupBy {
            input,
            keys,
            aggregates,
            having,
        } => {
            for key in keys {
                check_expr_json_paths(&key.expr, scope, shadowed)?;
            }
            for aggregate in aggregates {
                check_expr_json_paths(&aggregate.argument, scope, shadowed)?;
            }
            if let Some(h) = having {
                check_expr_json_paths(h, scope, shadowed)?;
            }
            check_plan_json_paths(input, scope, shadowed)
        }
        PlanNode::NestedLoopJoin {
            left, right, on, ..
        } => {
            if let Some(on) = on {
                check_expr_json_paths(on, scope, shadowed)?;
            }
            check_plan_json_paths(left, scope, shadowed)?;
            check_plan_json_paths(right, scope, shadowed)
        }
        PlanNode::Union { left, right, .. } => {
            check_plan_json_paths(left, scope, shadowed)?;
            check_plan_json_paths(right, scope, shadowed)
        }
        PlanNode::Sort { input, keys } => {
            for key in keys {
                check_expr_json_paths(&key.expr, scope, shadowed)?;
            }
            check_plan_json_paths(input, scope, shadowed)
        }
        PlanNode::Aggregate {
            input, argument, ..
        } => {
            if let Some(argument) = argument {
                check_expr_json_paths(argument, scope, shadowed)?;
            }
            check_plan_json_paths(input, scope, shadowed)
        }
        PlanNode::Window { input, windows } => {
            for window in windows {
                for expr in window.args.iter().chain(&window.partition_by) {
                    check_expr_json_paths(expr, scope, shadowed)?;
                }
                for key in &window.order_by {
                    check_expr_json_paths(&key.expr, scope, shadowed)?;
                }
            }
            check_plan_json_paths(input, scope, shadowed)
        }
        PlanNode::Alias { input, .. }
        | PlanNode::NestedProject { input, .. }
        | PlanNode::Limit { input, .. }
        | PlanNode::Offset { input, .. }
        | PlanNode::Distinct { input }
        | PlanNode::Update { input, .. }
        | PlanNode::Delete { input, .. }
        | PlanNode::Explain { input } => check_plan_json_paths(input, scope, shadowed),
        _ => Ok(()),
    }
}

/// Reject a reference to a column that exists nowhere in the plan, and a
/// comparison between a column and a literal of an incompatible type.
///
/// `group`, `order` and `insert` already refused unknown columns; `filter` and
/// projections did not, so `User filter .agee > 25` returned the empty set,
/// `User { .agee }` returned a column of NULLs, and `User filter .agee = null
/// delete` matched (and would have deleted) every row. Likewise `.name > 25` on
/// a `str` column compared across types and returned every row.
///
/// Resolution is deliberately conservative so a VALID query is never rejected:
/// a plan with no resolvable scan is skipped entirely, `count(*)`'s `*`
/// sentinel is skipped, and a name a projection or aggregation REBINDS is
/// excluded from the type check (its scan type no longer describes it).
fn validate_column_references<'a>(
    catalog: &'a Catalog,
    plan: &'a PlanNode,
    scope: &'a [ScanColumn<'a>],
) -> Result<(), QueryError> {
    check_scanned_tables_exist(catalog, plan)?;
    if scope.is_empty() {
        // No scan resolved (DDL, a values-only insert, a view whose source is
        // not in this tree): there is nothing to resolve names against.
        return Ok(());
    }
    let mut rebound = Vec::new();
    let mut computed = Vec::new();
    collect_rebound_names(plan, &mut rebound, &mut computed);
    let mut ambiguous = ambiguous_bare_names(plan, catalog, scope);
    // Only a COMPUTED name is exempt from the ambiguity check, never a
    // projection alias. A grouping or window node binds a real row column that
    // the rest of the plan resolves by exact name, and the grouped resolver
    // reports its own bare-name ambiguity with a message that names both
    // candidates (`aggregate.rs::resolve_group_column`), so validation defers
    // to it. A projection alias only renames a column of the RESULT; it makes
    // nothing on the join input side resolvable, and letting it clear the set
    // silently un-guarded every OTHER field in the same projection:
    // `Cust join Ord on ... { name: Cust.name, .name }` resolved the bare
    // `.name` by suffix match and answered from whichever side the plan put
    // first, while the same `.name` alone was correctly refused.
    ambiguous.retain(|name| !computed.contains(&name.as_str()));
    let ctx = ColumnScope {
        rebound,
        ambiguous,
        scope: Cow::Borrowed(scope),
        display: HashMap::new(),
    };
    check_plan_columns(plan, &ctx)
}

/// Every table a plan reads must exist, reported as the missing table itself.
///
/// Without this, a query naming a table that is not there failed on whatever it
/// tried next and reported that instead: `count(Missing)` surfaced the storage
/// layer's generic error (wire class 0, "an internal error") while
/// `count(Missing filter .x = 1)` reported `TableNotFound`, and a join to a
/// missing table reported `column 'id' not found in table 'm'`, sending the
/// reader to look for a column in a table that was never there. Scans only:
/// a `type` names a table that must NOT exist yet, and `drop if exists` names
/// one that may be gone already.
fn check_scanned_tables_exist(catalog: &Catalog, plan: &PlanNode) -> Result<(), QueryError> {
    match plan {
        PlanNode::SeqScan { table }
        | PlanNode::AliasScan { table, .. }
        | PlanNode::IndexScan { table, .. }
        | PlanNode::IndexMultiScan { table, .. }
        | PlanNode::RangeScan { table, .. }
        | PlanNode::ExprIndexScan { table, .. }
        | PlanNode::ExprRangeScan { table, .. }
        | PlanNode::OrderedExprIndexScan { table, .. } => {
            if catalog.schema(table).is_none() {
                return Err(QueryError::TableNotFound(table.clone()));
            }
            Ok(())
        }
        PlanNode::Filter { input, .. }
        | PlanNode::Alias { input, .. }
        | PlanNode::Project { input, .. }
        | PlanNode::NestedProject { input, .. }
        | PlanNode::Sort { input, .. }
        | PlanNode::Limit { input, .. }
        | PlanNode::Offset { input, .. }
        | PlanNode::Aggregate { input, .. }
        | PlanNode::Distinct { input }
        | PlanNode::GroupBy { input, .. }
        | PlanNode::Window { input, .. }
        | PlanNode::Update { input, .. }
        | PlanNode::Delete { input, .. }
        | PlanNode::Explain { input } => check_scanned_tables_exist(catalog, input),
        PlanNode::NestedLoopJoin { left, right, .. } | PlanNode::Union { left, right, .. } => {
            check_scanned_tables_exist(catalog, left)?;
            check_scanned_tables_exist(catalog, right)
        }
        _ => Ok(()),
    }
}

/// Bare field names that a join exposes under more than one alias.
///
/// The runtime resolves an unqualified `.field` inside a join by suffix match
/// and takes the first hit ([`crate::executor::eval::resolve_column_index`]),
/// which for two aliases exposing the same field name would silently answer
/// from whichever side the plan happened to put first. There is no right
/// answer, so the reference is a typed error instead.
///
/// Only aliases inside ONE join scope conflict: the branches of a `union`
/// produce separate rows and each resolves its own names, so the walk stops at
/// a `Union`. A name a plain (unaliased) scan also exposes is resolved by exact
/// match at runtime and is therefore never ambiguous.
///
/// `scope` is the whole plan's scan scope, of which the join scope is a subset.
/// Only an alias contributes a dotted name, so a scope without one has nothing
/// to disambiguate and the join-scope walk is skipped: that is every
/// single-table plan.
fn ambiguous_bare_names(
    plan: &PlanNode,
    catalog: &Catalog,
    scope: &[ScanColumn<'_>],
) -> Vec<String> {
    if !scope.iter().any(|(name, _)| name.contains('.')) {
        return Vec::new();
    }
    let mut join_scope = Vec::new();
    collect_join_scope_columns(catalog, plan, &mut join_scope);
    // (field, the first qualifier seen exposing it)
    let mut owners: Vec<(&str, &str)> = Vec::new();
    let mut ambiguous: Vec<String> = Vec::new();
    for (name, _) in &join_scope {
        let Some((qualifier, field)) = name.split_once('.') else {
            continue;
        };
        match owners.iter().find(|(owned, _)| *owned == field) {
            Some((_, previous)) if *previous != qualifier => {
                if !ambiguous.iter().any(|known| known == field) {
                    ambiguous.push(field.to_string());
                }
            }
            Some(_) => {}
            None => owners.push((field, qualifier)),
        }
    }
    ambiguous.retain(|field| !join_scope.iter().any(|(name, _)| name == field.as_str()));
    ambiguous
}

/// [`collect_scan_columns`] restricted to one join scope: it does not cross a
/// `Union`, whose branches each resolve names against their own row.
fn collect_join_scope_columns<'a>(
    catalog: &'a Catalog,
    plan: &PlanNode,
    out: &mut Vec<ScanColumn<'a>>,
) {
    match plan {
        PlanNode::Union { .. } => {}
        PlanNode::SeqScan { .. }
        | PlanNode::IndexScan { .. }
        | PlanNode::IndexMultiScan { .. }
        | PlanNode::RangeScan { .. }
        | PlanNode::ExprIndexScan { .. }
        | PlanNode::ExprRangeScan { .. }
        | PlanNode::OrderedExprIndexScan { .. }
        | PlanNode::AliasScan { .. }
        | PlanNode::Alias { .. } => collect_scan_columns(catalog, plan, out),
        PlanNode::NestedLoopJoin { left, right, .. } => {
            collect_join_scope_columns(catalog, left, out);
            collect_join_scope_columns(catalog, right, out);
        }
        PlanNode::Filter { input, .. }
        | PlanNode::Project { input, .. }
        | PlanNode::Sort { input, .. }
        | PlanNode::Limit { input, .. }
        | PlanNode::Offset { input, .. }
        | PlanNode::Aggregate { input, .. }
        | PlanNode::Distinct { input }
        | PlanNode::GroupBy { input, .. }
        | PlanNode::Window { input, .. }
        | PlanNode::Update { input, .. }
        | PlanNode::Delete { input, .. }
        | PlanNode::Explain { input } => collect_join_scope_columns(catalog, input, out),
        _ => {}
    }
}

/// Resolution context for [`validate_column_references`].
///
/// Every collection here is a small vector searched linearly, not a hash set:
/// a plan resolves a handful of names against a handful of columns, and
/// building hash tables of cloned `String`s for that on every execution cost
/// more than the lookups it saved. Names are borrowed from the plan and the
/// catalog for the duration of the check.
#[derive(Clone)]
struct ColumnScope<'a> {
    /// Names bound to a computed expression rather than passed through from a
    /// scan, so their scan type must not drive the comparison type check.
    rebound: Vec<&'a str>,
    /// Bare field names more than one joined alias exposes; see
    /// [`ambiguous_bare_names`].
    ambiguous: Vec<String>,
    /// Scan columns with their types. Borrowed from the shared walk in
    /// [`validate_plan`]; only [`having_scope`] extends it, on its own copy.
    scope: Cow<'a, [ScanColumn<'a>]>,
    /// How an error message spells a name the plan invented. The grouped
    /// aggregate columns are called `__agg_0`, `__agg_1`, … in the plan, which
    /// is a name no query, schema or result set carries, so a refusal that
    /// quoted it pointed the reader at nothing. See [`having_scope`].
    display: HashMap<String, String>,
}

/// Collect names bound to a computed expression: projection aliases and the
/// synthetic outputs of grouping and window functions. Unlike
/// [`collect_projected_names`] this deliberately skips an unaliased `.col`,
/// which passes the scan column through unchanged and therefore keeps its type.
///
/// `computed` receives the grouping and window outputs only. Those become real
/// columns of the row later clauses read, while a projection alias only names a
/// column of the RESULT; the ambiguity check treats the two differently, see
/// [`validate_column_references`].
pub(super) fn collect_rebound_names<'a>(
    plan: &'a PlanNode,
    out: &mut Vec<&'a str>,
    computed: &mut Vec<&'a str>,
) {
    if let PlanNode::Project { fields, .. } = plan {
        for field in fields {
            if let Some(alias) = &field.alias {
                out.push(alias.as_str());
            }
        }
    }
    match plan {
        PlanNode::GroupBy {
            keys, aggregates, ..
        } => {
            for key in keys {
                out.push(key.output_name.as_str());
                computed.push(key.output_name.as_str());
            }
            for aggregate in aggregates {
                out.push(aggregate.output_name.as_str());
                computed.push(aggregate.output_name.as_str());
            }
        }
        PlanNode::Window { windows, .. } => {
            for window in windows {
                out.push(window.output_name.as_str());
                computed.push(window.output_name.as_str());
            }
        }
        _ => {}
    }
    match plan {
        PlanNode::Filter { input, .. }
        | PlanNode::Alias { input, .. }
        | PlanNode::Project { input, .. }
        | PlanNode::NestedProject { input, .. }
        | PlanNode::Sort { input, .. }
        | PlanNode::Limit { input, .. }
        | PlanNode::Offset { input, .. }
        | PlanNode::Aggregate { input, .. }
        | PlanNode::Distinct { input }
        | PlanNode::GroupBy { input, .. }
        | PlanNode::Window { input, .. }
        | PlanNode::Update { input, .. }
        | PlanNode::Delete { input, .. }
        | PlanNode::Explain { input } => collect_rebound_names(input, out, computed),
        PlanNode::NestedLoopJoin { left, right, .. } | PlanNode::Union { left, right, .. } => {
            collect_rebound_names(left, out, computed);
            collect_rebound_names(right, out, computed);
        }
        _ => {}
    }
}

/// Whether `name` is resolvable in this plan: a scan column, the bare field
/// half of a join's `alias.field` column (an unqualified reference inside a
/// join is resolved by suffix match at runtime, so the bare name is
/// legitimately known too), or a name a projection alias or a grouping,
/// aggregate or window output binds.
///
/// Only aliases and synthetic aggregation outputs ADD a name; an unaliased
/// `.col` in a projection just passes a scan column through, so it must not
/// vouch for itself (that is exactly how `User { .agee }` used to slip past
/// and return a column of NULLs).
fn column_is_known(name: &str, ctx: &ColumnScope<'_>) -> bool {
    // `count(*)` carries `*` as a sentinel field name, not a column.
    name == "*"
        || ctx.scope.iter().any(|(column, _)| {
            column.as_ref() == name
                || matches!(column.split_once('.'), Some((_, field)) if field == name)
        })
        || ctx.rebound.contains(&name)
}

/// Comparability class of a column type. Types whose literal spelling is a
/// string (datetime, uuid, bytes, json) are `Other` and never type-checked
/// here: coercion for those is per-value and lives in the evaluator.
#[derive(PartialEq, Clone, Copy)]
enum TypeClass {
    Numeric,
    Text,
    Bool,
    Other,
}

fn column_class(type_id: TypeId) -> TypeClass {
    match type_id {
        TypeId::Int | TypeId::Float => TypeClass::Numeric,
        TypeId::Str => TypeClass::Text,
        TypeId::Bool => TypeClass::Bool,
        _ => TypeClass::Other,
    }
}

fn literal_class(literal: &Literal) -> TypeClass {
    match literal {
        Literal::Int(_) | Literal::Float(_) => TypeClass::Numeric,
        Literal::String(_) => TypeClass::Text,
        Literal::Bool(_) => TypeClass::Bool,
    }
}

fn literal_type_name(literal: &Literal) -> &'static str {
    match literal {
        Literal::Int(_) => "int",
        Literal::Float(_) => "float",
        Literal::String(_) => "str",
        Literal::Bool(_) => "bool",
    }
}

/// If `expr` is a bare column reference that resolves to exactly one scan type
/// and is not rebound by a projection, return the name an error should call it
/// by and its type. The two differ only for a plan-invented name that
/// [`ColumnScope::display`] can spell the way the query did.
fn comparable_column<'e>(expr: &'e Expr, ctx: &ColumnScope<'_>) -> Option<(Cow<'e, str>, TypeId)> {
    let name: Cow<'e, str> = match expr {
        Expr::Field(name) => Cow::Borrowed(name.as_str()),
        Expr::QualifiedField { qualifier, field } => Cow::Owned(format!("{qualifier}.{field}")),
        _ => return None,
    };
    if ctx.rebound.iter().any(|rebound| *rebound == name) {
        return None;
    }
    let type_id = resolve_scan_type(&name, &ctx.scope)?;
    let reported = match ctx.display.get(name.as_ref()) {
        Some(display) => Cow::Owned(display.clone()),
        None => name,
    };
    Some((reported, type_id))
}

/// Reject a `like` whose subject or pattern is known not to be text.
///
/// `like_match` only ever runs on a `(Str, Str)` pair; every other pair
/// evaluates to false, so `.n like "abc"` on an int column and `.s like 5`
/// both returned an empty result where `=` returns a typed error for the same
/// mistake. Only operands whose type is fixed before execution are judged: a
/// computed expression, a cast, a json path or a bound parameter is left to
/// run.
fn like_type_error(left: &Expr, right: &Expr, ctx: &ColumnScope<'_>) -> Option<String> {
    like_operand_error(left, ctx, "subject").or_else(|| like_operand_error(right, ctx, "pattern"))
}

fn like_operand_error(expr: &Expr, ctx: &ColumnScope<'_>, role: &str) -> Option<String> {
    match expr {
        Expr::Literal(Literal::String(_)) => None,
        Expr::Literal(literal) => Some(format!(
            "type mismatch: the 'like' {role} must be str, got {}",
            literal_type_name(literal)
        )),
        _ => match comparable_column(expr, ctx)? {
            (_, TypeId::Str) => None,
            (name, type_id) => Some(format!(
                "type mismatch for column '{name}': 'like' matches str, not {}",
                type_id_to_name(type_id)
            )),
        },
    }
}

/// Reject a `length()` whose operand is known to have no length.
///
/// `length` measures a `str` in characters and a `bytes` in bytes. Nothing else
/// has a length, and the evaluator answered `Empty` for everything else, so
/// `length(.blob)` on a `bytes` column and `length(.n)` on an int column both
/// came back null on every row with no error to search for. `bytes` now
/// answers; the rest is refused here, naming the column and its type the way a
/// mistyped `like` operand already is.
///
/// Only operands whose type is fixed before execution are judged, the same rule
/// `like` follows: a computed expression, a cast, a json path or a bound
/// parameter is left to run.
fn length_type_error(args: &[Expr], ctx: &ColumnScope<'_>) -> Option<String> {
    match args.first()? {
        Expr::Literal(Literal::String(_)) => None,
        Expr::Literal(literal) => Some(format!(
            "type mismatch: the 'length' argument must be str or bytes, got {}",
            literal_type_name(literal)
        )),
        argument => match comparable_column(argument, ctx)? {
            (_, TypeId::Str | TypeId::Bytes) => None,
            (name, type_id) => Some(format!(
                "type mismatch for column '{name}': 'length' measures str or bytes, not {}",
                type_id_to_name(type_id)
            )),
        },
    }
}

/// The type a grouped aggregate's output column carries, so `having` can be
/// type-checked against it.
fn aggregate_output_type(aggregate: &GroupAgg, input: &ColumnScope<'_>) -> Option<TypeId> {
    match aggregate.function {
        AggFunc::Count | AggFunc::CountDistinct => Some(TypeId::Int),
        AggFunc::Avg => Some(TypeId::Float),
        // A sum keeps the summed column's own type, and min/max return one of
        // the values themselves.
        AggFunc::Sum | AggFunc::Min | AggFunc::Max => {
            comparable_column(&aggregate.argument, input).map(|(_, type_id)| type_id)
        }
    }
}

/// The scope a `having` predicate actually resolves against: the grouped row,
/// whose columns are the group keys and the aggregate outputs.
///
/// Both are in `rebound` for every other clause, because after grouping the
/// name no longer describes the scan column it came from. For `having` that is
/// exactly backwards: it is the only clause that reads the grouped row, and the
/// key and aggregate output types are known here. Without them
/// `having count(.id) = "x"` and `having .s = 5` were the one place a mistyped
/// comparison stayed silent.
fn having_scope<'a>(
    ctx: &ColumnScope<'a>,
    keys: &[GroupKey],
    aggregates: &[GroupAgg],
) -> ColumnScope<'a> {
    // The key and aggregate ARGUMENTS read the pre-grouping row, where this
    // node's own output names do not shadow anything.
    let is_output_name = |name: &str| {
        keys.iter().any(|key| key.output_name == name)
            || aggregates.iter().any(|agg| agg.output_name == name)
    };
    let mut input = ctx.clone();
    input.rebound.retain(|name| !is_output_name(name));
    let mut grouped = ctx.clone();
    for key in keys {
        if let Some((_, type_id)) = comparable_column(&key.expr, &input) {
            grouped.rebound.retain(|name| *name != key.output_name);
            grouped
                .scope
                .to_mut()
                .push((Cow::Owned(key.output_name.clone()), type_id));
        }
    }
    for aggregate in aggregates {
        if let Some(type_id) = aggregate_output_type(aggregate, &input) {
            grouped
                .rebound
                .retain(|name| *name != aggregate.output_name);
            grouped
                .scope
                .to_mut()
                .push((Cow::Owned(aggregate.output_name.clone()), type_id));
            grouped.display.insert(
                aggregate.output_name.clone(),
                aggregate_display_name(aggregate),
            );
        }
    }
    grouped
}

/// The name a refusal gives a grouped aggregate: the call the user wrote,
/// rendered back from the plan. It is the same name an unaliased projection of
/// the same aggregate carries in the result set (`T group .s { count(.n) }`
/// comes back with a column called `count(.n)`), so the reader can find it.
fn aggregate_display_name(aggregate: &GroupAgg) -> String {
    crate::ast::projection_output_name(&Expr::FunctionCall(
        aggregate.function,
        Box::new(aggregate.argument.clone()),
        aggregate.mode,
    ))
}

/// Reject `column <cmp> literal` (either orientation) when the two sides
/// cannot compare, e.g. `.name > 25` on a `str` column, which used to return
/// every row. Mirrors the message `insert` already produces for the same class
/// of mistake.
fn comparison_type_error(
    left: &Expr,
    op: BinOp,
    right: &Expr,
    ctx: &ColumnScope<'_>,
) -> Option<String> {
    let (column, literal) = match (left, right) {
        (column, Expr::Literal(literal)) => (column, literal),
        (Expr::Literal(literal), column) => (column, literal),
        _ => return None,
    };
    let (name, type_id) = comparable_column(column, ctx)?;
    // A string literal against a json column compares as a document: the
    // literal is parsed and canonicalized exactly as it would be on insert
    // (`eval::coerce_value`), so `.j = "{ \"a\": 1 }"` matches regardless
    // of key order or whitespace. That makes an unparseable literal a typed
    // error here, before any row is read — the alternative was the silent
    // empty result the oracle ledger carried as
    // `json-column-never-equals-a-string-literal`. Ordered comparisons stay
    // refused: documents have no order against text. Non-string literals
    // against a json column keep today's strict inequality (a doc never
    // equals a bare int/bool literal); scalars inside documents compare via
    // `->` paths and `json_text`.
    if type_id == TypeId::Json {
        if let Literal::String(text) = literal {
            if !matches!(op, BinOp::Eq | BinOp::Neq) {
                return Some(format!(
                    "cannot order json column '{name}' against a string; documents \
                     compare with = and != only (use -> or json_text for scalars)"
                ));
            }
            if let Err(e) = powdb_storage::pj1::parse_json_text(text) {
                return Some(format!(
                    "invalid JSON compared with json column '{name}': {e}"
                ));
            }
        }
        return None;
    }
    let column_class = column_class(type_id);
    let literal_class = literal_class(literal);
    if column_class == TypeClass::Other || column_class == literal_class {
        return None;
    }
    Some(format!(
        "type mismatch for column '{}': expected {:?}, got {}",
        name,
        type_id,
        literal_type_name(literal)
    ))
}

/// What an operand contributes to an arithmetic operator (`+ - * /`).
enum ArithOperand {
    Numeric,
    /// An operand whose type is fixed before execution and is not a number,
    /// carrying its PowQL spelling for the error message.
    NonNumeric(&'static str),
    /// A computed expression, a cast, a bound parameter, or a name a
    /// projection rebinds: not typable before execution, so not checked.
    Unknown,
}

fn arith_operand(expr: &Expr, ctx: &ColumnScope<'_>) -> ArithOperand {
    match expr {
        Expr::Literal(Literal::Int(_) | Literal::Float(_)) => ArithOperand::Numeric,
        Expr::Literal(literal) => ArithOperand::NonNumeric(literal_type_name(literal)),
        Expr::Field(_) | Expr::QualifiedField { .. } => match comparable_column(expr, ctx) {
            Some((_, TypeId::Int | TypeId::Float)) => ArithOperand::Numeric,
            Some((_, other)) => ArithOperand::NonNumeric(type_id_to_name(other)),
            None => ArithOperand::Unknown,
        },
        _ => ArithOperand::Unknown,
    }
}

/// The PowQL spelling of an arithmetic operator. Only the four arithmetic
/// operators reach here, so `Div` covers the final arm.
fn arith_op_symbol(op: BinOp) -> &'static str {
    match op {
        BinOp::Add => "+",
        BinOp::Sub => "-",
        BinOp::Mul => "*",
        _ => "/",
    }
}

/// Reject arithmetic the evaluator cannot perform, which used to fall through
/// to `Value::Empty` and answer a query with a missing value instead of an
/// error (`Ev { .ts + 1 }` on a datetime column, `.id + "x"`, `.n / 0`).
///
/// Datetime arithmetic is deliberately an error rather than micros arithmetic.
/// v0.20.0 made a DateTime and an Int COMPARE as micros because a timestamp
/// literal has no distinct PowQL spelling and the comparison has one obvious
/// meaning. Arithmetic does not: the result type of `datetime + int` (datetime
/// or micros?) and of `datetime - datetime` (an interval PowDB has no type for)
/// are open design questions, and `date_add` / `date_diff` already spell both
/// unambiguously. Erroring keeps the door open, since widening an error into a
/// supported operation later is backward compatible and the reverse is not.
///
/// The two rejections carry DIFFERENT variants because they are different
/// mistakes. An operand of the wrong type really is a type mismatch, so it
/// keeps [`QueryError::TypeError`] and its `type mismatch: ` prefix. A divisor
/// of zero is well typed and simply has no answer, so prefixing it with
/// `type mismatch: ` told the caller something false; it is an
/// [`QueryError::Execution`] refusal instead. Both classify as the wire class
/// `execution` (2), so this changes no class byte, only the sentence.
fn arithmetic_type_error(
    left: &Expr,
    op: BinOp,
    right: &Expr,
    ctx: &ColumnScope<'_>,
) -> Option<QueryError> {
    for operand in [left, right] {
        if let ArithOperand::NonNumeric(type_name) = arith_operand(operand, ctx) {
            return Some(QueryError::TypeError(format!(
                "operator '{}' is not defined for {}; arithmetic requires int or float{}",
                arith_op_symbol(op),
                type_name,
                if type_name == "datetime" {
                    " (use date_add / date_diff for timestamps)"
                } else {
                    ""
                }
            )));
        }
    }
    let divisor_is_zero = match right {
        Expr::Literal(Literal::Int(value)) => *value == 0,
        Expr::Literal(Literal::Float(value)) => *value == 0.0,
        _ => false,
    };
    if op == BinOp::Div && divisor_is_zero {
        // Leads with `cannot` so the server's egress allowlist
        // (`SAFE_ERROR_PREFIXES` in crates/server/src/handler/classify.rs) still
        // forwards it verbatim now that it no longer starts with
        // `type mismatch`.
        return Some(QueryError::Execution(
            "cannot divide by zero: the divisor is the literal 0".to_string(),
        ));
    }
    None
}

/// Reject a `date_add` whose literal amount overflows its unit multiply. The
/// multiply is checked at runtime too (`eval::eval_scalar_func`), but there it
/// can only yield the empty set; a literal amount is known before any row is
/// read, so it becomes a real error.
///
/// An amount too large for its unit is an arithmetic overflow, not a type
/// mismatch, so it is an [`QueryError::Execution`] refusal phrased to lead with
/// `cannot` (both for truth and to stay inside the server's egress allowlist).
fn date_add_overflow_error(args: &[Expr]) -> Option<QueryError> {
    let (Some(Expr::Literal(Literal::Int(amount))), Some(Expr::Literal(Literal::String(unit)))) =
        (args.get(1), args.get(2))
    else {
        return None;
    };
    let factor = date_unit_micros(unit)?;
    amount.checked_mul(factor).is_none().then(|| {
        QueryError::Execution(format!(
            "cannot compute date_add: amount {amount} overflows the representable range in units of '{unit}'"
        ))
    })
}

fn check_expr_columns(expr: &Expr, ctx: &ColumnScope<'_>) -> Result<(), QueryError> {
    match expr {
        Expr::Field(name) => {
            if !column_is_known(name, ctx) {
                return Err(QueryError::ColumnNotFound {
                    table: String::new(),
                    column: name.clone(),
                });
            }
            if ctx.ambiguous.iter().any(|ambiguous| ambiguous == name) {
                return Err(QueryError::Execution(format!(
                    "cannot resolve column '{name}': more than one joined table exposes it, qualify it as <alias>.{name}"
                )));
            }
            Ok(())
        }
        Expr::QualifiedField { qualifier, field } => {
            if !column_is_known(&format!("{qualifier}.{field}"), ctx) {
                return Err(QueryError::ColumnNotFound {
                    table: qualifier.clone(),
                    column: field.clone(),
                });
            }
            Ok(())
        }
        Expr::BinaryOp(left, op, right) => {
            if matches!(
                op,
                BinOp::Eq | BinOp::Neq | BinOp::Lt | BinOp::Gt | BinOp::Lte | BinOp::Gte
            ) {
                if let Some(message) = comparison_type_error(left, *op, right, ctx) {
                    return Err(QueryError::Execution(message));
                }
            }
            if *op == BinOp::Like {
                if let Some(message) = like_type_error(left, right, ctx) {
                    return Err(QueryError::Execution(message));
                }
                // A literal pattern is judged before any row is read, so a
                // malformed escape fails the same way on an empty table as
                // on a full one. Validation runs on plan-cache hits too, so
                // a substituted literal is judged here as well.
                if let Expr::Literal(Literal::String(pattern)) = right.as_ref() {
                    if let Err(error) = validate_like_pattern(pattern) {
                        return Err(QueryError::Execution(error.to_string()));
                    }
                }
            }
            if matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div) {
                if let Some(error) = arithmetic_type_error(left, *op, right, ctx) {
                    return Err(error);
                }
            }
            check_expr_columns(left, ctx)?;
            check_expr_columns(right, ctx)
        }
        Expr::Coalesce(left, right) => {
            check_expr_columns(left, ctx)?;
            check_expr_columns(right, ctx)
        }
        Expr::UnaryOp(_, inner) | Expr::FunctionCall(_, inner, _) | Expr::Cast(inner, _) => {
            check_expr_columns(inner, ctx)
        }
        Expr::JsonPath { base, .. } => check_expr_columns(base, ctx),
        Expr::ScalarFunc(func, args) => {
            if *func == ScalarFn::DateAdd {
                if let Some(error) = date_add_overflow_error(args) {
                    return Err(error);
                }
            }
            if *func == ScalarFn::Length {
                if let Some(message) = length_type_error(args, ctx) {
                    return Err(QueryError::Execution(message));
                }
            }
            for arg in args {
                check_expr_columns(arg, ctx)?;
            }
            Ok(())
        }
        Expr::InList { expr, list, .. } => {
            check_expr_columns(expr, ctx)?;
            for item in list {
                check_expr_columns(item, ctx)?;
            }
            Ok(())
        }
        Expr::Case { whens, else_expr } => {
            for (when, then) in whens {
                check_expr_columns(when, ctx)?;
                check_expr_columns(then, ctx)?;
            }
            if let Some(else_expr) = else_expr {
                check_expr_columns(else_expr, ctx)?;
            }
            Ok(())
        }
        Expr::Window {
            args,
            partition_by,
            order_by,
            ..
        } => {
            for expr in args.iter().chain(partition_by) {
                check_expr_columns(expr, ctx)?;
            }
            for key in order_by {
                check_expr_columns(&key.expr, ctx)?;
            }
            Ok(())
        }
        // A subquery resolves against its own plan, which is validated when it
        // executes; only the outer operand belongs to this scope.
        Expr::InSubquery { expr, .. } => check_expr_columns(expr, ctx),
        _ => Ok(()),
    }
}

fn check_plan_columns(plan: &PlanNode, ctx: &ColumnScope<'_>) -> Result<(), QueryError> {
    match plan {
        PlanNode::Filter { input, predicate } => {
            check_expr_columns(predicate, ctx)?;
            check_plan_columns(input, ctx)
        }
        PlanNode::Project { input, fields } => {
            for field in fields {
                check_expr_columns(&field.expr, ctx)?;
            }
            check_plan_columns(input, ctx)
        }
        PlanNode::GroupBy {
            input,
            keys,
            aggregates,
            having,
        } => {
            for key in keys {
                check_expr_columns(&key.expr, ctx)?;
            }
            for aggregate in aggregates {
                check_expr_columns(&aggregate.argument, ctx)?;
            }
            if let Some(having) = having {
                check_expr_columns(having, &having_scope(ctx, keys, aggregates))?;
            }
            check_plan_columns(input, ctx)
        }
        PlanNode::Sort { input, keys } => {
            for key in keys {
                check_expr_columns(&key.expr, ctx)?;
            }
            check_plan_columns(input, ctx)
        }
        PlanNode::Aggregate {
            input, argument, ..
        } => {
            if let Some(argument) = argument {
                check_expr_columns(argument, ctx)?;
            }
            check_plan_columns(input, ctx)
        }
        PlanNode::NestedLoopJoin {
            left, right, on, ..
        } => {
            if let Some(on) = on {
                check_expr_columns(on, ctx)?;
            }
            check_plan_columns(left, ctx)?;
            check_plan_columns(right, ctx)
        }
        PlanNode::Union { left, right, .. } => {
            check_plan_columns(left, ctx)?;
            check_plan_columns(right, ctx)
        }
        // A nested projection resolves child fields against the child table's
        // own scope, which this flat scope does not model; the executor
        // resolves and reports those itself.
        PlanNode::NestedProject { input, .. } => check_plan_columns(input, ctx),
        PlanNode::Alias { input, .. }
        | PlanNode::Limit { input, .. }
        | PlanNode::Offset { input, .. }
        | PlanNode::Distinct { input }
        | PlanNode::Window { input, .. }
        | PlanNode::Update { input, .. }
        | PlanNode::Delete { input, .. }
        | PlanNode::Explain { input } => check_plan_columns(input, ctx),
        _ => Ok(()),
    }
}

/// Reject a negative `limit` / `offset`. Both are cast with `as usize` at
/// execution, so `limit -1` wrapped to `usize::MAX` and silently returned every
/// row instead of erroring.
fn validate_slice_counts(plan: &PlanNode) -> Result<(), QueryError> {
    match plan {
        PlanNode::Limit { input, count } => {
            check_non_negative(count, "limit")?;
            validate_slice_counts(input)
        }
        PlanNode::Offset { input, count } => {
            check_non_negative(count, "offset")?;
            validate_slice_counts(input)
        }
        PlanNode::OrderedExprIndexScan { limit, offset, .. } => {
            check_non_negative(limit, "limit")?;
            if let Some(offset) = offset {
                check_non_negative(offset, "offset")?;
            }
            Ok(())
        }
        PlanNode::Filter { input, .. }
        | PlanNode::Alias { input, .. }
        | PlanNode::Project { input, .. }
        | PlanNode::NestedProject { input, .. }
        | PlanNode::Sort { input, .. }
        | PlanNode::Aggregate { input, .. }
        | PlanNode::Distinct { input }
        | PlanNode::GroupBy { input, .. }
        | PlanNode::Window { input, .. }
        | PlanNode::Update { input, .. }
        | PlanNode::Delete { input, .. }
        | PlanNode::Explain { input } => validate_slice_counts(input),
        PlanNode::NestedLoopJoin { left, right, .. } | PlanNode::Union { left, right, .. } => {
            validate_slice_counts(left)?;
            validate_slice_counts(right)
        }
        _ => Ok(()),
    }
}

fn check_non_negative(count: &Expr, what: &str) -> Result<(), QueryError> {
    match count {
        Expr::Literal(Literal::Int(value)) if *value < 0 => Err(QueryError::Execution(format!(
            "{what} must not be negative, got {value}"
        ))),
        _ => Ok(()),
    }
}

fn validate_no_stray_aggregates(plan: &PlanNode) -> Result<(), QueryError> {
    match plan {
        PlanNode::Project { input, fields } => {
            for f in fields {
                check_expr_no_aggregate(&f.expr)?;
            }
            validate_no_stray_aggregates(input)?;
        }
        PlanNode::Filter { input, predicate } => {
            check_expr_no_aggregate(predicate)?;
            validate_no_stray_aggregates(input)?;
        }
        PlanNode::GroupBy {
            input,
            keys,
            aggregates,
            having,
        } => {
            for key in keys {
                check_expr_no_aggregate(&key.expr)?;
            }
            for aggregate in aggregates {
                check_expr_no_aggregate(&aggregate.argument)?;
            }
            if let Some(h) = having {
                check_expr_no_aggregate(h)?;
            }
            validate_no_stray_aggregates(input)?;
        }
        PlanNode::NestedLoopJoin {
            left, right, on, ..
        } => {
            if let Some(on) = on {
                check_expr_no_aggregate(on)?;
            }
            validate_no_stray_aggregates(left)?;
            validate_no_stray_aggregates(right)?;
        }
        PlanNode::Union { left, right, .. } => {
            validate_no_stray_aggregates(left)?;
            validate_no_stray_aggregates(right)?;
        }
        PlanNode::Sort { input, keys } => {
            for key in keys {
                check_expr_no_aggregate(&key.expr)?;
            }
            validate_no_stray_aggregates(input)?;
        }
        PlanNode::Aggregate {
            input, argument, ..
        } => {
            if let Some(argument) = argument {
                check_expr_no_aggregate(argument)?;
            }
            validate_no_stray_aggregates(input)?;
        }
        PlanNode::Window { input, windows } => {
            for window in windows {
                for expr in window.args.iter().chain(&window.partition_by) {
                    check_expr_no_aggregate(expr)?;
                }
                for key in &window.order_by {
                    check_expr_no_aggregate(&key.expr)?;
                }
            }
            validate_no_stray_aggregates(input)?;
        }
        PlanNode::Alias { input, .. }
        | PlanNode::NestedProject { input, .. }
        | PlanNode::Limit { input, .. }
        | PlanNode::Offset { input, .. }
        | PlanNode::Distinct { input }
        | PlanNode::Update { input, .. }
        | PlanNode::Delete { input, .. }
        | PlanNode::Explain { input } => {
            validate_no_stray_aggregates(input)?;
        }
        _ => {}
    }
    Ok(())
}

/// Recurse an expression tree, rejecting any aggregate `FunctionCall`. Does
/// not descend into subquery `QueryExpr`s (they are materialized and
/// evaluated on their own path), only their outer operand expression.
fn check_expr_no_aggregate(expr: &Expr) -> Result<(), QueryError> {
    match expr {
        Expr::FunctionCall(..) => Err(QueryError::Execution(
            "invalid query: aggregate function in an unsupported position".to_string(),
        )),
        Expr::BinaryOp(l, _, r) | Expr::Coalesce(l, r) => {
            check_expr_no_aggregate(l)?;
            check_expr_no_aggregate(r)
        }
        Expr::UnaryOp(_, inner) | Expr::Cast(inner, _) | Expr::JsonPath { base: inner, .. } => {
            check_expr_no_aggregate(inner)
        }
        Expr::ScalarFunc(_, args) => {
            for a in args {
                check_expr_no_aggregate(a)?;
            }
            Ok(())
        }
        Expr::InList { expr: e, list, .. } => {
            check_expr_no_aggregate(e)?;
            for item in list {
                check_expr_no_aggregate(item)?;
            }
            Ok(())
        }
        Expr::InSubquery { expr: e, .. } => check_expr_no_aggregate(e),
        Expr::Case { whens, else_expr } => {
            for (c, r) in whens {
                check_expr_no_aggregate(c)?;
                check_expr_no_aggregate(r)?;
            }
            if let Some(e) = else_expr {
                check_expr_no_aggregate(e)?;
            }
            Ok(())
        }
        Expr::Window {
            args,
            partition_by,
            order_by,
            ..
        } => {
            for expr in args.iter().chain(partition_by) {
                check_expr_no_aggregate(expr)?;
            }
            for key in order_by {
                check_expr_no_aggregate(&key.expr)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

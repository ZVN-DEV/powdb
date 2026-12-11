//! The plan-cache literal-insert fast path (`execute_cached_literal_insert`)
//! must open the same statement boundary as the generic `PlanNode::Insert`
//! dispatch: refuse inside an aborted explicit transaction, and run inside a
//! statement transaction so any failure after validation rolls the row back.
//!
//! Only the second and later inserts of one shape take the fast path, so every
//! test primes the cache with a first insert of the same shape.
//!
//! F1 and F3 of the PR #296 server review.
use powdb_query::executor::Engine;
use powdb_query::result::{QueryError, QueryResult};

fn ex(e: &mut Engine, q: &str) -> Result<QueryResult, QueryError> {
    e.execute_powql(q)
}

fn count(e: &mut Engine, q: &str) -> String {
    format!("{:?}", e.execute_powql(q).unwrap())
}

/// F3: an insert inside an ABORTED explicit transaction is refused with
/// `TransactionAborted`, like every other statement shape, instead of
/// reporting `Modified(1)`.
#[test]
fn cached_insert_in_aborted_transaction_is_refused() {
    let d = tempfile::tempdir().unwrap();
    let mut e = Engine::new(d.path()).unwrap();
    ex(&mut e, "type T { required unique id: int, v: int }").unwrap();
    ex(&mut e, "insert T { id := 1, v := 1 }").unwrap(); // cache miss: primes the entry
    ex(&mut e, "insert T { id := 2, v := 2 }").unwrap(); // cache hit
    ex(&mut e, "begin").unwrap();
    assert!(ex(&mut e, "T filter .nope = 1").is_err()); // aborts the transaction
    let r = ex(&mut e, "insert T { id := 3, v := 3 }");
    assert!(
        matches!(r, Err(QueryError::TransactionAborted)),
        "insert in an aborted transaction must be refused, got {r:?}"
    );
    // A shape error on a cached shape is refused the same way: the aborted
    // check comes before validation, as on the generic path.
    let r = ex(&mut e, "insert T { id := \"x\", v := 3 }");
    assert!(
        matches!(r, Err(QueryError::TransactionAborted)),
        "a mistyped insert in an aborted transaction must be refused, got {r:?}"
    );
    ex(&mut e, "rollback").unwrap();
    assert_eq!(count(&mut e, "count(T)"), "Scalar(Int(2))");
}

/// F1: when the view-dirty bookkeeping fails, the client is told the insert
/// failed, so the row must not be in the heap, must not be committed by the
/// next statement, and must not survive a reopen.
#[test]
fn failed_cached_insert_leaves_no_row() {
    let d = tempfile::tempdir().unwrap();
    let mut e = Engine::new(d.path()).unwrap();
    for q in [
        "type S { required id: int, v: int }",
        "insert S { id := 1, v := 5 }",
        "insert S { id := 2, v := 6 }",
        "materialize SV as S filter .v > 0",
        "count(SV)", // refresh: the view is clean again
    ] {
        ex(&mut e, q).unwrap();
    }
    // Fault injection: occupy the view registry's temp path with a directory,
    // so persisting the clean -> dirty transition fails (as ENOSPC/EIO would).
    let tmp = d.path().join(format!(
        "{}.tmp",
        powdb_storage::data_dir::VIEW_REGISTRY_FILE
    ));
    std::fs::create_dir(&tmp).unwrap();
    let r = ex(&mut e, "insert S { id := 3, v := 7 }");
    std::fs::remove_dir(&tmp).unwrap();
    assert!(r.is_err(), "fault injection did not fire: {r:?}");

    assert_eq!(
        count(&mut e, "count(S filter .id = 3)"),
        "Scalar(Int(0))",
        "an insert reported as failed is visible"
    );
    ex(&mut e, "insert S { id := 4, v := 8 }").unwrap();
    assert_eq!(count(&mut e, "count(S)"), "Scalar(Int(3))");
    drop(e);
    let mut e = Engine::new(d.path()).unwrap();
    assert_eq!(
        count(&mut e, "count(S filter .id = 3)"),
        "Scalar(Int(0))",
        "an insert reported as failed was committed and survived a reopen"
    );
    assert_eq!(count(&mut e, "count(S)"), "Scalar(Int(3))");
    assert_eq!(count(&mut e, "count(SV)"), "Scalar(Int(3))");
}

/// A cached insert that fails validation (type mismatch, missing required
/// column) or a unique check leaves no row, aborts an explicit transaction the
/// way the generic path does, and a following cached insert still commits.
#[test]
fn cached_insert_errors_leave_no_row_and_abort_explicit_transactions() {
    let d = tempfile::tempdir().unwrap();
    let mut e = Engine::new(d.path()).unwrap();
    ex(
        &mut e,
        "type U { required unique id: int, required v: int }",
    )
    .unwrap();
    ex(&mut e, "insert U { id := 1, v := 1 }").unwrap(); // primes the cache
    ex(&mut e, "insert U { id := 2, v := 2 }").unwrap(); // cache hit

    // Autocommit failures through the cached shape.
    assert!(ex(&mut e, "insert U { id := \"x\", v := 3 }").is_err());
    assert!(ex(&mut e, "insert U { id := 2, v := 3 }").is_err()); // duplicate
    assert_eq!(count(&mut e, "count(U)"), "Scalar(Int(2))");
    ex(&mut e, "insert U { id := 3, v := 3 }").unwrap();

    // Inside an explicit transaction a failing cached insert aborts it.
    ex(&mut e, "begin").unwrap();
    ex(&mut e, "insert U { id := 4, v := 4 }").unwrap();
    assert!(ex(&mut e, "insert U { id := 4, v := 5 }").is_err()); // duplicate
    assert!(matches!(
        ex(&mut e, "insert U { id := 5, v := 5 }"),
        Err(QueryError::TransactionAborted)
    ));
    ex(&mut e, "rollback").unwrap();

    // A cached insert in a committed transaction persists; one in a rolled
    // back transaction does not.
    ex(&mut e, "begin").unwrap();
    ex(&mut e, "insert U { id := 6, v := 6 }").unwrap();
    ex(&mut e, "commit").unwrap();
    ex(&mut e, "begin").unwrap();
    ex(&mut e, "insert U { id := 7, v := 7 }").unwrap();
    ex(&mut e, "rollback").unwrap();

    drop(e);
    let mut e = Engine::new(d.path()).unwrap();
    assert_eq!(count(&mut e, "count(U)"), "Scalar(Int(4))");
    for (id, want) in [(1, 1), (2, 1), (3, 1), (4, 0), (5, 0), (6, 1), (7, 0)] {
        assert_eq!(
            count(&mut e, &format!("count(U filter .id = {id})")),
            format!("Scalar(Int({want}))"),
            "id {id}"
        );
    }
}

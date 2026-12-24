# Contributing to AgentVector

Thanks for helping improve `agentvec`!

## Reporting issues

Please include:

* the output of `SELECT * FROM agentvec_build_info();`
* the PostgreSQL version and platform (`SELECT version();`)
* the index DDL (including every `WITH (...)` reloption)
* the failing SQL, the plan (`EXPLAIN (ANALYZE, BUFFERS)`), and the exact error
* what you expected to happen

## Proposing a change

1. Open an issue first for anything larger than a bug fix — especially anything
   that touches the on-disk layout, the segment lifecycle or the memory bounds.
2. Fork, branch from `main`, and make your change.
3. Add a test that fails before your change and passes after it.  For an access
   method this usually means a `#[pg_test]` test plus, where relevant, a gate in
   `tests/agentvec_audit_gates.sh`.
4. Keep the check-list green:

   ```bash
   cargo fmt --all
   cargo clippy --all-targets --no-default-features --features "pg_test pg17" -- -D warnings
   RUST_TEST_THREADS=1 cargo pgrx test --no-default-features --features "pg_test pg17" -- pg17
   ```

5. Open a pull request describing the invariant your change protects or
   restores.

## What reviewers look for

* **Memory bounds.** Every allocation sized by user input must be bounded by
  `maintenance_work_mem` (builds) or `work_mem` (queries), or by an explicit
  GUC.
* **MVCC.** Heap access goes through the table AM with the scan's snapshot;
  consolidation uses `OldestXmin` plus `HeapTupleSatisfiesVacuum` and follows
  HOT chains.
* **Crash safety.** Publish by atomically rewriting a single page.  A reader
  must never walk state that a concurrent writer is halfway through changing.
* **Observability.** New behaviour should be visible in
  `agentvec_index_info()` / `agentvec_last_scan_stats()` or in the server log at
  `DEBUG1` — silent state machines are not maintainable.

## Licence

By contributing, you agree that your contributions are licensed under the
[PostgreSQL License](LICENSE), the same licence as this project.

## Code of Conduct

Participation is governed by [`CODE_OF_CONDUCT.md`](CODE_OF_CONDUCT.md).

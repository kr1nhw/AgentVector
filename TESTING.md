# Testing

`agentvec` has two test layers.

## 1. Rust tests (`#[pg_test]` and unit tests)

```bash
cargo pgrx test --no-default-features --features "pg_test pg17" -- pg17
```

`RUST_TEST_THREADS=1` is required:

* the pgrx framework initialises the postgres backend from the libtest main
  thread, and its test binary panics when first invoked from a worker thread;
* the vacuum-lifecycle tests need their deleted rows to be globally dead — a
  parallel test's open transaction would keep them alive and make `VACUUM` skip
  them.

Run one test:

```bash
RUST_TEST_THREADS=1 cargo pgrx test --no-default-features \
  --features "pg_test pg17" -- pg17 test_agentvec_consolidate_recall_vs_exact
```

Pure-Rust unit tests also run in-process, without a server:

```bash
cargo test --lib --no-default-features --features pg17
```

That command runs *every* test in the library target, including the
`#[pg_test]` bodies that pgrx compiles into client-side wrappers.  Those
wrappers need the pgrx framework, so they report `Could not initialize test
framework` unless they are run through `cargo pgrx test`; the pure-Rust tests
in the same run are the ones that pass (128 of them).  `cargo pgrx test` is
the authoritative runner — it runs both kinds.

### Linux: PostgreSQL symbol stubs for the test binary

On Linux, `cargo pgrx test` links a standalone unit-test executable that
references PostgreSQL backend symbols (`SPI_*`, `palloc`, ereport internals)
from `#[pg_test]` bodies.  Rust does not emit per-function sections, so
`--gc-sections` cannot discard a test body that shares a codegen unit with its
(kept) client-side `#[test]` wrapper, and those symbols only exist inside the
postgres executable.

`agentvec/test_stubs.c` (compiled by `build.rs`) provides weak stub definitions
of those symbols.  A `#[cfg(all(test, target_os = "linux"))] #[link(name =
"test_stubs", kind = "static")]` block in `src/lib.rs` links the stub archive
into test binaries only — the extension shared library never sees the stubs, so
inside postgres the real backend symbols are used.  If a new pgrx/backend symbol
is reachable from a test build, the link fails with an "undefined symbol" list;
add the missing symbol to `test_stubs.c` (weak definitions are inert unless
executed, and the stub aborts loudly if a client-side test ever actually calls
backend code).

### Running as a non-root user (containers)

`initdb` refuses to run as root.  Inside a root container:

```bash
useradd -m pgtest
PGRX_HOME=/root/.pgrx RUST_TEST_THREADS=1 \
    cargo pgrx test --no-default-features --features "pg_test pg17" -- pg17 --runas pgtest
```

## 2. End-to-end acceptance and adversarial suite

[`tests/agentvec_audit_gates.sh`](tests/agentvec_audit_gates.sh) starts its own
throwaway PostgreSQL instance and drives the extension from SQL: every audit
finding (`AV-01`..`AV-30`) has a gate, and `ATK-01`..`ATK-07` attack the memory
bounds (nested-loop `LATERAL` rescans, `work_mem`-starved probes, a 1 MiB
centroid cache under multi-index thrash, an immediate-crash `UNLOGGED` index).

```bash
PSQL=/path/to/psql \
PG_CTL=/path/to/pg_ctl \
PG_RUN_AS=$(whoami) \
PGDATA=/tmp/agentvec_pgdata \
PGHOST=/tmp \
PGPORT=55432 \
PGLOG=/tmp/agentvec_av.log \
bash tests/agentvec_audit_gates.sh
```

Notes:

* The script expects a PostgreSQL *already running* at `PGHOST:PGPORT`, owned by
  the user that runs the suite.  Run it as that user, or as root with
  `PG_RUN_AS` naming them (then `pg_ctl` is invoked through `su`, which is the
  form the suite was originally written for).
* The instance must have `shared_preload_libraries = 'agentvec-0.1.0'`: the
  `UNLOGGED` crash-recovery gate (AV-10) restarts it with `-m immediate`.  On a
  Neon compute the list must also contain `neon_rmgr`, because the fork's
  recovery needs its own resource manager.
* `PGDATA`, `PGPORT`, `PGHOST` and `PGLOG` default to `/tmp` paths and can be
  overridden.
* CI runs this suite as the `gates` job (PostgreSQL 17, vanilla).
* It also greps the server log for relcache reference leaks, unreleased buffer
  pins and corruption errors, and fails the run if any appear.

## What the gates cover

| Gate group | Coverage |
| --- | --- |
| `AV-01`..`AV-06` | calibrated bound / recall ordering, cosine + inner product on WARM segments, consolidation vector fidelity, insert-vs-seal TOCTOU, concurrent consolidation claim, scan lock during vacuum |
| `AV-07`..`AV-13` | MVCC + HOT chains, vacuum dead accounting and block reclamation, `ambuildempty` on `INIT_FORKNUM`, router TID limits, scan memory/CPU behaviour |
| `AV-14`..`AV-16` | router `ef_search` scaling, consolidation byte budgets, v2 write-path reconciliation |
| `AV-17`..`AV-26` | typmod/NaN validation, NaN `NULL` ordering, block reclamation, `SK_ISNULL` guards, scan-side dedup, router GC, cost model + `pgstat_count_index_scan`, WARM compaction, worker auto-launch |
| `AV-27`..`AV-30` | build OOM budget, query OOM bounds, centroid cache LRU, large-region caps |
| `ATK-01`..`ATK-07` | adversarial out-of-memory and memory-leak attacks, zero relcache/buffer leaks |

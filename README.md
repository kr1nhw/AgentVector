# AgentVector — `agentvec`, a multi-level segmented vector index for PostgreSQL

[![License: PostgreSQL](https://img.shields.io/badge/license-PostgreSQL-blue.svg)](LICENSE)
[![CI](https://github.com/kr1nhw/AgentVector/actions/workflows/ci.yml/badge.svg)](https://github.com/kr1nhw/AgentVector/actions/workflows/ci.yml)
[![PostgreSQL 14–18](https://img.shields.io/badge/PostgreSQL-14--18-336791.svg)](https://www.postgresql.org)
[![Built with pgrx](https://img.shields.io/badge/built%20with-pgrx-0.16.1-orange.svg)](https://github.com/pgcentralfoundation/pgrx)

`agentvec` is a PostgreSQL index access method for approximate nearest-neighbour
search over [pgvector](https://github.com/pgvector/pgvector)'s `vector` type.
It keeps writes immediately searchable while moving bulk data into compressed,
immutable segments — an LSM-style tree of index segments, so a workload of
continuous inserts and queries does not need a rebuild to stay fast.

```sql
CREATE EXTENSION vector;
CREATE EXTENSION agentvec;

CREATE TABLE items (id bigserial PRIMARY KEY, embedding vector(768));
CREATE INDEX items_embedding_idx ON items USING agentvec (embedding vector_l2_ops);

SELECT id FROM items ORDER BY embedding <-> $1 LIMIT 10;
```

## Why another vector index?

A vector index faces two requirements that pull in opposite directions:

* **Writes must be visible immediately.** An insert that only becomes searchable
  after a background merge is an insert that a user cannot read back.
* **Queries must not pay for that.** Scanning a chain of freshly inserted,
  uncompressed rows costs more on every query.

`agentvec` resolves this by keeping the two representations as separate
*segments* of one index and letting a query see all of them at once:

| Level | Algorithm | Written by | Role |
| --- | --- | --- | --- |
| **HOT** | HNSW graph (`hnswsq`) | `INSERT` | Small, mutable, immediately searchable. Sealed when it fills. |
| **WARM** | IVF + RaBitQ (`ivf`) | consolidation | Sealed HOT segments merged into one immutable, compressed segment. |
| **COLD** | IVF + RaBitQ | size-tiered compaction | WARM segments merged as they accumulate, so query fan-out stays bounded. |

A **centroid router** selects which WARM/COLD segments a query needs, and every
candidate carries a **calibrated lower bound** — so a scan reranks only the rows
its bound actually requires against the heap. `LIMIT 10` costs tens of reranks,
not thousands.

## Features

* **Single access method** — `USING agentvec (embedding vector_l2_ops)`, with
  L2 (`<->`), cosine (`<=>`) and inner product (`<#>`) operator classes.
* **Immediate visibility** — a committed `INSERT` is searchable at once, with no
  index rewrite and no background-merge latency.
* **Bounded query fan-out** — the router and size-tiered compaction keep the
  number of segments a query touches a small constant as tables grow.
* **Compressed immutable segments** — RaBitQ 1-bit / 2-bit codes with a
  calibrated bound, so a scan prunes before it reranks.
* **Explicit memory bounds** — `maintenance_work_mem` for builds, `work_mem` for
  scans, byte-budgeted per-backend caches (`agentvec.centroid_cache_mb`), and no
  `palloc` leaks on the nested-loop/`LATERAL` path.
* **MVCC-correct** — snapshot-bounded heap fetches through the table AM, HOT
  chain following, and vacuum support that reclaims blocks.
* **Observability** — `agentvec_index_info()`, `agentvec_last_scan_stats()`,
  `agentvec_consolidate()`, `agentvec_compact_warm()`,
  `agentvec_run_maintenance()`, and `agentvec_build_info()`.
* **No forks required** — builds against vanilla PostgreSQL 14–18, and against
  Neon's PostgreSQL with `--features neon`.

## Installation

### From source

Requirements: PostgreSQL 14–18 with server headers, [pgvector](https://github.com/pgvector/pgvector)
(developed and tested against 0.8.6), a recent stable Rust toolchain, and
`cargo-pgrx` at the version pinned by this crate (`0.16.1`).

```bash
# 1. pgvector must be installed in the target PostgreSQL (agentvec's opclasses
#    are bound to pgvector's `vector` type)
git clone https://github.com/pgvector/pgvector && cd pgvector && make && make install && cd ..

# 2. cargo-pgrx, at the version in agentvec/Cargo.toml
cargo install --locked cargo-pgrx --version 0.16.1

# 3. Point pgrx at the PostgreSQL you are installing into
cargo pgrx init --pg17 $(which pg_config)   # or --pg16 / --pg18, matching that build

# 4. Build and install
git clone https://github.com/kr1nhw/AgentVector
cd AgentVector
cargo pgrx install --release --no-default-features --features pg17
```

`--sudo` is required when the PostgreSQL directories need elevated permissions.

> **x86-64 requires AVX2 + FMA.** The distance kernels are AVX2/FMA on x86-64
> (NEON on aarch64) and there is no scalar fallback on x86-64. Add
> `RUSTFLAGS="-C target-feature=+avx2,+fma"` if your build environment does not
> pass `-C target-cpu=native`.

> **Building for Neon.** Neon's PostgreSQL fork changes the fmgr ABI, so the
> library must be compiled against that fork's headers:
> `cargo pgrx init --pg17 <neon-pg_config>` and then
> `cargo pgrx install --no-default-features --features pg17,neon`. The crate
> checks the ABI at build time on both sides and refuses to produce an artifact
> that would fail with "magic block mismatch" when loaded.

### Enabling the extension

```sql
CREATE EXTENSION IF NOT EXISTS vector;
CREATE EXTENSION IF NOT EXISTS agentvec;
```

For `UNLOGGED` tables to be crash-recoverable, add the library to
`shared_preload_libraries`:

```ini
shared_preload_libraries = 'agentvec-0.1.0'
```

## Usage

```sql
CREATE TABLE items (
    id        bigserial PRIMARY KEY,
    category  int,
    embedding vector(768)
);

-- Index options are reloptions on the index itself
CREATE INDEX items_embedding_idx
    ON items USING agentvec (embedding vector_l2_ops)
    WITH (ivf_lists = 316, ivf_probes = 32, hot_segment_max_rows = 50000);

-- Approximate k-NN
SET enable_seqscan = off;
SELECT id FROM items ORDER BY embedding <-> $1 LIMIT 100;

-- What is the index doing?
SELECT * FROM agentvec_index_info('items_embedding_idx');
SELECT * FROM agentvec_last_scan_stats();

-- Maintenance (normally done by the background worker)
SELECT agentvec_consolidate('items_embedding_idx');   -- HOT  -> WARM
SELECT agentvec_compact_warm('items_embedding_idx');  -- WARM -> COLD
SELECT agentvec_run_maintenance('items_embedding_idx');
```

The index is an `ORDER BY` access method: it answers
`ORDER BY embedding <op> query LIMIT k` plans. It deliberately does **not**
answer `count(*)` or non-ordered scans, and its cost model refuses those plans
rather than silently under-counting.

### Index options

| Option | Default | Meaning |
| --- | --- | --- |
| `ivf_lists` | 100 | IVF lists per WARM/COLD segment (max 2047; ≈ √rows is a good first guess). |
| `ivf_probes` | 10 | Lists probed per activated WARM/COLD segment. |
| `rabitq_bits` | 1 | Bits per dimension in compressed segments. |
| `hot_segment_max_rows` | 50000 | Rows a HOT segment absorbs before it is sealed. |
| `hot_m` / `hot_ef_construction` | 16 / 64 | HNSW parameters of a HOT segment. |
| `hot_storage_layout` | `plain` | HOT entry layout: `plain`, `ieeefp16`, `ieeefp8`, `f8`, `sq8`, `sq16`. |
| `hot_segment_count` | 1 | HOT segments accepting inserts concurrently (`0` = adapt to write load). |
| `router_top_m` | 8 | WARM/COLD segments the centroid router may activate. |
| `warm_segment_target_rows` | 1000000 | Target size for WARM compaction. |
| `cold_segment_target_rows` | 10000000 | Target size for COLD payloads. |
| `search_candidates` | 0 | Per-segment candidate cap (`0` = bounded globally by `work_mem`). |
| `maintenance_interval` | 60000 (ms) | Minimum spacing between automatic maintenance cycles. |
| `maintenance_max_bytes` | 64 MiB | Per-cycle byte budget for maintenance work. |
| `migration_batch_rows` | 5000 | Rows converted per maintenance batch. |

### Runtime GUCs

| GUC | Default | Meaning |
| --- | --- | --- |
| `agentvec.bound_sigma` | 1.5 | $z$-sigma multiplier on the RaBitQ lower bound. Raise it for recall, lower it for speed. |
| `agentvec.ivf_probes` | 0 | Query-time probe override (`0` = the index's reloption). |
| `agentvec.router_ef_search` | 0 | Router `ef_search` override (`0` = adaptive). |
| `agentvec.max_scan_candidates` | 0 | Hard cap on buffered candidates per query (`0` = derive from `work_mem`). |
| `agentvec.centroid_cache_mb` | 32 | Per-backend centroid page cache budget. |
| `agentvec.rerank_batch_size` | 0 | Rerank batch size (`0` = adaptive 64 → 128 → 256). |
| `agentvec.rerank_read_stream` | `on` | Use PostgreSQL 17/18 `ReadStream` lookahead for rerank heap reads. |
| `agentvec.rerank_prune_slack` | 0.0 | Relative slack on the exact-rerank emission frontier (`0` = exact certification). |
| `agentvec.maintenance_worker` | `on` | Launch the per-database maintenance worker automatically. |
| `hnswsq.ef_search` | 40 | HOT-segment graph search width. |

Full reference — every reloption, GUC, function, failure mode and tuning
procedure: [`docs/agentvec.md`](docs/agentvec.md).  Engine formats:
[`docs/hnswsq.md`](docs/hnswsq.md) (HOT) and [`docs/ivfrq.md`](docs/ivfrq.md)
(WARM/COLD).

## Architecture

```text
block 0  : AgentVecMetaPage     single-item page, atomic read-modify-write
block 1  : SegmentDirectory     chained item, copy-on-write republished
dynamic  : segment headers      the atomic publication point of a segment
dynamic  : segment payloads     append-only entry chains, one per run
```

The invariant the design rests on is that **logical identity is stable while the
physical representation is versioned**: a segment is identified by a stable
`segment_id`, readers only ever walk *published* state, and writers publish by
atomically rewriting the single page that owns the state they changed.

Design documents:

* [`docs/design/agentvec_system_design_and_implementation_plan.md`](docs/design/agentvec_system_design_and_implementation_plan.md) — the segment lifecycle, levels and phases.
* [`docs/design/agentvec_vamana_write_path.md`](docs/design/agentvec_vamana_write_path.md) — the v2 write path (incremental router, HOT pool, size-tiered merge).
* [`docs/design/agentvec_immutable_segments_vamana_centroids.md`](docs/design/agentvec_immutable_segments_vamana_centroids.md) — immutable segments and centroid routing.
* [`docs/design/agentvec_phase0_technology_decision_record.md`](docs/design/agentvec_phase0_technology_decision_record.md) — why RaBitQ, why HNSW-for-HOT.

## Production audit

The access method was put through a full production-readiness audit — 30
findings (`AV-01`..`AV-30`) covering correctness, concurrency, MVCC, crash
safety, memory bounds and observability — plus an adversarial
out-of-memory / memory-leak suite (`ATK-01`..`ATK-07`). Every finding is fixed
and gated:

* [`docs/agentvec-issue-audit-2026-12.md`](docs/agentvec-issue-audit-2026-12.md) — the findings.
* [`docs/agentvec-fix-plan-2026-12.md`](docs/agentvec-fix-plan-2026-12.md) — the fixes and their acceptance gates.
* [`tests/agentvec_audit_gates.sh`](tests/agentvec_audit_gates.sh) — the runnable gate suite (see [Testing](#testing)).

## Testing

### Rust tests (pgrx)

```bash
cargo pgrx test --no-default-features --features "pg_test pg17" -- pg17
```

`RUST_TEST_THREADS=1` is required: the pgrx framework initialises from the
libtest main thread, and the vacuum-lifecycle tests need their deleted rows to
be globally dead.

### End-to-end gate suite

The acceptance/adversarial suite starts its own throwaway PostgreSQL instance:

```bash
PSQL=$(which psql) PG_CTL=$(which pg_ctl) \
PG_RUN_AS=$(whoami) PGDATA=/tmp/agentvec_pgdata PGPORT=55432 \
bash tests/agentvec_audit_gates.sh
```

It must not be run as root (`initdb` refuses root); `PG_RUN_AS` names the
unprivileged user that owns `PGDATA`. See [`TESTING.md`](TESTING.md).

## Compatibility

| PostgreSQL | Status |
| --- | --- |
| 18 | supported (CI) |
| 17 | supported (CI) |
| 16 | supported (CI) |
| 15 | supported (CI) |
| 14 | build-only: no `ReadStream` prefetch path |

Requires [pgvector](https://github.com/pgvector/pgvector) for the `vector` type
(developed and tested against 0.8.6); the `agentvec` operator classes are bound
to pgvector's type and operators at `CREATE EXTENSION` time.

## Limitations

* Parallel index builds (`amcanparallel`) are not implemented.
* `agentvec` answers `ORDER BY <distance>` queries only; it is not a general
  purpose index and refuses non-ordered plans in its cost model.
* The maintenance worker is a dynamic background worker, one per database.
* Indexes are not `REINDEX CONCURRENTLY`-aware; use `REINDEX` (the segment
  directory is rebuilt).

## Contributing

Issues and pull requests are welcome — see [`CONTRIBUTING.md`](CONTRIBUTING.md)
and [`DEVELOPMENT.md`](DEVELOPMENT.md). By contributing you agree that your
contributions are licensed under the PostgreSQL License.

## License

[PostgreSQL License](LICENSE) — the same license as PostgreSQL, pgvector and
pgvectorscale. See [`NOTICE`](NOTICE) for provenance.

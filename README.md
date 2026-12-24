# AgentVector — `agentvec`, a multi-level segmented vector index for PostgreSQL

[![License: PostgreSQL](https://img.shields.io/badge/license-PostgreSQL-blue.svg)](LICENSE)
[![CI](https://github.com/kr1nhw/AgentVector/actions/workflows/ci.yml/badge.svg)](https://github.com/kr1nhw/AgentVector/actions/workflows/ci.yml)
[![PostgreSQL 14–18](https://img.shields.io/badge/PostgreSQL-14--18-336791.svg)](https://www.postgresql.org)
[![Targets: portable + Neon](https://img.shields.io/badge/targets-portable%20%2B%20Neon-00e599.svg)](#two-build-targets-portable-and-neon)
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

> **Building for Neon.** Neon's PostgreSQL fork is a separate build target, not
> a flag on the portable one — see [Two build targets: portable and
> Neon](#two-build-targets-portable-and-neon) below.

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

## Two build targets: portable and Neon

The access method builds for two deliberately different servers, and the
difference is not cosmetic: Neon's PostgreSQL fork changes the fmgr ABI, the
`smgropen()` signature, and what a bulk index build may do to the storage layer.

|  | **Portable** | **Neon** |
| --- | --- | --- |
| Feature flag | `--features pg17` (the default) | `--features pg17,neon` |
| Server | vanilla PostgreSQL 14–18 | Neon's PostgreSQL fork |
| fmgr ABI | `PostgreSQL` | `Neon Postgres` |
| `smgropen()` | two arguments | three (adds `relpersistence`) |
| Bulk `CREATE INDEX` | pages written and WAL-logged directly | wrapped in `smgr_start_unlogged_build` → `smgr_finish_unlogged_build_phase_1` → `log_newpage_range` → `smgr_end_unlogged_build` |
| Rerank lookahead | PostgreSQL 17/18 `ReadStream` (`agentvec.rerank_read_stream`) | the same code path |
| `UNLOGGED` index recovery | ordinary | needs `neon_rmgr` preloaded alongside `agentvec-0.1.0` |

**Why the Neon build differs.** A bulk build here writes whole pages straight to
the relation, bypassing the path Neon's storage layer uses to assign per-page
LSNs. Those pages land at LSN 0, and the next checkpoint aborts the whole
compute:

```text
PANIC: [NEON_SMGR] Page 174 of relation 1663/16389/16910.0 is evicted with zero LSN
```

`--features neon` routes every build (`ambuild`, `ambuildempty`,
`build_embedded_region`, `build_region`) through the fork's unlogged-build hooks
in `access_method/neon_build.rs`, so the finished fork is handed over as one
logged range instead. On vanilla PostgreSQL that module is not compiled and the
build path is unchanged.

Prefetching was the other Neon-specific hazard: `PrefetchBuffer` on a compute
that had just written zero-LSN pages could evict them, so the rerank path no
longer uses it — lookahead goes through PostgreSQL 17/18 `ReadStream` on *both*
targets, which is why a Neon compute is no longer a special case for query
latency.

The two targets cannot be mixed up by accident. `src/lib.rs` asserts the ABI at
build time in both directions (a fork-built artifact is refused for a vanilla
target and vice versa), and `agentvec_build_info()` reports after the fact what
an installed `.so` was built for and what it is running on:

```sql
SELECT * FROM agentvec_build_info();
--  version            | 0.1.0         |
--  built_for_postgres | 170005        |
--  server_postgres    | 170005        |
--  abi                | Neon Postgres | fork
--  neon_feature       | true          |
--  target             | x86_64-linux  |
```

### Measured results

**Validation.** Both targets are gated. The portable row is measured on
aarch64 (PG 17.5 and 18); the Neon rows on x86-64 PG 17.5.

| Target | Suite | Result |
| --- | --- | --- |
| Portable (vanilla), PG 17.5 and 18 | `cargo build`, `cargo clippy --all-targets -- -D warnings`, `cargo test --lib` | clean build, zero warnings, 128 pure-Rust unit tests pass |
| Neon fork, PG 17.5 | `cargo pgrx test --features "pg_test pg17 neon"` | **168 passed, 0 failed, 1 ignored** |
| Neon fork, PG 17.5, release build | `tests/agentvec_audit_gates.sh` | **22/22 gates** — `AV-01`…`AV-30`, `ATK-01`…`ATK-07`, zero relcache/buffer leaks |

The adversarial gates attack the memory bounds from the outside — nested-loop
rescans, `work_mem`-starved probes, a 1 MiB centroid cache under multi-index
thrash, a crash in the middle of an `UNLOGGED` index — and their measurements
are in [Memory](#memory) below.

**On a disaggregated Neon compute** (Cohere 768-d, squared L2, `LIMIT 100`,
index built with `ivf_lists ≈ √rows`).  Recall is against exact ground truth —
50 queries for 10 k and 100 k, 20 for 1 M:

| rows | index | bytes/row | bulk build | probes → recall@100 | margin-safe point |
| --- | --- | --- | --- | --- | --- |
| 10 k | 4.3 MB | 455 | 6.8 s @ 1 CU | 16 → 0.893 · 24 → 0.965 · **32 → 0.992** · 48 → 0.998 | **32 probes** |
| 100 k | 23.1 MB | 243 | 56.9 s @ 2 CU | 8 → 0.741 · 16 → 0.865 · 24 → 0.921 · 32 → 0.957 · **48 → 0.986** | **48 probes** |
| 1 M | 169.7 MB | 178 | 540.6 s @ 4 CU | 32 → 0.944 · **64 → 0.9835** · 128 → 0.9945 · 256 → 0.995 | **64 probes** |

`recall@100 ≥ 0.95` — the acceptance gate — is reached at 24 / 32 / 64 probes
for 10 k / 100 k / 1 M.  One step above that is the operating point the bold
cell reports: **0.9835–0.992 recall@100** on all three sizes.

#### Storage

What the index takes on disk, against the heap it indexes.  Bytes per row
*fall* with size: the 1-bit RaBitQ code (96 B at 768 d, padded to
1024 → 128 B) dominates at small N while the per-row TID/sum terms and the
32-row SoA padding amortise at large N.

| rows | index | bytes/row | raw heap | index ÷ heap |
| --- | --- | --- | --- | --- |
| 10 k | 4.3 MB | 455 | 30 MB | ~7× smaller |
| 100 k | 23.1 MB | 243 | 302 MB | ~13× smaller |
| 1 M | 169.7 MB | 178 | 4 029 MB | ~24× smaller |
| 10 M | 1.41 GiB | ~151 | ~30.7 GB of raw vectors | ~20× smaller |

The 10 M index builds in 2 969 s on 8 CU, holds recall@100 = 0.985 at 64 probes,
and fits inside that shape's 4 GiB `shared_buffers` (100% L0 hit); the 1 M index
fits 512 MB but not the 8 MB a 0.25 CU pod gets, which is why that shape falls
back to pageserver round-trips.

#### Memory

Both sides are bounded by settings you already tune, and the bounds are gated:

* **Builds** are held to `maintenance_work_mem`: Pass‑2 IVF accumulation takes at
  most half of it, and the 32-row SoA transpose is ≤ 4 MiB.  A 100 k × 1024-d
  build under a 512 MiB pod peaks at **21 MB** anonymous RSS — it used to be
  OOM-killed at 50 000 rows with 321 MB — and a 512-dim × 512-list consolidation
  under `maintenance_work_mem = 1 MB` keeps in-transaction contexts at **40 960 B**.
  A 1 M Cohere build peaks at ~8 GiB, so 10 M needs a ≥ 96 GiB shape or an
  out-of-pod build.
* **Queries** are held to `work_mem` (or `agentvec.max_scan_candidates`): at
  `work_mem = 64 kB` an 8 000-row full probe is bounded to 4 096 candidates, and
  `agentvec.max_scan_candidates = 512` bounds it to 512.  The per-backend
  centroid page cache is a byte-budgeted LRU, `agentvec.centroid_cache_mb`
  (32 MiB default; 1 MiB survives 120 multi-index thrash scans).
* **Nothing leaks.** 2 000 nested-loop `LATERAL` rescans inside one query grow
  the backend by **140 kB**; 400 caught `NaN`/`Infinity` unwind exceptions leak
  **4 kB** and no buffers; the router build for 2 047 centroids stays at 8 192 B
  of in-transaction context.

#### Cost at the gate point

Single client unless noted:

| rows | gate probes | p50 @ 8 CU | p95 @ 8 CU | QPS, 8 clients | smallest usable CU |
| --- | --- | --- | --- | --- | --- |
| 10 k | 24 | 3.3 ms | 3.8 ms | 1 744 | 1 CU (3.4 ms); 0.25 CU throttles at ≥4 clients |
| 100 k | 32 | 6.8 ms | 8.1 ms | 805 (868 @ 4 CU) | 1 CU single-client; 4 CU under concurrency |
| 1 M | 64 | 25.9 ms | 37.1 ms | 246 (255 @ 4 CU) | 4 CU — 1 CU degrades to 199 ms at 8 clients |

Three findings from those runs shaped the design, and are worth knowing before
sizing a deployment:

* **A single query is one core of work.** Latency is flat from 1 CU to 8 CU for
  10 k and 100 k rows (3.4 ms at both for 10 k): extra compute buys throughput,
  not per-query latency.  Throughput saturates at 4 CU — 868 QPS at 4 CU vs 805
  at 8 CU on 100 k rows — while 0.25 CU delivers ~30× less of it (26 QPS),
  because at that size the pod's local file cache cannot hold the index
  (`shared_buffers` is 8 MB at 0.25 CU).
* **The tail is where small pods lose.** At 1 M rows the gate point holds
  p95 37 ms at 8 CU but 475 ms at 0.25 CU: the index does not fit, so rerank
  heap reads fall back to pageserver round-trips.  Each query also costs 26–28 ms
  of CPU there, which a 1 CU pod cannot absorb at concurrency (97% of CFS
  periods throttled at 8 clients).
* **The bulk build is single-threaded.** The 1 M build used 0.71 cores of the 4
  available — `max_parallel_maintenance_workers` does not apply to this access
  method yet, which is the cheapest remaining build-time lever.

Full records — every cell of the matrix, the perf profiles behind the
bound-driven rerank, and the Neon fetch/rerank plan — are in [`docs/`](docs/).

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

The acceptance/adversarial suite runs from CI too (the `gates` job), against a
throwaway instance whose PGDATA, socket directory and log it is handed:

```bash
# any user that owns PGDATA
PSQL=$(which psql) PG_CTL=$(which pg_ctl) PG_RUN_AS=$(whoami) \
PGDATA=/tmp/agentvec_pgdata PGHOST=/tmp PGPORT=55432 PGLOG=/tmp/agentvec_av.log \
bash tests/agentvec_audit_gates.sh
```

Run it as the user that owns `PGDATA`, or as root with `PG_RUN_AS` naming that
user (`initdb` refuses to run as root). The instance must have
`shared_preload_libraries = 'agentvec-0.1.0'` — the `UNLOGGED` crash-recovery
gate restarts it, and a Neon compute additionally needs `neon_rmgr` in that
list. See [`TESTING.md`](TESTING.md).

## Compatibility

| PostgreSQL | CI |
| --- | --- |
| 18 | clippy `-D warnings` + `cargo pgrx test` |
| 17 | clippy `-D warnings` + `cargo pgrx test` + the acceptance gate suite |
| 16 | clippy `-D warnings`, all targets (compile gate) |
| 15 | clippy `-D warnings`, all targets (compile gate) |
| 14 | clippy `-D warnings`, all targets (compile gate); no `ReadStream` prefetch path |

The 14–16 cells are compile gates: they catch an API that does not exist on
those majors (PostgreSQL 16 introduced `RelFileNumber`/`RelFileLocator` and
`smgrreadv` is 17+, for example — both are handled in
`access_method/pg_compat.rs`), while the runtime suites run on 17 and 18.

Two build targets, described in [Two build targets: portable and
Neon](#two-build-targets-portable-and-neon): **portable** (vanilla PostgreSQL
14–18) and **Neon** (`--features pgNN,neon`, Neon's PostgreSQL fork).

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

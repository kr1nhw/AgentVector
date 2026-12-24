# AgentVec Parallel Scan/Build & Neon Storage Fetch Optimization Plan

> **Provenance.** This document is a development record carried over from the
> `agentvec` work in [pgvectorscale](https://github.com/timescale/pgvectorscale),
> where the access method was originally built. Source paths of the form
> `pgvectorscale/src/...` now live under `agentvec/src/...` here, and
> `CREATE EXTENSION vectorscale` is now `CREATE EXTENSION agentvec`. Branch
> names, commit SHAs and benchmark hosts refer to that development history.


Status: **Engineering Plan & Benchmark Specification** (2026-12-23)
Scope: `pgvectorscale` (`agentvec` / `ivf`) + Lakebase Neon (`pgxn/neon` compute & `pageserver`)

---

## 1. Problem Statement & Measured Bottlenecks

Measurements across two Lakebase Neon-on-k3s deployments isolate why `agentvec` query latency and throughput hit a wall when storage is disaggregated from compute:

1. **Data-Movement Dominance on Cohere 768-d (`docs/agentvec-scan-optimization-plan.md`, `0.25c1g`, `ivf_probes = 32`, `LIMIT 100`)**:
   - `perf record -e LLC-load-misses` attributes **75–77% of all LLC misses** to memory copies rather than SIMD distance math (`3.4–3.5%`):
     - `__memmove_avx_unaligned_erms`: **42.6%** (10k) / **27.7%** (100k) — dominated by per-query `IvfCentroidPage::load` deserialization (`316 * 768 * 4 B ≈ 970 KB` + `Vec<Vec<f32>>` allocations) and the 3 KB per-candidate heap vector copy in `HeapVectorReader::fetch_into` for Cosine (`<=>`).
     - `copy_user_enhanced_fast_string`: **29.3%** (10k) / **47.2%** (100k) — kernel-to-userspace 8 KB page copies out of Neon's Local File Cache (LFC) and `libpq` `pagestream_v3` socket buffers.
2. **Serialized Network Round-Trips on Cold Rerank (`RESULTS-1B-NEON-K8S.md`, 1B BIGANN, 578 GB heap)**:
   - Plain PostgreSQL p50 is **522 ms** (`3.4 QPS`); Neon-on-k3s p50 is **33,373 ms** (`0.052 QPS`, **64x slower**) because commit `8b55c72` compiled out `HeapVectorReader::prefetch` under `--features neon` after `PrefetchBuffer` triggered a background-writer `PANIC: [NEON_SMGR] Page ... is evicted with zero LSN`.
   - Without lookahead prefetch, every L0 (`shared_buffers`, 10.5% hit) and L1 (LFC, 31.3% hit) miss pays a synchronous ~3–5 ms compute-to-pageserver TCP round-trip, and `HeapVectorReader::fetch_with` calls `ExecClearTuple` + `index_fetch_reset` after **every single TID**—unpinning and re-locking the same heap block when multiple candidates share a page.
3. **Single-Core Saturation & Build Throughput (`docs/agentvec-cohere-matrix-2026-12.md`)**:
   - On 1M Cohere 768-d (`ivf_lists = 1000`, `ivf_probes = 64`, recall@100 = `0.9835`), each query consumes **26–28 ms of CPU**. A `1cu` pod (`cfs_quota_us = 100000`) throttles on 97% of periods at 8 clients (`p50 = 200.4 ms`), while throughput saturates at `4cu` (`255 QPS` @ `4cu` vs `246 QPS` @ `8cu`) because LFC/Pageserver I/O and lock contention take over.
   - Bulk `CREATE INDEX ... USING agentvec` (`ivf::build::build_embedded_region`) runs two single-backend `IndexBuildHeapScan` passes (~0.71 cores utilized on a `4cu` pod, `540.6 s` for 1M rows).
   - Inspecting `bms-a9af` (`119.3.235.35`) further revealed why earlier `10M` attempts (`sh-10m`, `cohere10m-768`) failed: `database_instances.storage_limit_gb` defaulted to `10` GB (while `10M * 768 * 4 B` is `30.7 GB` raw + ~`35 GB` heap), and loading through the connection proxy (`:4432`) hit a TCP idle/session drop after `1h23m` (`fill-10m-v2.log`), whereas commit `4cfd3a0` (`AV-27a`) already bounded Pass-2 IVF build memory to `0.5 * maintenance_work_mem` so `8cu` (`16 GiB`) pods no longer OOM during `CREATE INDEX`.

---

## 2. `agentvec` (`pgvectorscale`) Implementation Plan

### 2.1 Phase 1: Fused Zero-Copy Unnormalized Cosine Kernel

- **Files**:
  - `agentvec/src/access_method/distance/mod.rs`
  - `agentvec/src/access_method/distance/distance_x86.rs`
  - `agentvec/src/access_method/distance/distance_aarch64.rs`
  - `agentvec/src/access_method/agentvec/scan.rs`
- **Mechanism**:
  - `state.query` is already unit-normalized once in `build_initial_state` (`agentvec/scan.rs:248`).
  - Today, `rerank_batch` (`agentvec/scan.rs:549–554`) branches on `DistanceType::Cosine` to call `reader.fetch_into(tid_data, &mut state.vector)` so `preprocess_cosine(&mut out)` can normalize a 3 KB heap copy before calling `distance_cosine`.
  - Add `distance_cosine_unit_query(q_unit: &[f32], v_raw: &[f32]) -> f32` backed by a 4-way unrolled SIMD macro `cosine_unit_query_simd_body!(q_unit, v_raw)` (32 `f32`/iter on AVX2+FMA, 16 `f32`/iter on aarch64 NEON) that accumulates `dot = <q_unit, v_raw>` and `norm_sq = ||v_raw||^2` in **one streaming L1 pass** directly over the pinned PostgreSQL heap page slice:
    - Guard zero vectors and near-unit norms identically to `preprocess_cosine_get_norm` (`norm_sq < f32::EPSILON` or `|norm_sq - 1.0| <= f32::EPSILON * dim`) so edge-case semantics match bit-for-bit.
  - Route `DistanceType::Cosine` through zero-copy slice evaluation alongside `L2` and `InnerProduct`, eliminating `state.vector` scratch copies during scan rerank.

### 2.2 Phase 2: PG 17/18 `ReadStream` + Single-Pin Page-Coalesced Reranker

- **Files**:
  - `agentvec/src/util/ports.rs`
  - `agentvec/src/access_method/agentvec/insert.rs` (`HeapVectorReader`)
  - `agentvec/src/access_method/agentvec/scan.rs` (`ScanCursor`, `rerank_batch`)
- **Design**:
  1. **FFI Bindings (`util/ports.rs`)**: Bind PostgreSQL 17/18 `read_stream_begin_relation`, `read_stream_next_buffer`, `read_stream_reset`, `read_stream_end`, and `READ_STREAM_FULL` (`0x04`) behind `#[cfg(any(feature = "pg17", feature = "pg18"))]`, with a `ReadBufferExtended` single-pin loop fallback for PG 15/16.
  2. **Bypassing `ReadStream` 5-RTT Slow-Start (`READ_STREAM_FULL`)**:
     - In Neon's PG 17.5 fork (`vendor/postgres-v17/src/backend/storage/aio/read_stream.c:439, 542`), default streams start at `distance = 1` with `suppress_advice = true` on block 0, requiring **5 sequential waits** (`1 -> 2 -> 4 -> 8 -> 16 -> 32`) to open the prefetch window.
     - Passing `READ_STREAM_FULL` initializes `stream->distance = Min(max_pinned_buffers, io_combine_limit)` (`16` or `32` blocks) immediately, issuing `smgrprefetch` -> `neon_prefetch` on blocks `1 .. distance - 1` before waiting on block 0.
  3. **Block Coalescing + Issue-Time Lower-Bound Pruning**:
     - Pop a bounded window (`RERANK_WINDOW_CANDIDATES = 48`, `RERANK_MAX_UNIQUE_PAGES = 32`) from `ScanCursor`, grouping candidates by `BlockNumber` into `CoalescedHeapPage { block_number, min_lb, items: SmallVec<[PageCandidate; 4]> }`, sorted ascending by `(min_lb, block_number)`.
     - Maintain `certified_kth_ub: Cell<f32>` tracking the k-th smallest *exact* distance certified so far. Inside `ReadStreamBlockNumberCB`, check `if page.min_lb > certified_kth_ub.get()` **at prefetch issue time** and return `InvalidBlockNumber` immediately when remaining pages are provably pruned.
  4. **Single Buffer Pin + Single `BUFFER_LOCK_SHARE` Pass per Heap Block**:
     - For each pinned `Buffer` returned by `read_stream_next_buffer`:
       1. Acquire `LockBuffer(buf, BUFFER_LOCK_SHARE)` **once**.
       2. Call `heap_hot_search_buffer(&mut search_tid, self.heap_rel, buf, snapshot, &mut htup, &mut all_dead, true)` for every non-pruned candidate offset on that block, recording `(cand_idx, htup.t_self, htup.t_data, htup.t_len)` into a stack `SmallVec`.
       3. Call `LockBuffer(buf, BUFFER_LOCK_UNLOCK)` **before** `slot_getattr` / `pg_detoast_datum` so external TOAST fetches cannot deadlock on buffer content LWLocks while the buffer pin prevents `VACUUM` cleanup (`LockBufferForCleanup` requires pin count `== 1`).
       4. Evaluate the zero-copy distance closure on each inline `PgVectorInternal` slice and call `ReleaseBuffer(buf)` **once**.
  5. **Scan-Cached `nblocks` (`Cell<BlockNumber>`)**:
     - Cache `RelationGetNumberOfBlocksInFork(heap_rel, MAIN_FORKNUM)` once in `HeapVectorReader::build_scan_reader` (refreshing only if `blkno >= cached_nblocks`) so reranking never triggers `communicator_nblocks` -> `consume_prefetch_responses()` pipeline drains mid-query.

### 2.3 Phase 3: Immutable WARM Centroid Cache & Partial Prefix Selection

- **Files**: `agentvec/src/access_method/ivf/centroid_page.rs`, `agentvec/src/access_method/agentvec/scan.rs`
- **Design**:
  - **Backend-Local Flat Centroid Cache**: Keyed by `(rel_number, segment_id, centroids_ptr, epoch)` storing a single contiguous `Vec<f32>` (`num_lists * dim`) instead of `Vec<Vec<f32>>`. Eliminates ~970 KB of `rkyv` deserialization copies and 316–3,162 heap allocations on **every** query (`50.7%` of LLC misses at `probes = 1`).
  - **Hoisted `RabitqFastScan` Scratch**: Reuse the 12 KB LUT and 3 KB rotation scratch across all probed lists within `AgentVecScanState` (eliminating `13.8%` of CPU cycles at 10k).
  - **Incremental Prefix Selection (`select_nth_unstable_by`)**: Partition only the top `W = max(2 * RERANK_WINDOW_CANDIDATES, 256)` RaBitQ lower-bound estimates in $O(N)$ instead of sorting all 10k–160k gathered estimates upfront (`12.7%` of CPU cycles at 100k).

### 2.4 Phase 4: Intra-Query Parallel Scan & Parallel Streaming Build

Compare against Milvus/Knowhere (`Knowhere ThreadPool` per-segment list task scheduling), VectorChord (`vchordrq` PG dynamic shared memory parallel scan + parallel `ambuild`), and `pgvector 0.8`:

1. **Intra-Query Parallel Index Scan (`IndexAmRoutine` `amestimateparallelscan` / `aminitparallelscan` / `amparallelrescan`)**:
   - **When beneficial**: Only for large datasets (`>= 1M` rows, `ivf_probes >= 64`) on multi-vCPU pods (`>= 4cu`) at low client concurrency (`C <= 2`). At high concurrency (`C >= cores`) or on `<= 1cu` pods, PostgreSQL parallel worker startup + CFS quota contention lowers total QPS.
   - **Shared State Layout (DSM)**:
     - Leader computes centroid distances once, writes the selected `probe_list_ids[0..ivf_probes]` into DSM alongside an atomic cursor `next_probe_idx: AtomicU32` and a shared `k`-th upper bound `shared_kth_ub_bits: AtomicU32` (IEEE-754 `u32` bits for non-negative distances via `fetch_min`).
     - Workers atomically claim `1..2` IVF lists at a time, scan RaBitQ SoA blocks via their own `ReadStream` (`READ_STREAM_FULL`), perform local page-coalesced reranking against `shared_kth_ub_bits`, and emit certified `(distance, tid)` pairs through PostgreSQL's `GatherMerge` tuple queues.
2. **Parallel Two-Pass Streaming Build (`ivf/build.rs` + `neon_build.rs`)**:
   - Leverage `table_beginscan_parallel` (`ParallelTableScanDesc`) across `max_parallel_maintenance_workers`:
     - **Pass 1**: Parallel heap scan with per-worker reservoir samplers merged into the global k-means sample; run multi-threaded Rayon Lloyd iterations over the flat `num_lists * dim` matrix (using GEMM / norms trick $\|x - c\|^2 = \|x\|^2 + \|c\|^2 - 2\langle x, c\rangle$ when `num_lists >= 512`, cutting `10M * 2047` centroid assignment CPU by ~6–8x).
     - **Pass 2**: Workers pull parallel heap blocks, quantize RaBitQ residuals in parallel, and flush sealed 32-row SoA segments into the index relation under relation-extension lock (`LockRelationForExtension`), wrapped inside `neon_build::with_unlogged_build` (`smgr_start_unlogged_build` -> `smgr_finish_unlogged_build_phase_1` -> WAL range logging) so zero pages are ever evicted with zero LSN.
   - **Mandatory Neon CI Verification Gate**: Run `SET neon_test_evict = on;` (`vendor/postgres-v17/src/backend/storage/buffer/bufmgr.c:131, 1698`) during `ambuild`, `aminsert`, consolidation, and `ReadStream` reranking to force immediate flush+invalidation on every `ReleaseBuffer`.

---

## 3. Neon Storage Fetch Audit & Tuning Plan (`/Users/kangrui/Documents/GitHub/neon`)

### 3.1 Six Root Causes Identified in Neon Compute & Pageserver Code

| # | Component & File:Line | Mechanism | Impact on `agentvec` |
|---|---|---|---|
| **1** | `pgxn/neon/libpagestore.c:77,945` `pgxn/neon/communicator.c:364,918` | `prefetch_register_bufferv` calls `PQflush()` **only** when `ring_unused - ring_flush >= neon.flush_output_after` (default `8`), and `communicator_prefetch_pump_state()` only polls up to `ring_flush`. | Whenever a rerank window has `1..7` LFC misses (or on the trailing `N % 8` misses of any batch), requests sit **unflushed in userspace `PGconn->outBuffer`** until `neon_readv` blocks synchronously. |
| **2** | `vendor/postgres-v17/.../read_stream.c:383` vs `pgxn/neon/libpagestore.c:76,965` & `communicator.c:855` | `ReadStream` sets `max_pinned_buffers = Max(effective_io_concurrency * 4, io_combine_limit)` (`256` at `eic = 64`), whereas `neon.readahead_buffer_size` defaults to `128`. | At full ramp, prefetch #129 wraps the 128-slot FIFO ring, blocks waiting on slot 0, and **discards the fetched 8 KB page** (`getpage_prefetch_discards_total++`) when `neon.store_prefetch_result_in_lfc = off`. |
| **3** | `libs/pageserver_api/src/config.rs:322,331` vs `pageserver/src/config.rs:786` & `page_service.rs:834` | `PageServiceProtocolPipelinedBatchingStrategy` has `#[default] UniformLsn`. Any `pageserver.toml` specifying `[page_service_pipelining]` without `batching = "scattered-lsn"` falls back to `UniformLsn`. Also `execution` defaults to `"concurrent-futures"` (`tokio::join!` on 1 task). | Live WAL advancing `last_record_lsn` breaks vectored batches (`NonUniformLsn`), and wire parsing shares a single core with layer traversal instead of running on its own spawned Tokio task (`execution = "tasks"`). |
| **4** | `pgxn/neon/file_cache.c:79,1170,1255` | `lfc_readv_select` acquires the single global `lfc_lock` in **`LW_EXCLUSIVE` mode twice per 1 MB chunk** (before and after `preadv`) to relink `lfc_ctl->lru`. | Serializes concurrent vector backends (`C >= 4`) and parallel scan workers even on 100% LFC cache hits. |
| **5** | `pgxn/neon/communicator.c:949` | Non-`GetPage` requests (`communicator_nblocks`, `communicator_exists`) invoke `consume_prefetch_responses()`. | Any uncached `smgrnblocks` call synchronously drains the entire prefetch socket pipeline. |
| **6** | `libs/pageserver_api/src/config.rs:495,520` | `DEFAULT_PAGE_CACHE_SIZE = 8192` (`64 MB`) and `DEFAULT_MAX_GET_VECTORED_KEYS = 32`; uncompacted delta layers required **7.5 layer visits per L2 miss** on 1B BIGANN. | Small vectored batch ceiling and 7.5x read amplification on cold heap pages. |

### 3.2 Recommended Zero-Code Configuration Profile

#### Compute (`postgresql.conf` or session `SET` on PG 17 Neon Compute)

```ini
# Prevent unflushed tail stalls on small/partial rerank prefetch bursts
neon.flush_output_after = 1

# Size FIFO prefetch ring >= 4 * effective_io_concurrency so ReadStream never discards slots
effective_io_concurrency = 32
neon.readahead_buffer_size = 256

# Match Neon PG_IOV_MAX (32 blocks = 256 KiB) for full vectored smgrreadv & READ_STREAM_FULL burst
io_combine_limit = '256kB'

# Persist prefetched pages into LFC immediately upon arrival (enable at low-to-moderate concurrency)
neon.store_prefetch_result_in_lfc = on
```

#### Storage (`pageserver.toml`)

```toml
# 4 GiB - 16 GiB in 8 KiB blocks (keep internal layer B-tree index blocks hot)
page_cache_size = 524288
max_get_vectored_keys = 64
virtual_file_io_engine = "tokio-epoll-uring"

[page_service_pipelining]
mode = "pipelined"
max_batch_size = 64
execution = "tasks"
batching = "scattered-lsn"

[get_vectored_concurrent_io]
mode = "sidecar-task"

[tenant_config]
image_creation_threshold = 2
```

### 3.3 Targeted Engine Patches for Lakebase Neon Fork

1. **4-Line Tail-Flush Fix in `communicator_prefetch_pump_state()` (`pgxn/neon/communicator.c:364`)**:
   Flush pending slots (`if (MyPState->ring_unused > MyPState->ring_flush) { prefetch_flush_requests(); MyPState->ring_flush = MyPState->ring_unused; }`) at the top of `communicator_prefetch_pump_state()`. Because `neon_prefetch` calls `communicator_prefetch_pump_state()` once after registering all `iterblocks` in a burst (`pagestore_smgr.c:1178`), this preserves multi-request TCP coalescing while guaranteeing zero unflushed tail requests.
2. **Clock-Sweep + 64-Way Partitioned `lfc_lock` (`pgxn/neon/file_cache.c`)**:
   Replace global `dlist_head lru` relinking during reads with atomic `usage_count` clock-sweep and 64 hash-partitioned LWLocks so `lfc_readv_select` and `lfc_cache_containsv` run under shared/lock-free paths.
3. **Multi-Block Scattered `GetPageRequest` / gRPC Transport (`pageserver/src/page_service.rs:1416`, `pgxn/neon/libpagestore.c`)**:
   Batch up to 32 non-contiguous block numbers belonging to the same 16 MB shard stripe (`neon.stripe_size = 2048` blocks) into a single wire request (already supported by `GrpcPageServiceHandler`'s `block_numbers: Vec<u32>`).

---

## 4. Cohere 768-d Microbenchmark Protocol on Lakebase k3s

Benchmark harness: `.design/neon/bench/cohere_k3s_microbench.py` and `.design/neon/bench/run_cohere_k3s_microbench.sh`.

### 4.1 Target Cells

1. **Cell A — `100k` Cohere 768-d on `1cu` (`1 vCPU / 2 GiB RAM`, `shared_buffers = 64 MB`, `LFC = 1 GiB`)**:
   - Dataset: first `100,000` vectors of `/data/datasets/cohere_large_10m/fbin/base_head.bin` (`~302 MB` heap) + `queries.fbin` (`LIMIT 100`).
   - Index: `USING agentvec` with `ivf_lists = 316`, evaluated at gate probes `ivf_probes = 32` (`recall@100 >= 0.957`).
   - Matrix:
     - Distance operators: squared L2 (`<->`, zero-copy baseline) vs Cosine (`<=>`, quantifying 3 KB copy cost vs zero-copy kernel).
     - Cache regimes: **Cold** (fresh pod resize/restart) vs **Warm** (after 15 warmup queries).
     - Neon Fetch GUC A/B: **Default GUCs** (`flush_output_after = 8`, `readahead_buffer_size = 128`, `io_combine_limit = 128kB`) vs **Tuned Fetch GUCs** (`flush_output_after = 1`, `readahead_buffer_size = 256`, `effective_io_concurrency = 32`, `io_combine_limit = 256kB`).
     - Concurrency: `clients in {1, 4}` with `pg_statio`, `neon_get_lfc_stats()`, and cgroup v1 CPU/throttle attribution.
2. **Cell B — `10M` Total Cohere 768-d on `8cu` or Higher (`>= 8 vCPU / >= 16 GiB RAM`)**:
   - Dataset: all `10,000,000` vectors (`30.7 GB` raw float32) from `/data/datasets/cohere_large_10m/fbin/base.fbin` + `queries.fbin` (`LIMIT 100`).
   - Supports two deployment topologies matching k3s cluster constraints:
     - **`single` (`1 x 10M` DB on `8cu`, or `16cu` once added to `ComputeSize.java`)**: raises `storage_limit_gb` in `metadata-db` from `10` to `120` GB, streams resumable `25,000`-row binary `COPY` chunks directly to the compute pod (`:55433`) to avoid proxy idle timeouts, builds `ivf_lists = 2047` (`MAX_IVF_LISTS`, 11-bit router limit) under `AV-27a` bounded Pass-2 memory (`maintenance_work_mem = '4GB'`), and measures `ivf_probes in {32, 64, 96}` across `clients in {1, 4, 8}` with Default vs Tuned Neon Fetch GUCs.
     - **`sharded` (`10 x 1M` shards totaling `10M` vectors across `10 x 1cu = 10 CU` or `5 x 2cu = 10 CU` aggregate compute)**: parallel shard load/build and scatter-gather top-100 merge when testing multi-shard/multi-pod Neon scaling.

---

## 5. Measured Baseline Results (`bms-a9af`) & Implemented Optimizations

### 5.1 Pre-Patch Baseline Measurements on `bms-a9af` (2026-12-23)

1. **`100k` Cohere 768-d on `1cu` (`.design/neon/bench/cohere-microbench-100k-results.json`, `ivf_lists = 316`, `ivf_probes = 32`, `shared_buffers = 512MB`, `LFC = 1GB`)**:
   - **L2 (`<->`, `recall@100 = 0.9565`)**:
     - `cold_baseline_gucs` (`c=1`): `p50 = 41.34 ms`, `p95 = 115.22 ms`, `QPS = 18.75`, `lfc_hit = 51.6%` (`277.2` misses/q).
     - `warm_baseline_gucs` (`c=1`): `p50 = 3.96 ms`, `p95 = 4.29 ms`, `QPS = 49.48` -> **`warm_tuned_fetch_gucs` (`c=1`): `p50 = 3.95 ms`, `QPS = 141.16` (2.85x QPS, `100.0%` LFC hit)**.
     - `c=4` warm: `167.45 -> 174.74 QPS`, saturated on single-vCPU quota (`cfs_throttled = 77.8–87.5%`).
   - **Cosine (`<=>`, `recall@100 = 0.9905`, `build_s = 139.24 s`)**:
     - `warm_baseline_gucs` (`c=1`): `p50 = 6.88 ms`, `QPS = 34.54` -> **`warm_tuned_fetch_gucs` (`c=1`): `p50 = 6.19 ms`, `QPS = 94.87` (2.75x QPS)**, paying **+50.1% more CPU/query** than L2 due to 3 KB per-candidate vector copy + normalization.
2. **`10M` Cohere 768-d on `8cu` (`.design/neon/bench/cohere-microbench-10m-results.json`, `shared_buffers = 4GB`, `LFC = 8GB`, `ivf_lists = 2047` requested, `build_s = 2,969.09 s` / `1,440.98 MiB`)**:
   - **`probes = 32` (`c=1`, `recall@100 = 0.958`, cold-to-warm LFC transition)**: `baseline_gucs` `p50 = 314.52 ms`, `p95 = 2,827.01 ms`, `QPS = 0.73` (`8,070.6` LFC misses/q) -> **`tuned_fetch_gucs` `p50 = 83.28 ms` (3.78x faster), `p95 = 99.64 ms` (28.4x faster), `QPS = 6.28` (8.60x QPS)**.
   - **`probes = 64` (`recall@100 = 0.985`, 100% L0 `shared_buffers` hit)**:
     - `c=1`: `221.79 -> 181.74 ms` (`2.71 -> 3.45 QPS`, pure CPU bound at ~`195 ms` CPU/query).
     - `c=4`: `205.54 -> 200.53 ms` (`12.25 -> 12.90 QPS`).
     - `c=8`: `208.09 -> 211.07 ms` (`24.18 -> 24.21 QPS`, `5.9%` CFS throttle).

### 5.2 Implemented Code Optimizations (Phases 1–4b + Neon `communicator.c`)

1. **Neon Compute Prefetch Tail-Flush (`neon/pgxn/neon/communicator.c`)**:
   - Added tail-flush in `communicator_prefetch_pump_state()` whenever `ring_unused > ring_flush` and unconditional pending-slot flush in `prefetch_wait_for()`, eliminating unflushed `PGconn->outBuffer` deadlocks/stalls on partial rerank batches even under default `neon.flush_output_after`.
2. **Phase 1 — Fused Zero-Copy Unnormalized Cosine SIMD (`distance/{mod.rs,distance_x86.rs,distance_aarch64.rs}`)**:
   - Implemented `distance_cosine_unit_query(q_unit, v_raw)` (AVX2+FMA and aarch64 NEON) computing `<q_unit, v_raw>` and `||v_raw||^2` in one streaming pass over the pinned heap tuple slice with zero 3 KB copy.
3. **Phase 2 — PG 17/18 `ReadStream` (`READ_STREAM_FULL`) & Single-Pin Coalesced Rerank (`util/ports.rs`, `agentvec/insert.rs`, `agentvec/options.rs`)**:
   - Re-enabled heap prefetching under `--features neon` via `read_stream_begin_relation(..., READ_STREAM_FULL)`, single buffer pin + single `BUFFER_LOCK_SHARE` HOT walk per distinct heap block (`eval_pinned_page`), scan-cached `nblocks`, and runtime GUCs `agentvec.rerank_read_stream`, `agentvec.rerank_batch_size` (`0` = adaptive `64 -> 128 -> 256`), and `agentvec.rerank_prune_slack`.
4. **Phase 3 — `OWNED_IVF_CACHE`, Multi-Span `ReadStream` SoA Scan, Zero-Alloc RaBitQ Scratch & Prefix `ScanCursor` (`quantization/{rabitq.rs,rabitq_fastscan.rs}`, `ivf/{simd.rs,entry.rs,scan.rs}`, `agentvec/scan.rs`)**:
   - Cached immutable `Owned` `IvfRaBitQ` segment metadata (`flat_centroids`, pre-expanded `RabitqQuantizer` sign masks, `live_lists`, and boxed `IvfSegment` spans) in `OWNED_IVF_CACHE` and short-circuited `router::route` when searchable owned IVF segments `<= router_top_m`.
   - Upgraded `IvfEntryReader` to keep SoA index blocks resident in `shared_buffers` when `nblocks <= NBuffers / 2` (eliminating `BAS_BULKREAD` ring eviction, `lfc_lock` contention, and extra 8 KB copies on 10M/8CU where the 1.44 GiB index fits inside 4 GiB `shared_buffers`) and stream all probed lists through a single multi-span `ReadStream` (`READ_STREAM_FULL`).
   - Fused radix-4 first two butterfly stages in `fwht_inplace`, added `RabitqScanScratch` (`Cow<'a, [u8]>` LUT reuse with zero per-list allocations), replaced per-candidate `BinaryHeap` sifting during gathering with linear `select_nth_unstable` compaction + live FastScan `worst` bound tightening, and replaced `ScanCursor`'s full `BinaryHeap` with incremental prefix partitioning (`256 -> 512 -> 1024 -> 4096`).
5. **Phase 4a & 4b — Silent `ivf_lists` Truncation Fix, Cgroup-Aware Rayon K-Means/Pass-2 & `quantize_residual_ivf` (`ivf/{centroid.rs,build.rs}`, `agentvec/consolidate.rs`)**:
   - Fixed `seed_rows(k, dim)` floor (`MIN_SEED_ROWS.max(2 * k)`) so `ivf_lists = 2047` at `768-d` is no longer silently truncated to `1,272` lists (reducing per-list scan volume on 10M by `1.61x`).
   - Added cgroup-aware `build_rayon_threads()` (utilizing all 8 cores on `8cu` despite PG's default `max_parallel_maintenance_workers = 2`, while staying 1-threaded on `1cu`), flattened k-means++/Lloyd's centroids with single-sweep sum accumulation, and added `quantize_residual_ivf` (eliminating 10M unused centroid FWHT rotations during Pass 2).


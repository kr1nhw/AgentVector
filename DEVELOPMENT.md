# Development

## Prerequisites

* PostgreSQL 14–18 with server development headers (`postgresql-server-dev-NN`)
* [pgvector](https://github.com/pgvector/pgvector) 0.7+ in the same PostgreSQL
* Rust (stable) and `cargo-pgrx` at the version pinned in `agentvec/Cargo.toml`
  (`0.16.1`)
* On Debian/Ubuntu: `build-essential pkg-config libssl-dev clang`

## First-time setup

```bash
# 1. Point pgrx at the PostgreSQL you will install into
cargo pgrx init --pg17 $(which pg_config)

# 2. Build and install the extension into that PostgreSQL
cargo pgrx install --no-default-features --features pg17

# 3. Enable it
psql -c 'CREATE EXTENSION vector; CREATE EXTENSION agentvec;'
```

`cargo pgrx install --release` builds the optimized artifact;
`cargo pgrx package` writes the installable files into `target/release/agentvec-pg17/`
without installing them.

## Day-to-day loop

```bash
# fast type-check
cargo build --no-default-features --features pg17

# pure-Rust unit tests (no server; the #[pg_test] wrappers need `cargo pgrx test`)
cargo test --lib --no-default-features --features pg17

# server tests (needs pgrx init; RUST_TEST_THREADS=1)
RUST_TEST_THREADS=1 cargo pgrx test --no-default-features \
    --features "pg_test pg17" -- pg17

# end-to-end acceptance gates
PSQL=$(which psql) PG_CTL=$(which pg_ctl) PG_RUN_AS=$(whoami) \
    bash tests/agentvec_audit_gates.sh
```

## Layout

```text
agentvec/
  src/lib.rs                     extension entry point, _PG_init, build info
  src/access_method/
    mod.rs                       shared internals, opclass validation
    agentvec/                    the access method: directory, router, scan,
                                 insert, consolidate, maintenance, vacuum
    hnswsq/                      mutable graph engine (HOT segments)
    ivf/                         immutable inverted-file engine (WARM / COLD)
    quantization/                RaBitQ quantizer + SIMD fast scan
    distance/                    distance kernels (AVX2 / NEON)
    pg_vector.rs                 pgvector datum layout + validation
  agentvec_derive/               Readable/Writeable page-node derive macros
tests/                           end-to-end SQL gate suite
docs/                            reference and design documents
```

## Style

* `cargo fmt` before committing; `cargo clippy --all-targets -- -D warnings`
  must stay clean.
* Comments explain *why*: an invariant, a PostgreSQL AM contract, or a measured
  failure.  "What" is the code's job.
* An on-disk layout change is a format version bump — readers must reject a
  version they do not know rather than misparse it.

## Platform notes

* **x86-64** requires AVX2 + FMA (checked at `_PG_init`); build with
  `RUSTFLAGS="-C target-feature=+avx2,+fma"` if your environment does not pass
  `-C target-cpu=native`.
* **aarch64** requires NEON (always present).
* **Neon's PostgreSQL fork** changes the fmgr ABI. Configure pgrx against the
  fork's `pg_config` (`cargo pgrx init --pg17 <neon pg_config>`) and build with
  `--features pg17,neon`; `src/lib.rs` asserts the ABI at build time so a
  mismatched artifact cannot be produced silently.

## Older majors

The crate builds for PostgreSQL 14-18, and the API differences that matter live
in one place, `agentvec/src/access_method/pg_compat.rs`:

* `RelFileNumber` / `RelFileLocator` (PostgreSQL 16) vs `RelFileNode` (15 and
  older) — the per-relation file number the caches key on;
* `smgropen()`'s extra `relpersistence` argument and vectored `smgrreadv`
  (both PostgreSQL 17, and Neon's fork);
* `smgrread`'s buffer type (`char *` before 16, `void *` from 16) and
  `BufFileWrite`'s (`void *` before 16, `const void *` from 16);
* `FMGR_ABI_EXTRA` (absent on 14).

When you add a `pg_sys` call, check it exists on the oldest major in the CI
`compat` matrix — `cargo clippy --all-targets --no-default-features --features
"pg_test pg14"` is that check.

## Debugging

```sql
SELECT * FROM agentvec_build_info();        -- what was built, what is running
SELECT * FROM agentvec_index_info('idx');   -- segments, levels, states, counts
SELECT * FROM agentvec_last_scan_stats();   -- estimates / reranked / emitted
SET client_min_messages = debug1;           -- lifecycle transitions
```

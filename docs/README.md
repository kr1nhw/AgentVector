# Documentation

## Reference

* [`agentvec.md`](agentvec.md) — the access method reference: install, DDL,
  every reloption and GUC, the SQL functions, memory bounds, failure modes and
  a tuning run-book. **Start here.**

## Engines

`agentvec` is built from two internal engines, each with its own format
reference:

* [`hnswsq.md`](hnswsq.md) — the mutable graph engine behind HOT segments and its reduced-precision storage layouts (`plain`, `ieeefp16`, `ieeefp8`, `f8`, `sq8`, `sq16`).
* [`ivfrq.md`](ivfrq.md) — the immutable IVF + RaBitQ FastScan engine behind WARM/COLD segments.

## Design

* [`design/agentvec_system_design_and_implementation_plan.md`](design/agentvec_system_design_and_implementation_plan.md) — the segment lifecycle (HOT / WARM / COLD), the directory and meta pages, and the implementation phases.
* [`design/agentvec_vamana_write_path.md`](design/agentvec_vamana_write_path.md) — the v2 write path: incremental router, HOT pool, size-tiered WARM merge, candidate-budgeted routing.
* [`design/agentvec_immutable_segments_vamana_centroids.md`](design/agentvec_immutable_segments_vamana_centroids.md) — immutable segments and centroid routing.
* [`design/agentvec_insert_throughput_and_hot_pool.md`](design/agentvec_insert_throughput_and_hot_pool.md) — insert throughput and the HOT pool.
* [`design/agentvec_phase0_technology_decision_record.md`](design/agentvec_phase0_technology_decision_record.md) — why RaBitQ and why HNSW for HOT.
* [`design/agentvec_phase1_implementation_notes.md`](design/agentvec_phase1_implementation_notes.md) — phase 1 notes.

## Development records

These are the engineering records kept from the development of the access
method.  They are not a specification — they are the measurements, the
mistakes, and what each one taught.

* [`agentvec-issue-audit-2026-12.md`](agentvec-issue-audit-2026-12.md) — the 30 production-readiness findings (`AV-01`..`AV-30`).
* [`agentvec-fix-plan-2026-12.md`](agentvec-fix-plan-2026-12.md) — how each finding was fixed and the gate that proves it.
* [`agentvec-findings-2026-11.md`](agentvec-findings-2026-11.md) — four defects found on the IVF-RaBitQ path.
* [`agentvec-scan-optimization-plan.md`](agentvec-scan-optimization-plan.md) — the scan optimisation plan and its measurement protocol.
* [`agentvec-neon-fetch-and-rerank-plan.md`](agentvec-neon-fetch-and-rerank-plan.md) — data movement on disaggregated storage (Neon) and the plan it motivated.
* [`agentvec-vamana-benchmark.md`](agentvec-vamana-benchmark.md) — the benchmark run book against pgvector.
* [`agentvec-cohere-matrix-2026-12.md`](agentvec-cohere-matrix-2026-12.md) — Cohere 768-d rows × compute-unit matrix on a disaggregated deployment.

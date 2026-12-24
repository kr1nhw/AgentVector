//! Build-time limits and memory budgets shared by every engine.
//!
//! Everything in this file is a *budget*: a bound derived from PostgreSQL's
//! own settings (`maintenance_work_mem`) or from the vector type's limits, so
//! that a build (bulk `CREATE INDEX`, consolidation, router rebuild) can size
//! its in-memory state without ever growing past the memory the DBA granted
//! it.

use pgrx::pg_sys;

/// Maximum number of dimensions supported by pgvector's `vector` type, and so
/// the maximum any `agentvec` index can carry.
pub const MAX_DIMENSION: u32 = 16000;

/// Bytes of `maintenance_work_mem`.
pub fn maintenance_work_mem_bytes() -> usize {
    unsafe { pg_sys::maintenance_work_mem as usize * 1024 }
}

/// Fraction of `maintenance_work_mem` a build may spend on k-means training
/// state (the training-sample buffer, the per-point distance/assignment arrays
/// and the centroid accumulators).  The rest is left for the assignment buffers
/// and for PostgreSQL's own use.
pub const TRAINING_BUDGET_SIZE: f64 = 0.5;

/// Bytes a build may spend on training state; this is what decides whether a
/// training sample is held in memory or streamed through a temp file.
pub fn training_budget_bytes() -> usize {
    (maintenance_work_mem_bytes() as f64 * TRAINING_BUDGET_SIZE) as usize
}

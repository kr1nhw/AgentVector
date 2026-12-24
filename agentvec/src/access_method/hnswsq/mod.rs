//! hnswsq — the mutable graph engine behind `agentvec`'s HOT segments.
//!
//! This engine is not an access method of its own: it is the region-level
//! HNSW implementation that `agentvec` uses for the segment that accepts live
//! inserts, so a freshly committed row is searchable without waiting for
//! consolidation into a WARM/COLD IVF segment.
//!
//! The region API it exposes is:
//!
//! * [`build::build_region`] — build a graph region from an external source;
//! * [`insert::insert_tuple_on_disk`] / [`insert::insert_tuple_on_disk_checked`] —
//!   add one vector to a live region;
//! * [`scan::region_candidates`] — collect candidate TIDs with distance bounds;
//! * [`vacuum::vacuum_region`] — reclaim dead tuples in a region.

pub mod build;
pub mod insert;
pub mod options;
pub mod ptr;
pub mod quantize;
pub mod scan;
pub mod types;
pub mod utils;
pub mod vacuum;

/// hnswsq support function numbers:
///   1 = distance type function (the pgvector opclass convention every engine
///       in this crate follows).
pub const HNSW_DISTANCE_TYPE_PROC: u16 = 1;

//! IVF (Inverted File) — the immutable engine behind `agentvec`'s WARM and
//! COLD segments.
//!
//! This engine is not an access method of its own: `agentvec`'s consolidation
//! (and WARM compaction) writes each merged segment as a self-contained IVF
//! region with RaBitQ-quantized entries, and scans probe the closest lists
//! under a calibrated lower bound before reranking against the heap.
//!
//! The region API it exposes is:
//!
//! * [`build::build_embedded_region`] — train centroids and write an IVF region;
//! * [`scan::for_each_candidate`] / [`scan::for_each_cached_ivf_candidate`] —
//!   probe `ivf_probes` lists and yield candidates with distance bounds;
//! * [`centroid_page::IvfCentroidPage`] — cached, immutable centroid pages;
//! * [`sample::VectorSource`] — the bounded reservoir the centroid training
//!   reads from.

pub mod build;
pub mod centroid;
pub mod centroid_page;
pub mod entry;
pub mod insert;
pub mod list_directory;
pub mod meta_page;
pub mod options;
pub mod sample;
pub mod scan;
pub mod segment;
pub mod simd;
pub mod vacuum;

/// IVF support function numbers.
/// Matches pgvector's IVF support function layout:
///   1 = distance function
///   2 = K-means distance (optional)
///   3 = ... (reserved)
///   4 = ... (reserved)
///   5 = ... (reserved)
pub const IVF_DISTANCE_PROC: u16 = 1;

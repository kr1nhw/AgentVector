//! AgentVec index scan.
//!
//! Scan state is built once, on the first `amgettuple()` call, and is
//! immutable afterwards — the design's lock-avoidance rule (§19): the
//! activated segment list and the candidates derived from it never consult
//! live mutable state again during execution.

use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashSet};
use std::sync::Arc;

use pgrx::*;

use crate::access_method::agentvec::directory::{
    AgentVecSegmentHeader, SegmentAlgorithm, SegmentOwnership,
};
use crate::access_method::agentvec::flat;
use crate::access_method::agentvec::meta_page::{advisory_keys, AgentVecMetaPage};
use crate::access_method::agentvec::options::{
    TSVAgentVecOptions, BOUND_SIGMA, CENTROID_CACHE_MB, MAX_SCAN_CANDIDATES, RERANK_BATCH_SIZE,
    RERANK_PRUNE_SLACK,
};
use crate::access_method::agentvec::router;
use crate::access_method::distance::{
    distance_cosine_unit_query, preprocess_cosine, DistanceType,
};
use crate::access_method::hnswsq::options::{HNSW_EF_SEARCH, HNSW_SQ8_DISTANCE};
use crate::access_method::hnswsq::quantize::HnswPrecision;
use crate::access_method::hnswsq::types::Element;
use crate::access_method::hnswsq::utils;
use crate::access_method::ivf::centroid_page::IvfCentroidPage;
use crate::access_method::ivf::list_directory::IvfListDirectory;
use crate::access_method::ivf::meta_page::IvfMetaPage;
use crate::access_method::ivf::segment::{IvfListHeader, IvfSegment, IvfSegmentList};
use crate::access_method::ivf::simd::{
    find_probe_lists, find_probe_lists_flat_into, DistanceIndex,
};
use crate::access_method::pg_vector::{validate_vector_slice, PgVectorInternal};
use crate::access_method::quantization::rabitq::{RabitqQuantizer, RabitqScanScratch};
use crate::util::buffer::AdvisoryLockGuard;
use crate::util::ports::{is_mvcc_snapshot, pgstat_count_index_scan};
use crate::util::ItemPointer;

/// Hard upper bound on distinct cached segment entries in the backend cache.
const MAX_CENTROID_CACHE_ENTRIES: usize = 256;

/// Cache key for `External` IVF segments: `(index_oid, rel_file_number, segment_id, centroid_pointer)`
/// so `REINDEX`/`TRUNCATE` (`rel_file_number` change) and block reclamation
/// (`segment_id` monotonic) can never collide (`AV-28c`).
type CentroidCacheKey = (
    pg_sys::Oid,
    crate::access_method::pg_compat::RelFileNumber,
    u64,
    ItemPointer,
);

struct CentroidCacheState {
    entries: Vec<(CentroidCacheKey, Arc<IvfCentroidPage>, usize)>,
    total_bytes: usize,
}

impl CentroidCacheState {
    const fn new() -> Self {
        Self {
            entries: Vec::new(),
            total_bytes: 0,
        }
    }
}

/// Cache key for immutable `Owned` `IvfRaBitQ` segments:
/// `(index_oid, rel_file_number, segment_id, code_root_block)`.
type OwnedIvfCacheKey = (
    pg_sys::Oid,
    crate::access_method::pg_compat::RelFileNumber,
    u64,
    pg_sys::BlockNumber,
);

/// Pre-parsed metadata for an immutable `Owned` `IvfRaBitQ` segment.
///
/// `Owned` `IvfRaBitQ` segments never mutate in place once published
/// (`aminsert` writes only to `Flat`/`Hnsw` HOT segments; `VACUUM` updates only
/// `AgentVecSegmentHeader.dead_entries`; compaction publishes a new
/// `segment_id`). Caching the flattened `num_lists * dim` centroid matrix,
/// pre-expanded `RabitqQuantizer` sign mask, list occupancy vector, and per-list
/// sealed `IvfSegment` spans eliminates per-query `IvfMetaPage`,
/// `IvfListDirectory`, and `IvfListHeader`/`IvfSegmentList` deserialization and
/// buffer pins.
struct CachedOwnedIvfSegment {
    dim: usize,
    num_bits: u8,
    distance_type: DistanceType,
    quantizer: RabitqQuantizer,
    flat_centroids: Vec<f32>,
    live_lists: Vec<bool>,
    list_segments: Vec<Box<[IvfSegment]>>,
}

impl CachedOwnedIvfSegment {
    unsafe fn load(index: &PgRelation, base: pg_sys::BlockNumber) -> Option<Self> {
        let ivf_meta = IvfMetaPage::fetch(index, base);
        let centroid_pointer = ivf_meta.get_centroids_pointer()?;
        let list_directory_pointer = ivf_meta.get_list_directory_pointer()?;
        let centroid_page = IvfCentroidPage::load(index, centroid_pointer);
        if centroid_page.centroids.is_empty() {
            return None;
        }
        let dim = ivf_meta.get_num_dimensions() as usize;
        if dim == 0 {
            return None;
        }
        let num_lists = centroid_page.centroids.len();
        let num_bits = ivf_meta.get_bq_num_bits_per_dimension();
        let rotation_seed = ivf_meta.get_rotation_seed();
        let distance_type = ivf_meta.get_distance_type();
        let quantizer = RabitqQuantizer::new(num_bits, rotation_seed, dim);

        let mut flat_centroids = Vec::with_capacity(num_lists.saturating_mul(dim));
        for c in &centroid_page.centroids {
            if c.len() != dim {
                crate::util::corrupt_data(format!(
                    "agentvec: IVF centroid dim {} != meta dim {dim}",
                    c.len()
                ));
            }
            flat_centroids.extend_from_slice(c);
        }

        let list_directory = IvfListDirectory::load_at(index, list_directory_pointer);
        let mut live_lists = Vec::with_capacity(num_lists);
        let mut list_segments: Vec<Box<[IvfSegment]>> = Vec::with_capacity(num_lists);

        for list_id in 0..num_lists {
            if let Some(list_meta) = list_directory.get_list(list_id as u16) {
                if list_meta.num_tuples > 0 && list_meta.header.is_valid() {
                    let header = IvfListHeader::load(index, list_meta.header);
                    if header.segment_list.is_valid() {
                        let seg_list = IvfSegmentList::load(index, header.segment_list);
                        let segs = seg_list.segments.into_boxed_slice();
                        let is_live = segs.iter().any(|s| s.num_blocks > 0);
                        live_lists.push(is_live);
                        list_segments.push(segs);
                        continue;
                    }
                }
            }
            live_lists.push(false);
            list_segments.push(Box::new([]));
        }

        Some(Self {
            dim,
            num_bits,
            distance_type,
            quantizer,
            flat_centroids,
            live_lists,
            list_segments,
        })
    }

    fn heap_bytes(&self) -> usize {
        let seg_payload_bytes: usize = self
            .list_segments
            .iter()
            .map(|s| s.len() * std::mem::size_of::<IvfSegment>())
            .sum();
        std::mem::size_of::<Self>()
            .saturating_add(self.flat_centroids.capacity() * std::mem::size_of::<f32>())
            .saturating_add(self.live_lists.capacity() * std::mem::size_of::<bool>())
            .saturating_add(
                self.list_segments.capacity() * std::mem::size_of::<Box<[IvfSegment]>>(),
            )
            .saturating_add(seg_payload_bytes)
            .saturating_add(self.quantizer.dim() / 8)
    }
}

struct OwnedIvfCacheState {
    entries: Vec<(OwnedIvfCacheKey, Arc<CachedOwnedIvfSegment>, usize)>,
    total_bytes: usize,
}

impl OwnedIvfCacheState {
    const fn new() -> Self {
        Self {
            entries: Vec::new(),
            total_bytes: 0,
        }
    }
}

thread_local! {
    /// Backend-local byte-bounded LRU cache of immutable `IvfCentroidPage`s
    /// for `External` IVF segments (`AV-28c`).
    static CENTROID_CACHE: std::cell::RefCell<CentroidCacheState> =
        const { std::cell::RefCell::new(CentroidCacheState::new()) };

    /// Backend-local byte-bounded LRU cache of immutable `Owned` `IvfRaBitQ`
    /// segment metadata (flat centroids, quantizer, occupancy, and SoA spans).
    static OWNED_IVF_CACHE: std::cell::RefCell<OwnedIvfCacheState> =
        const { std::cell::RefCell::new(OwnedIvfCacheState::new()) };
}

unsafe fn load_owned_ivf_cached(
    index: &PgRelation,
    segment_id: u64,
    base: pg_sys::BlockNumber,
) -> Option<Arc<CachedOwnedIvfSegment>> {
    let rel_number = crate::access_method::pg_compat::rel_file_number(index.as_ptr());
    let key: OwnedIvfCacheKey = (index.oid(), rel_number, segment_id, base);
    let max_bytes = (CENTROID_CACHE_MB.get().max(1) as usize).saturating_mul(1024 * 1024);

    if let Some(hit) = OWNED_IVF_CACHE.with(|cell| {
        let mut state = cell.borrow_mut();
        while state.total_bytes > max_bytes && !state.entries.is_empty() {
            let removed = state.entries.remove(0);
            state.total_bytes = state.total_bytes.saturating_sub(removed.2);
        }
        if let Some(pos) = state.entries.iter().position(|(k, _, _)| *k == key) {
            let entry = state.entries.remove(pos);
            let arc = Arc::clone(&entry.1);
            state.entries.push(entry);
            Some(arc)
        } else {
            None
        }
    }) {
        return Some(hit);
    }

    let loaded = Arc::new(CachedOwnedIvfSegment::load(index, base)?);
    let entry_bytes = loaded.heap_bytes();
    if entry_bytes <= max_bytes {
        OWNED_IVF_CACHE.with(|cell| {
            let mut state = cell.borrow_mut();
            while (!state.entries.is_empty() && state.total_bytes + entry_bytes > max_bytes)
                || state.entries.len() >= MAX_CENTROID_CACHE_ENTRIES
            {
                let removed = state.entries.remove(0);
                state.total_bytes = state.total_bytes.saturating_sub(removed.2);
            }
            state.total_bytes = state.total_bytes.saturating_add(entry_bytes);
            state.entries.push((key, Arc::clone(&loaded), entry_bytes));
        });
    }
    Some(loaded)
}

unsafe fn load_centroids_cached(
    index: &PgRelation,
    segment_id: u64,
    centroid_pointer: ItemPointer,
) -> Arc<IvfCentroidPage> {
    let rel_number = crate::access_method::pg_compat::rel_file_number(index.as_ptr());
    let key: CentroidCacheKey = (index.oid(), rel_number, segment_id, centroid_pointer);
    let max_bytes = (CENTROID_CACHE_MB.get().max(1) as usize).saturating_mul(1024 * 1024);

    if let Some(hit) = CENTROID_CACHE.with(|cell| {
        let mut state = cell.borrow_mut();
        // Trim immediately if the user lowered `agentvec.centroid_cache_mb`.
        while state.total_bytes > max_bytes && !state.entries.is_empty() {
            let removed = state.entries.remove(0);
            state.total_bytes = state.total_bytes.saturating_sub(removed.2);
        }
        if let Some(pos) = state.entries.iter().position(|(k, _, _)| *k == key) {
            let entry = state.entries.remove(pos);
            let arc = Arc::clone(&entry.1);
            state.entries.push(entry);
            Some(arc)
        } else {
            None
        }
    }) {
        return hit;
    }

    let loaded = Arc::new(IvfCentroidPage::load(index, centroid_pointer));
    let entry_bytes = loaded.heap_bytes();
    if entry_bytes <= max_bytes {
        CENTROID_CACHE.with(|cell| {
            let mut state = cell.borrow_mut();
            while (!state.entries.is_empty() && state.total_bytes + entry_bytes > max_bytes)
                || state.entries.len() >= MAX_CENTROID_CACHE_ENTRIES
            {
                let removed = state.entries.remove(0);
                state.total_bytes = state.total_bytes.saturating_sub(removed.2);
            }
            state.total_bytes = state.total_bytes.saturating_add(entry_bytes);
            state.entries.push((key, Arc::clone(&loaded), entry_bytes));
        });
    }
    loaded
}

/// Derive the global scan candidate cap from `agentvec.max_scan_candidates` or
/// `work_mem` (`AV-28b`) so multi-million-row IVF probes stay strictly bounded.
#[inline]
fn max_scan_candidates_budget() -> usize {
    let guc = MAX_SCAN_CANDIDATES.get();
    if guc > 0 {
        return guc as usize;
    }
    let work_mem_kib = unsafe { pg_sys::work_mem.max(64) as usize };
    let work_mem_bytes = work_mem_kib.saturating_mul(1024);
    // Use at most 50% of `work_mem` for `DistTid` candidate buffers (~32 B/entry
    // including allocator slack), clamped to [4_096, 2_000_000].
    ((work_mem_bytes / 2) / 32).clamp(4_096, 2_000_000)
}

#[inline]
fn push_bounded_candidate(heap: &mut BinaryHeap<DistTid>, cand: DistTid, cap: usize) {
    if cap == 0 {
        return;
    }
    if heap.len() < cap {
        heap.push(cand);
    } else if let Some(worst) = heap.peek() {
        if cand < *worst {
            heap.pop();
            heap.push(cand);
        }
    }
}

/// A (distance, heap tid) candidate ordered by distance.
#[derive(Clone, Copy)]
struct DistTid {
    dist: f64,
    tid: ItemPointer,
    exact: bool,
}

impl PartialEq for DistTid {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for DistTid {}

impl PartialOrd for DistTid {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for DistTid {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.dist
            .total_cmp(&other.dist)
            .then_with(|| self.tid.cmp(&other.tid))
            .then_with(|| other.exact.cmp(&self.exact))
    }
}

/// Default adaptive rerank batch progression (`64 -> 128 -> 256`), sized to
/// amortize Neon / `ReadStream` round-trips without overflowing Neon's default
/// `readahead_buffer_size = 128` lookahead window.
const ADAPTIVE_RERANK_INITIAL: usize = 64;
const ADAPTIVE_RERANK_MAX: usize = 256;

#[inline]
fn next_rerank_batch_size(batches_done: usize) -> usize {
    let guc = RERANK_BATCH_SIZE.get();
    if guc > 0 {
        return (guc as usize).clamp(1, 4096);
    }
    let shift = batches_done.min(2);
    (ADAPTIVE_RERANK_INITIAL << shift).min(ADAPTIVE_RERANK_MAX)
}

const INITIAL_CURSOR_SORT_WINDOW: usize = 256;
const MAX_CURSOR_SORT_WINDOW: usize = 4096;

/// Incremental prefix-partitioned cursor over un-reranked candidates.
///
/// Avoids building and sifting a 100k+ element `BinaryHeap` upfront when a
/// `LIMIT 100` scan typically certifies its final result after popping only
/// 64–256 lower-bound estimates:
/// - `items[pos..sorted_end]` are sorted in ascending `DistTid` order and are
///   `<=` every element in `items[sorted_end..]`.
/// - When `pos` reaches `sorted_end`, the next window (`256 -> 512 -> 1024 -> 4096`)
///   is partitioned in $O(N)$ via `select_nth_unstable` and sorted in place.
struct ScanCursor {
    items: Vec<DistTid>,
    pos: usize,
    sorted_end: usize,
    next_window: usize,
}

impl ScanCursor {
    #[inline]
    fn new(items: Vec<DistTid>) -> Self {
        Self {
            items,
            pos: 0,
            sorted_end: 0,
            next_window: INITIAL_CURSOR_SORT_WINDOW,
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.pos >= self.items.len()
    }

    fn refill_sorted_window(&mut self) {
        if self.pos >= self.items.len() {
            return;
        }
        let rem = &mut self.items[self.sorted_end..];
        let win = self.next_window.min(rem.len());
        if win < rem.len() {
            rem.select_nth_unstable(win - 1);
        }
        rem[..win].sort_unstable();
        self.sorted_end += win;
        self.next_window = (self.next_window * 2).min(MAX_CURSOR_SORT_WINDOW);
    }

    #[inline]
    fn peek(&mut self) -> Option<&DistTid> {
        if self.pos >= self.items.len() {
            return None;
        }
        if self.pos >= self.sorted_end {
            self.refill_sorted_window();
        }
        self.items.get(self.pos)
    }

    #[inline]
    fn pop(&mut self) -> Option<DistTid> {
        if self.pos >= self.items.len() {
            return None;
        }
        if self.pos >= self.sorted_end {
            self.refill_sorted_window();
        }
        let item = self.items[self.pos];
        self.pos += 1;
        Some(item)
    }
}

/// Counters for the most recent scan on this backend, exposed through
/// `agentvec_last_scan_stats()`.
#[derive(Clone, Copy, Default)]
pub struct ScanStats {
    pub estimates: usize,
    pub reranked: usize,
    pub emitted: usize,
    pub batches: usize,
}

static mut LAST_SCAN_STATS: ScanStats = ScanStats {
    estimates: 0,
    reranked: 0,
    emitted: 0,
    batches: 0,
};

pub(crate) unsafe fn last_scan_stats() -> ScanStats {
    LAST_SCAN_STATS
}

/// Scan state for AgentVec index scans.
pub struct AgentVecScanState {
    query: Vec<f32>,
    has_query: bool,
    has_keys: bool,
    cursor: Option<ScanCursor>,
    pending: BinaryHeap<Reverse<DistTid>>,
    /// Deduplicates identical `ItemPointer`s across overlapping/concurrently
    /// migrating segments (`AV-21`).
    emitted_tids: HashSet<ItemPointer>,
    stats: ScanStats,
    dim: usize,
    distance_type: DistanceType,
    reader: Option<super::insert::HeapVectorReader>,
    scan_ctx: pg_sys::MemoryContext,
    /// Reusable per-scan scratch buffers (avoiding per-query / per-list heap allocs).
    rabitq_scratch: Option<RabitqScanScratch>,
    probe_live_buf: Vec<DistanceIndex>,
    probe_empty_buf: Vec<DistanceIndex>,
    probe_nearest_buf: Vec<usize>,
    span_buf: Vec<(usize, pg_sys::BlockNumber, u32)>,
    raw_ivf_buf: Vec<(f32, ItemPointer)>,
    candidates_buf: Vec<DistTid>,
}

impl AgentVecScanState {
    fn new(scan_ctx: pg_sys::MemoryContext) -> Self {
        Self {
            query: Vec::new(),
            has_query: false,
            has_keys: false,
            cursor: None,
            pending: BinaryHeap::new(),
            emitted_tids: HashSet::new(),
            stats: ScanStats::default(),
            dim: 0,
            distance_type: DistanceType::L2,
            reader: None,
            scan_ctx,
            rabitq_scratch: None,
            probe_live_buf: Vec::new(),
            probe_empty_buf: Vec::new(),
            probe_nearest_buf: Vec::new(),
            span_buf: Vec::new(),
            raw_ivf_buf: Vec::new(),
            candidates_buf: Vec::new(),
        }
    }

    fn reset(&mut self) {
        self.has_query = false;
        if let Some(mut cursor) = self.cursor.take() {
            cursor.items.clear();
            if cursor.items.capacity() > self.candidates_buf.capacity() {
                self.candidates_buf = cursor.items;
            }
        }
        self.pending.clear();
        self.emitted_tids.clear();
        self.stats = ScanStats::default();
        self.reader = None;
        self.raw_ivf_buf.clear();
        self.candidates_buf.clear();
    }
}

/// Extract and validate a query vector from a `vector` datum (`AV-17`).
unsafe fn extract_query_vector(
    datum: pg_sys::Datum,
    expected_dim: usize,
    distance_type: DistanceType,
) -> Vec<f32> {
    let raw = datum.cast_mut_ptr::<pg_sys::varlena>();
    let detoasted = pg_sys::pg_detoast_datum(raw);
    let pg_vec = detoasted.cast::<PgVectorInternal>();
    let slice = (*pg_vec).to_slice();
    let valid_dim = slice.len() == expected_dim;
    let all_finite = valid_dim && slice.iter().all(|v| v.is_finite());
    if !valid_dim || !all_finite {
        let got_dim = slice.len();
        if detoasted != raw {
            pg_sys::pfree(detoasted.cast());
        }
        if !valid_dim {
            pgrx::ereport!(
                ERROR,
                pgrx::pg_sys::errcodes::PgSqlErrorCode::ERRCODE_DATA_EXCEPTION,
                format!("different vector dimensions: expected {expected_dim}, got {got_dim}")
            );
        } else {
            pgrx::ereport!(
                ERROR,
                pgrx::pg_sys::errcodes::PgSqlErrorCode::ERRCODE_DATA_EXCEPTION,
                "agentvec: query vector coordinates must be finite (NaN/Infinity not allowed)"
            );
        }
    }
    let mut vector = slice.to_vec();
    if detoasted != raw {
        pg_sys::pfree(detoasted.cast());
    }
    validate_vector_slice(&vector, expected_dim, "agentvec");
    if distance_type == DistanceType::Cosine {
        preprocess_cosine(&mut vector);
    }
    vector
}

/// Begin a scan.
#[pg_guard]
pub unsafe extern "C-unwind" fn ambeginscan(
    index: pg_sys::Relation,
    nkeys: std::os::raw::c_int,
    norderbys: std::os::raw::c_int,
) -> pg_sys::IndexScanDesc {
    let scan = pg_sys::RelationGetIndexScan(index, nkeys, norderbys);

    let state = AgentVecScanState::new(pg_sys::CurrentMemoryContext);
    let state_ptr =
        pg_sys::palloc0(std::mem::size_of::<AgentVecScanState>()) as *mut AgentVecScanState;
    std::ptr::write(state_ptr, state);
    (*scan).opaque = state_ptr as *mut std::os::raw::c_void;

    scan
}

/// Reset a scan with new keys.
#[pg_guard]
pub unsafe extern "C-unwind" fn amrescan(
    scan: pg_sys::IndexScanDesc,
    _keys: pg_sys::ScanKey,
    nkeys: std::os::raw::c_int,
    orderbys: pg_sys::ScanKey,
    norderbys: std::os::raw::c_int,
) {
    let state = &mut *((*scan).opaque as *mut AgentVecScanState);
    state.reset();
    state.has_keys = nkeys > 0;

    if norderbys > 1 {
        error!("agentvec: only one ORDER BY distance key is supported");
    }

    let index_rel = PgRelation::from_pg((*scan).indexRelation);
    let meta = AgentVecMetaPage::fetch(&index_rel);
    let expected_dim = meta.get_num_dimensions() as usize;

    if norderbys > 0 && !orderbys.is_null() {
        let orderby = &*orderbys;
        // AV-17 / AV-20: Honour `SK_ISNULL` (`ORDER BY v <-> NULL`) by returning
        // an empty result set cleanly rather than dereferencing datum 0.
        if (orderby.sk_flags & (pg_sys::SK_ISNULL as i32)) != 0 || orderby.sk_argument.is_null() {
            state.query.clear();
            state.has_query = false;
            return;
        }
        state.query =
            extract_query_vector(orderby.sk_argument, expected_dim, meta.get_distance_type());
        state.has_query = true;
    }
}

#[inline]
fn operator_units(distance_type: DistanceType, distance: f32) -> f64 {
    match distance_type {
        DistanceType::L2 => (distance.max(0.0) as f64).sqrt(),
        _ => distance as f64,
    }
}

#[inline]
fn raw_ivf_cmp(a: &(f32, ItemPointer), b: &(f32, ItemPointer)) -> Ordering {
    a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1))
}

/// Gather candidates across all routed/HOT segments under a shared per-index
/// advisory lock (`AV-19`), bounding candidate retention by `work_mem` /
/// `agentvec.max_scan_candidates` (`AV-28b`) and isolating HNSW temporary
/// allocations in a resettable child `MemoryContext` (`AV-28a`).
unsafe fn begin_scan(scan: pg_sys::IndexScanDesc, state: &mut AgentVecScanState) {
    // AV-20: Reject non-MVCC snapshots explicitly on an approximate ANN index.
    if !(*scan).xs_snapshot.is_null() && !is_mvcc_snapshot((*scan).xs_snapshot) {
        error!("non-MVCC snapshots are not supported in agentvec index scans");
    }

    let index_rel = PgRelation::from_pg((*scan).indexRelation);
    pgstat_count_index_scan((*scan).indexRelation, index_rel.clone());

    // Hold the shared advisory lock across all index block reads in `begin_scan`
    // (`rerank_batch` only touches heap blocks).  `amvacuumcleanup` acquires the
    // exclusive advisory lock before reclaiming any retired segment blocks.
    let (k1, k2) = advisory_keys(&index_rel);
    let _read_guard = AdvisoryLockGuard::acquire_shared(k1, k2);

    let meta = AgentVecMetaPage::fetch(&index_rel);
    let options = TSVAgentVecOptions::from_relation(&index_rel);
    let per_seg_bound = options.get_search_candidates();
    let global_cap = max_scan_candidates_budget();
    let per_seg_cap = per_seg_bound.unwrap_or(global_cap).min(global_cap).max(1);

    let dim = meta.get_num_dimensions() as usize;
    let distance_type = meta.get_distance_type();
    let distance_fn = distance_type.get_distance_function();
    let norm_q = state.query.iter().map(|x| x * x).sum::<f32>().sqrt();
    let bound_sigma = BOUND_SIGMA.get() as f32;

    state.dim = dim;
    state.distance_type = distance_type;

    let directory = meta.load_directory(&index_rel);
    let owned_ivf_count = directory
        .searchable()
        .filter(|s| {
            s.algorithm() == SegmentAlgorithm::IvfRaBitQ
                && s.ownership() == SegmentOwnership::Owned
        })
        .count();
    let routed = if owned_ivf_count > options.get_router_top_m() as usize {
        router::route(
            &index_rel,
            &state.query,
            &directory,
            &options,
            meta.get_router_base(),
        )
    } else {
        None
    };

    state.candidates_buf.clear();
    let mut segment_heap: BinaryHeap<DistTid> = BinaryHeap::new();
    let mut vector_scratch: Vec<f32> = Vec::with_capacity(dim);
    let mut hnsw_tmp_ctx: Option<pgrx::PgMemoryContexts> = None;

    for segment in directory.searchable() {
        segment_heap.clear();
        match segment.algorithm() {
            SegmentAlgorithm::Flat => {
                let header = AgentVecSegmentHeader::load(&index_rel, segment.header);
                for chain_start in header.chain_starts() {
                    flat::for_each_entry(&index_rel, chain_start, |_block, _offset, bytes| {
                        if flat::decode_state(bytes) != flat::STATE_LIVE {
                            return;
                        }
                        let decoded = flat::decode_vector_into(bytes, &mut vector_scratch);
                        if decoded != dim {
                            panic!(
                                "agentvec: segment {} has a {}-dimensional entry, expected {}",
                                segment.segment_id, decoded, dim
                            );
                        }
                        let dist = distance_fn(&state.query, &vector_scratch);
                        push_bounded_candidate(
                            &mut segment_heap,
                            DistTid {
                                dist: operator_units(distance_type, dist),
                                tid: flat::decode_tid(bytes),
                                exact: true,
                            },
                            per_seg_cap,
                        );
                    });
                }
                state.candidates_buf.extend(segment_heap.drain());
            }
            SegmentAlgorithm::Hnsw => {
                let base = segment.code_root.block_number;
                let support = utils::init_support(index_rel.as_ptr(), base);
                let q = Some(state.query.as_slice());
                let ef = match per_seg_bound {
                    Some(k) => k.min(global_cap),
                    None => (HNSW_EF_SEARCH.get() as usize).max(1).min(global_cap),
                };
                let qstate =
                    q.and_then(|q| utils::sq8_query_state(&support, q, HNSW_SQ8_DISTANCE.get()));

                let mut m = 0usize;
                utils::get_meta_page_info(index_rel.as_ptr(), base, Some(&mut m), None);
                let exact = support.precision == HnswPrecision::Plain;
                let _scan_lock = router::RegionScanLockGuard::acquire(index_rel.as_ptr(), base);
                // AV-28a: Lazily create and reuse a resettable temporary context
                // only when an HNSW HOT segment is actually searched.
                let tmp_ctx = hnsw_tmp_ctx.get_or_insert_with(|| {
                    pgrx::PgMemoryContexts::new("agentvec scan hnsw tmp context")
                });
                tmp_ctx.switch_to(|_| {
                    router::with_region_search_scratch(m, |visited, scratch| {
                        let mut tuples: i64 = 0;
                        let (candidates, _m) =
                            crate::access_method::hnswsq::scan::region_candidates(
                                index_rel.as_ptr(),
                                base,
                                &support,
                                q,
                                ef,
                                visited,
                                scratch,
                                qstate.as_ref(),
                                &mut tuples,
                            );
                        for sc in candidates.into_iter().rev() {
                            let element = crate::access_method::hnswsq::ptr::access::<Element>(
                                std::ptr::null_mut(),
                                sc.element,
                            );
                            if (*element).deleted != 0
                                || (*element).heaptid_set == 0
                                || !pgrx::itemptr::item_pointer_is_valid(&(*element).heaptid)
                            {
                                continue;
                            }
                            let dist = crate::access_method::hnswsq::scan::emit_candidate(
                                &support,
                                &state.query,
                                norm_q,
                                &sc,
                            );
                            push_bounded_candidate(
                                &mut segment_heap,
                                DistTid {
                                    dist,
                                    tid: ItemPointer::with_item_pointer_data((*element).heaptid),
                                    exact,
                                },
                                per_seg_cap,
                            );
                        }
                    });
                });
                pg_sys::MemoryContextReset(tmp_ctx.value());
                state.candidates_buf.extend(segment_heap.drain());
            }
            SegmentAlgorithm::IvfRaBitQ => {
                let probes =
                    super::options::effective_ivf_probes(options.get_ivf_probes()) as usize;
                let base = segment.code_root.block_number;

                if segment.ownership() == SegmentOwnership::Owned {
                    if let Some(active) = &routed {
                        if !active.contains(&segment.segment_id) {
                            continue;
                        }
                    }
                    let Some(cached) =
                        load_owned_ivf_cached(&index_rel, segment.segment_id, base)
                    else {
                        continue;
                    };

                    find_probe_lists_flat_into(
                        &state.query,
                        &cached.flat_centroids,
                        cached.dim,
                        cached.distance_type,
                        probes,
                        &cached.live_lists,
                        &mut state.probe_live_buf,
                        &mut state.probe_empty_buf,
                        &mut state.probe_nearest_buf,
                    );

                    let q_dim = cached.quantizer.dim();
                    if state
                        .rabitq_scratch
                        .as_ref()
                        .map_or(true, |s| s.rq.rotated.capacity() < q_dim)
                    {
                        state.rabitq_scratch = Some(RabitqScanScratch::with_padded_dim(q_dim));
                    }
                    let scratch = state.rabitq_scratch.as_mut().unwrap();

                    state.raw_ivf_buf.clear();
                    let compact_at = per_seg_cap.saturating_mul(2).max(64);
                    let raw_buf = &mut state.raw_ivf_buf;
                    crate::access_method::ivf::scan::for_each_cached_ivf_candidate(
                        &index_rel,
                        &cached.quantizer,
                        cached.num_bits,
                        cached.distance_type,
                        &cached.flat_centroids,
                        cached.dim,
                        &cached.list_segments,
                        &state.query,
                        &state.probe_nearest_buf,
                        bound_sigma,
                        scratch,
                        &mut state.span_buf,
                        |dist, tid| {
                            raw_buf.push((dist, tid));
                            if raw_buf.len() >= compact_at {
                                raw_buf.select_nth_unstable_by(per_seg_cap - 1, raw_ivf_cmp);
                                let kth_dist = raw_buf[per_seg_cap - 1].0;
                                raw_buf.truncate(per_seg_cap);
                                return Some(kth_dist);
                            }
                            None
                        },
                    );
                    if state.raw_ivf_buf.len() > per_seg_cap {
                        state
                            .raw_ivf_buf
                            .select_nth_unstable_by(per_seg_cap - 1, raw_ivf_cmp);
                        state.raw_ivf_buf.truncate(per_seg_cap);
                    }
                    state.candidates_buf.reserve(state.raw_ivf_buf.len());
                    for &(raw_d, tid) in &state.raw_ivf_buf {
                        state.candidates_buf.push(DistTid {
                            dist: operator_units(distance_type, raw_d),
                            tid,
                            exact: false,
                        });
                    }
                } else {
                    let ivf_meta = IvfMetaPage::fetch(&index_rel, base);
                    let Some(centroid_pointer) = ivf_meta.get_centroids_pointer() else {
                        continue;
                    };
                    let centroid_page =
                        load_centroids_cached(&index_rel, segment.segment_id, centroid_pointer);
                    if centroid_page.centroids.is_empty() {
                        continue;
                    }
                    let Some(list_directory_pointer) = ivf_meta.get_list_directory_pointer()
                    else {
                        continue;
                    };
                    let list_directory =
                        IvfListDirectory::load_at(&index_rel, list_directory_pointer);
                    let live = list_directory.live_lists(&index_rel, probes);
                    let nearest = find_probe_lists(
                        &state.query,
                        &centroid_page.centroids,
                        meta.get_distance_type(),
                        probes,
                        &live,
                    );
                    crate::access_method::ivf::scan::for_each_candidate(
                        &index_rel,
                        &ivf_meta,
                        &centroid_page,
                        &list_directory,
                        &state.query,
                        &nearest,
                        bound_sigma,
                        |dist, tid| {
                            push_bounded_candidate(
                                &mut segment_heap,
                                DistTid {
                                    dist: operator_units(distance_type, dist),
                                    tid,
                                    exact: false,
                                },
                                per_seg_cap,
                            );
                            true
                        },
                    );
                    state.candidates_buf.extend(segment_heap.drain());
                }
            }
        }

        // Keep multi-segment accumulation bounded by `2 * global_cap` in O(N).
        let global_compact_at = global_cap.saturating_mul(2).max(128);
        if state.candidates_buf.len() >= global_compact_at {
            state.candidates_buf.select_nth_unstable(global_cap - 1);
            state.candidates_buf.truncate(global_cap);
        }
    }
    drop(hnsw_tmp_ctx);

    if state.candidates_buf.len() > global_cap {
        state.candidates_buf.select_nth_unstable(global_cap - 1);
        state.candidates_buf.truncate(global_cap);
    }

    let items = std::mem::take(&mut state.candidates_buf);
    let num_estimates = items.len();

    state.stats = ScanStats {
        estimates: num_estimates,
        ..ScanStats::default()
    };
    state.cursor = Some(ScanCursor::new(items));
}

/// Rerank the next adaptive (or GUC-configured) batch of candidates into the
/// emission buffer.
unsafe fn rerank_batch(scan: pg_sys::IndexScanDesc, state: &mut AgentVecScanState) -> bool {
    let Some(cursor) = state.cursor.as_mut() else {
        return false;
    };
    if cursor.is_empty() {
        return false;
    }
    let target_batch = next_rerank_batch_size(state.stats.batches);
    let mut batch: Vec<DistTid> = Vec::with_capacity(target_batch);
    while batch.len() < target_batch {
        if let Some(cand) = cursor.pop() {
            // AV-21: Skip candidates whose heap TID has already been emitted
            // earlier in this scan.
            if state.emitted_tids.contains(&cand.tid) {
                continue;
            }
            batch.push(cand);
        } else {
            break;
        }
    }
    if batch.is_empty() {
        return !cursor.is_empty();
    }
    state.stats.batches += 1;

    let mut fetched: Vec<DistTid> = batch.iter().copied().filter(|c| !c.exact).collect();
    batch.retain(|c| c.exact);

    if !fetched.is_empty() {
        if state.reader.is_none() {
            let index_rel = PgRelation::from_pg((*scan).indexRelation);
            let old_ctx = pg_sys::MemoryContextSwitchTo(state.scan_ctx);
            let r = super::insert::HeapVectorReader::from_scan(
                scan,
                &index_rel,
                state.dim,
                state.distance_type,
            );
            pg_sys::MemoryContextSwitchTo(old_ctx);
            state.reader = Some(r);
        }
        let reader = state.reader.as_ref().expect("reader just initialized");
        fetched.sort_unstable_by_key(|c| (c.tid.block_number, c.tid.offset));
        let mut pages: Vec<super::insert::CoalescedHeapPage> = Vec::with_capacity(fetched.len());
        for cand in fetched {
            if !cand.tid.is_valid() {
                continue;
            }
            let pc = super::insert::PageCandidate {
                tid: cand.tid,
                lower_bound: cand.dist,
            };
            if let Some(last) = pages.last_mut().filter(|p| p.block == cand.tid.block_number) {
                if cand.dist < last.min_lb {
                    last.min_lb = cand.dist;
                }
                last.candidates.push(pc);
            } else {
                pages.push(super::insert::CoalescedHeapPage {
                    block: cand.tid.block_number,
                    min_lb: cand.dist,
                    candidates: vec![pc],
                });
            }
        }
        pages.sort_unstable_by(|a, b| {
            a.min_lb
                .total_cmp(&b.min_lb)
                .then_with(|| a.block.cmp(&b.block))
        });

        let dist_type = state.distance_type;
        let distance_fn = dist_type.get_distance_function();
        let query = state.query.as_slice();
        reader.rerank_pages_with(&pages, |cand, values| {
            let raw_dist = if dist_type == DistanceType::Cosine {
                distance_cosine_unit_query(query, values)
            } else {
                distance_fn(query, values)
            };
            state.stats.reranked += 1;
            batch.push(DistTid {
                dist: operator_units(dist_type, raw_dist),
                tid: cand.tid,
                exact: true,
            });
        });
    }

    state.pending.extend(batch.into_iter().map(Reverse));
    true
}

#[inline]
fn frontier(cursor: &mut ScanCursor) -> f64 {
    match cursor.peek() {
        Some(next) => next.dist,
        None => f64::INFINITY,
    }
}

/// Return the next tuple of the scan.
#[pg_guard]
pub unsafe extern "C-unwind" fn amgettuple(
    scan: pg_sys::IndexScanDesc,
    _direction: pg_sys::ScanDirection::Type,
) -> bool {
    let state = &mut *((*scan).opaque as *mut AgentVecScanState);

    if !state.has_query || state.query.is_empty() {
        return false;
    }
    if state.cursor.is_none() {
        begin_scan(scan, state);
    }

    loop {
        let frontier = match state.cursor.as_mut() {
            Some(cursor) => frontier(cursor),
            None => f64::INFINITY,
        };
        let slack = RERANK_PRUNE_SLACK.get().max(0.0);
        let effective_frontier = if slack > 0.0 && frontier.is_finite() && frontier > 0.0 {
            frontier * (1.0 + slack)
        } else {
            frontier
        };
        if let Some(&Reverse(head)) = state.pending.peek() {
            if head.dist <= effective_frontier {
                state.pending.pop();
                // AV-21: Guard against duplicate TID emission across segments.
                if !state.emitted_tids.insert(head.tid) {
                    continue;
                }
                state.stats.emitted += 1;
                LAST_SCAN_STATS = state.stats;
                return emit(scan, state, head);
            }
        } else if state
            .cursor
            .as_ref()
            .map(|c| c.is_empty())
            .unwrap_or(true)
            && state.pending.is_empty()
        {
            LAST_SCAN_STATS = state.stats;
            return false;
        }
        if !rerank_batch(scan, state) && state.pending.is_empty() {
            LAST_SCAN_STATS = state.stats;
            return false;
        }
    }
}

unsafe fn emit(scan: pg_sys::IndexScanDesc, state: &AgentVecScanState, cand: DistTid) -> bool {
    let mut tid_data = pg_sys::ItemPointerData::default();
    cand.tid.to_item_pointer_data(&mut tid_data);
    (*scan).xs_heaptid = tid_data;
    (*scan).xs_recheck = state.has_keys;
    (*scan).xs_recheckorderby = false;
    (*scan).xs_orderbyvals = std::ptr::null_mut();
    (*scan).xs_orderbynulls = std::ptr::null_mut();
    true
}

/// End a scan.
#[pg_guard]
pub unsafe extern "C-unwind" fn amendscan(scan: pg_sys::IndexScanDesc) {
    let state = (*scan).opaque as *mut AgentVecScanState;
    if !state.is_null() {
        std::ptr::drop_in_place(state);
        pg_sys::pfree(state as *mut std::os::raw::c_void);
        (*scan).opaque = std::ptr::null_mut();
    }
}

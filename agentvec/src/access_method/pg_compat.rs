//! Small shims over the PostgreSQL APIs that changed shape between the majors
//! this crate builds for.
//!
//! Two changes matter here:
//!
//! * **PostgreSQL 16** replaced `RelFileNode` (`rd_node`: `spcNode`, `dbNode`,
//!   `relNode`) with `RelFileLocator` (`rd_locator`: `spcOid`, `dbOid`,
//!   `relNumber`) and renamed the file-number type to `RelFileNumber`.  Both
//!   spellings are `Oid`/`u32`-sized, and both identify the same thing: the
//!   physical file of a relation, which the per-backend caches key on so that
//!   `REINDEX`/`TRUNCATE` can never collide with a stale entry.
//! * **PostgreSQL 17** added vectored storage reads (`smgrreadv`); the IVF entry
//!   reader falls back to one `smgrread` per block on older majors.
//!
//! Neon's fork is PostgreSQL 17 based and takes an extra `relpersistence`
//! argument to `smgropen()`, so the fork's spelling is selected by the `neon`
//! feature rather than by the major version.

/// The per-relation file number the caches key on: `RelFileNumber` from
/// PostgreSQL 16 on, the `RelFileNode.relNode` `Oid` before that.
#[cfg(any(feature = "pg16", feature = "pg17", feature = "pg18"))]
pub type RelFileNumber = pgrx::pg_sys::RelFileNumber;
/// See the other arm of this alias.
#[cfg(any(feature = "pg14", feature = "pg15"))]
pub type RelFileNumber = pgrx::pg_sys::Oid;

/// The file number of `rel`'s main fork.
///
/// # Safety
/// `rel` must be a valid, open relation.
#[cfg(any(feature = "pg16", feature = "pg17", feature = "pg18"))]
pub unsafe fn rel_file_number(rel: pgrx::pg_sys::Relation) -> RelFileNumber {
    (*rel).rd_locator.relNumber
}

/// The file number of `rel`'s main fork.
///
/// # Safety
/// `rel` must be a valid, open relation.
#[cfg(any(feature = "pg14", feature = "pg15"))]
pub unsafe fn rel_file_number(rel: pgrx::pg_sys::Relation) -> RelFileNumber {
    (*rel).rd_node.relNode
}

/// `smgropen()` for `rel`, with the fork's extra `relpersistence` argument when
/// built against Neon (whose `smgropen` has three parameters).
///
/// # Safety
/// `rel` must be a valid, open relation.
#[cfg(all(feature = "neon", any(feature = "pg16", feature = "pg17", feature = "pg18")))]
pub unsafe fn smgropen_relation(rel: pgrx::pg_sys::Relation) -> pgrx::pg_sys::SMgrRelation {
    pgrx::pg_sys::smgropen(
        (*rel).rd_locator,
        (*rel).rd_backend,
        (*(*rel).rd_rel).relpersistence,
    )
}

/// `smgropen()` for `rel` on vanilla PostgreSQL 16 and newer.
///
/// # Safety
/// `rel` must be a valid, open relation.
#[cfg(all(
    not(feature = "neon"),
    any(feature = "pg16", feature = "pg17", feature = "pg18")
))]
pub unsafe fn smgropen_relation(rel: pgrx::pg_sys::Relation) -> pgrx::pg_sys::SMgrRelation {
    pgrx::pg_sys::smgropen((*rel).rd_locator, (*rel).rd_backend)
}

/// `smgropen()` for `rel` on PostgreSQL 15 and older, where the relation still
/// carries `rd_node: RelFileNode` instead of `rd_locator`.
///
/// # Safety
/// `rel` must be a valid, open relation.
#[cfg(any(feature = "pg14", feature = "pg15"))]
pub unsafe fn smgropen_relation(rel: pgrx::pg_sys::Relation) -> pgrx::pg_sys::SMgrRelation {
    pgrx::pg_sys::smgropen((*rel).rd_node, (*rel).rd_backend)
}

/// Read one block through the storage manager.
///
/// `smgrread`'s buffer argument is `void *` from PostgreSQL 16 on and
/// `char *` before that; callers always have an untyped buffer, so the cast
/// lives here.
///
/// # Safety
/// `reln` must be an open storage-manager relation and `buf` must point at a
/// writable `BLCKSZ` buffer.
#[cfg(feature = "pg16")]
pub unsafe fn smgr_read_block(
    reln: pgrx::pg_sys::SMgrRelation,
    forknum: pgrx::pg_sys::ForkNumber::Type,
    blkno: pgrx::pg_sys::BlockNumber,
    buf: *mut std::os::raw::c_void,
) {
    pgrx::pg_sys::smgrread(reln, forknum, blkno, buf);
}

/// See the other arm of this function.
///
/// # Safety
/// See the other arm of this function.
#[cfg(any(feature = "pg14", feature = "pg15"))]
pub unsafe fn smgr_read_block(
    reln: pgrx::pg_sys::SMgrRelation,
    forknum: pgrx::pg_sys::ForkNumber::Type,
    blkno: pgrx::pg_sys::BlockNumber,
    buf: *mut std::os::raw::c_void,
) {
    pgrx::pg_sys::smgrread(reln, forknum, blkno, buf as *mut std::os::raw::c_char);
}

//! Internal machinery shared by the `agentvec` access method.
//!
//! `agentvec` is a multi-level (HOT / WARM / COLD) segmented vector index.  It
//! is composed of three engines, all of which live in this module tree:
//!
//! * [`hnswsq`] — the mutable in-memory-graph engine that backs HOT segments
//!   (fresh writes that must become searchable immediately);
//! * [`ivf`] + [`quantization`] — the immutable inverted-file + RaBitQ engine
//!   that backs WARM/COLD segments written by consolidation;
//! * [`agentvec`] — the access method itself: segment directory, router,
//!   scans, maintenance and vacuum.
//!
//! Only `agentvec` is registered with PostgreSQL as an access method.  The
//! other two exist here as internal engines; they deliberately register no
//! SQL objects of their own.

use pgrx::pg_sys;

pub mod agentvec;
mod build;
pub mod distance;
pub mod hnswsq;
pub mod ivf;
mod neon_build;
mod node;
pub mod pg_compat;
pub mod pg_vector;
mod quantization;
pub mod stats;
mod storage;

/// Does this opclass provide the distance-type support function as proc 1?
///
/// `amvalidate` is how PostgreSQL (pg_upgrade, `opr_sanity`, an explicit
/// `amvalidate()` call) asks an access method whether a catalog opclass is
/// usable, so returning false here is what makes a user-authored opclass that
/// omits the distance function get reported instead of being accepted and then
/// failing at CREATE INDEX with "no distance type function found for index".
///
/// The lookup goes through the family's support-function accessor rather than a
/// catalog scan of `pg_amproc`: `get_opfamily_proc` is the same accessor the
/// rest of the system uses, and PostgreSQL has no `CLAAMPROCNUM` syscache for
/// an extension to search.  `CREATE OPERATOR CLASS` records a support function
/// declared without argument types under the opclass' own input type for both
/// lefttype and righttype (opclasscmds.c, `assignProcTypes`) — which is exactly
/// the combination this checks.
pub fn validate_distance_type_support(opclassoid: pg_sys::Oid) -> bool {
    unsafe {
        let mut family = pg_sys::InvalidOid;
        let mut input_type = pg_sys::InvalidOid;
        if !pg_sys::get_opclass_opfamily_and_input_type(opclassoid, &mut family, &mut input_type) {
            // No such opclass in the catalog.
            return false;
        }
        pg_sys::get_opfamily_proc(family, input_type, input_type, 1) != pg_sys::InvalidOid
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use pgrx::*;

    /// Every operator class this extension installs for the `agentvec` access
    /// method must pass `amvalidate`: the opclass contract is "support function
    /// 1 returns the distance type", and every operation resolves it through
    /// `index_getprocinfo`.
    #[pg_test]
    fn test_vector_opclasses_validate() -> spi::Result<()> {
        for opclass in ["vector_cosine_ops", "vector_l2_ops", "vector_ip_ops"] {
            let oid = Spi::get_one::<pg_sys::Oid>(&format!(
                "SELECT c.oid
                 FROM pg_catalog.pg_opclass c
                 JOIN pg_catalog.pg_am am ON am.oid = c.opcmethod
                 WHERE am.amname = 'agentvec'
                   AND c.opcname = '{opclass}'"
            ))?
            .expect("operator class was not installed");
            assert!(
                validate_distance_type_support(oid),
                "{opclass} failed validation"
            );
        }
        Ok(())
    }

    /// The extension must install exactly one access method (`agentvec`), so
    /// `USING agentvec` resolves and the internal engines (hnswsq / ivf) stay
    /// implementation details with no SQL objects of their own.
    #[pg_test]
    fn test_only_agentvec_access_method_is_registered() -> spi::Result<()> {
        let ams = Spi::get_one::<i64>(
            "SELECT count(*) FROM pg_catalog.pg_am
              WHERE amname IN ('agentvec', 'hnswsq', 'ivf', 'diskann')",
        )?
        .expect("count");
        assert_eq!(
            ams, 1,
            "exactly one access method (agentvec) must be installed"
        );
        Ok(())
    }
}

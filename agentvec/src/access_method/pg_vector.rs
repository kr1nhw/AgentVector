//! The `vector` datum layout, and the validation every entry point applies to
//! it before any slice is built.
//!
//! The layout is pgvector's `vector`: a varlena header, a signed `i16`
//! dimension, a reserved `i16` and `dim` `f32` coordinates.  Both the dimension
//! and the byte length are attacker-controlled input from the storage engine's
//! point of view, so they are checked before any `from_raw_parts`.

use pgrx::*;
use std::mem::MaybeUninit;

#[repr(C)]
#[derive(Debug)]
pub struct PgVectorInternal {
    vl_len_: i32, /* varlena header (do not touch directly!) */
    pub dim: i16, /* number of dimensions */
    unused: MaybeUninit<i16>,
    pub x: pg_sys::__IncompleteArrayField<std::os::raw::c_float>,
}

impl PgVectorInternal {
    pub fn to_slice(&self) -> &[f32] {
        let dim = self.dim;
        let raw_slice = unsafe { self.x.as_slice(dim as _) };
        raw_slice
    }
}

/// Validate an indexed `vector(N)` column's `atttypmod` against `[1, max_dim]`.
///
/// Untyped `vector` columns carry `atttypmod == -1`; casting `-1` to `usize`
/// wraps to `usize::MAX` and causes immediate multi-exabyte allocation failures.
pub fn validate_typmod_dimension(atttypmod: i32, max_dim: usize, am_name: &str) -> usize {
    if atttypmod < 1 {
        pgrx::ereport!(
            ERROR,
            pgrx::pg_sys::errcodes::PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE,
            format!(
                "{am_name}: indexed vector column must specify a fixed dimension (e.g. vector(128))"
            )
        );
    }
    let dim = atttypmod as usize;
    if dim > max_dim {
        pgrx::ereport!(
            ERROR,
            pgrx::pg_sys::errcodes::PgSqlErrorCode::ERRCODE_PROGRAM_LIMIT_EXCEEDED,
            format!("{am_name}: column cannot have more than {max_dim} dimensions (got {dim})")
        );
    }
    dim
}

/// Validate that a runtime vector slice matches `expected_dim` and contains no
/// `NaN` or `Infinity` values.
#[inline]
pub fn validate_vector_slice(slice: &[f32], expected_dim: usize, am_name: &str) {
    if slice.len() != expected_dim {
        pgrx::ereport!(
            ERROR,
            pgrx::pg_sys::errcodes::PgSqlErrorCode::ERRCODE_DATA_EXCEPTION,
            format!(
                "{am_name}: expected {expected_dim} dimensions, got {}",
                slice.len()
            )
        );
    }
    for &v in slice {
        if !v.is_finite() {
            pgrx::ereport!(
                ERROR,
                pgrx::pg_sys::errcodes::PgSqlErrorCode::ERRCODE_DATA_EXCEPTION,
                format!("{am_name}: vector coordinates must be finite (NaN/Infinity not allowed)")
            );
        }
    }
}

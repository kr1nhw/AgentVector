//! Vector quantization for the immutable (WARM / COLD) segments.
//!
//! RaBitQ is the quantizer `agentvec` uses: it stores one or two sign bits per
//! dimension together with a norm, plus a randomized rotation that makes the
//! estimator unbiased with a known sub-Gaussian error tail.  That tail is what
//! lets a scan carry a *calibrated lower bound* per candidate — the bound in
//! `agentvec/scan.rs` that prunes the candidate set before any heap rerank.
//!
//! * [`rabitq`] — the quantizer, its estimator and the exact-distance plumbing;
//! * [`rabitq_fastscan`] — the SIMD scan over 1-bit / 2-bit codes.

pub mod rabitq;
pub mod rabitq_fastscan;

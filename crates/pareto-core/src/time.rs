//! Shared timestamp formatting.
//!
//! Every engine module writes the same shape SQLite's
//! `strftime('%Y-%m-%dT%H:%M:%fZ','now')` produces. The constant lives here,
//! not in `auth`, so engine modules do not depend on a gateway module for a
//! format string (ADR 0008 §7; SPLIT_PLAN.md §1.3 step 1).

/// Timestamp format shared with SQLite's `strftime('%Y-%m-%dT%H:%M:%fZ','now')`.
pub const TS_FMT: &str = "%Y-%m-%dT%H:%M:%S%.3fZ";

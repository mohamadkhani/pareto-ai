//! Benchmark sync and quality override responses.

use serde::Serialize;
use utoipa::ToSchema;

/// What one benchmark import run changed.
#[derive(Debug, Serialize, ToSchema)]
pub struct ImportOutcomeView {
    pub inserted: usize,
    pub updated: usize,
    pub unchanged: usize,
    /// Entries whose model matched no catalog model.
    pub skipped_unknown_model: usize,
}

/// Per-source counts of one sync.
#[derive(Debug, Serialize, ToSchema)]
pub struct BenchmarkSyncCountsView {
    /// Source entries the import could use.
    pub published: usize,
    /// Catalog models that received a benchmark row (one row per model; a
    /// hint can attach to several models of the same normalized identity).
    pub matched: usize,
    /// Same value as `matched`, named for the model-level contract.
    pub matched_models: usize,
    /// Source entries that resolved to at least one model.
    pub matched_hints: usize,
    pub skipped_unknown: usize,
    /// Entries naming several distinct models (never guessed). Duplicate
    /// entries for one model keep the better rank and are not counted here.
    pub ambiguous: usize,
    /// Pages that failed after every retry before the source aborted.
    pub failed_pages: usize,
    pub inserted: usize,
    pub updated: usize,
    pub unchanged: usize,
}

/// One source's result in a sync response.
#[derive(Debug, Serialize, ToSchema)]
pub struct BenchmarkSyncResultView {
    pub source: String,
    /// `success` or `error`.
    pub status: String,
    pub dry_run: bool,
    pub counts: BenchmarkSyncCountsView,
    pub started_at: String,
    pub finished_at: String,
    pub duration_ms: i64,
    /// The attribution URL stored on this source's rows.
    pub source_url: String,
    pub error: Option<String>,
}

/// The sync response: one result per requested source.
#[derive(Debug, Serialize, ToSchema)]
pub struct BenchmarkSyncResponse {
    pub dry_run: bool,
    pub results: Vec<BenchmarkSyncResultView>,
}

/// One recorded benchmark sync run, as shown by the status endpoint.
#[derive(Debug, Serialize, ToSchema)]
pub struct BenchmarkSyncRunView {
    pub id: String,
    pub source: String,
    pub status: String,
    pub started_at: String,
    pub finished_at: String,
    pub duration_ms: i64,
    pub published: i64,
    pub matched: i64,
    pub matched_models: i64,
    pub matched_hints: i64,
    pub skipped_unknown: i64,
    pub ambiguous: i64,
    pub failed_pages: i64,
    pub inserted: i64,
    pub updated: i64,
    pub unchanged: i64,
    pub source_url: Option<String>,
    pub error: Option<String>,
}

/// One source's last-run status. The scalar fields mirror `last_run` at the
/// top level so the Models toolbar can read one object per source; `last_run`
/// keeps the full run row for a detail view.
#[derive(Debug, Serialize, ToSchema)]
pub struct BenchmarkSourceStatusView {
    pub source: String,
    pub license: String,
    /// The attribution URL the UI shows next to the scores.
    pub attribution_url: String,
    /// Whether the last success is inside the 5 h TTL.
    pub fresh: bool,
    /// `success`, `error`, or `never` before the first run.
    pub status: String,
    pub counts: Option<BenchmarkSyncCountsView>,
    pub error: Option<String>,
    pub finished_at: Option<String>,
    /// The last run's stored attribution URL (the source's for `never`).
    pub source_url: Option<String>,
    pub last_run: Option<BenchmarkSyncRunView>,
}

/// `GET /api/benchmarks/sync/status`.
#[derive(Debug, Serialize, ToSchema)]
pub struct BenchmarkSyncStatusView {
    pub ttl_hours: i64,
    pub sources: Vec<BenchmarkSourceStatusView>,
}

/// The stored quality override.
#[derive(Debug, Serialize, ToSchema)]
pub struct QualityOverrideView {
    pub model_id: String,
    pub score: f64,
}

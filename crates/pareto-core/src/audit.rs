//! The audit seam: engine mutations hand their audit row to a host-owned sink.
//!
//! `audit_log` is a gateway table (ADR 0008 §5): it exists in the gateway
//! database and, with a different shape, in liria's. The engine therefore
//! cannot own the table. Every engine mutation already receives an [`Actor`]
//! for attribution; that actor also carries the host's sink, so the audit row
//! is written in the mutation's own transaction and a change and its audit
//! entry still commit together.
//!
//! `pareto_gateway::audit::SqliteAudit` is the gateway implementation; liria writes its
//! own `catalog_audit_log`. [`NullAudit`] exists for engine-only tests and for
//! hosts that audit at their HTTP edge; it is never a production default,
//! because [`Actor`](crate::catalog::Actor) has no `Default` and every
//! construction site names its sink explicitly.

use async_trait::async_trait;

/// One audit row, independent of the table that stores it.
#[derive(Debug, Clone, Copy)]
pub struct AuditEvent<'a> {
    /// The account that acted; `None` for engine jobs with no caller.
    pub actor_id: Option<&'a str>,
    /// Stable action name, e.g. `provider.create`.
    pub action: &'a str,
    /// The kind of entity changed, e.g. `provider`.
    pub target_type: Option<&'a str>,
    /// The changed entity's id.
    pub target_id: Option<&'a str>,
    /// Serialized detail JSON, already encoded by the caller.
    pub detail_json: Option<&'a str>,
    /// The attributed client address.
    pub ip: Option<&'a str>,
}

#[derive(Debug, thiserror::Error)]
pub enum AuditError {
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("{0}")]
    Other(String),
}

/// Writes one [`AuditEvent`] inside the mutation's transaction.
///
/// The connection is the same one that holds the change, so the host decides
/// whether the row commits with the mutation (the gateway and liria both do).
#[async_trait]
pub trait AuditSink: Send + Sync {
    async fn record(
        &self,
        conn: &mut sqlx::SqliteConnection,
        event: &AuditEvent<'_>,
    ) -> Result<(), AuditError>;
}

/// A sink that records nothing.
///
/// For engine-only schemas (no `audit_log` table) and for tests that do not
/// assert audit rows. A host that audits at its own edge uses it deliberately;
/// the gateway never does, because that would lose admin audit rows.
pub struct NullAudit;

#[async_trait]
impl AuditSink for NullAudit {
    async fn record(
        &self,
        _conn: &mut sqlx::SqliteConnection,
        _event: &AuditEvent<'_>,
    ) -> Result<(), AuditError> {
        Ok(())
    }
}

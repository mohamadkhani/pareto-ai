//! The gateway's [`AuditSink`](pareto_core::audit::AuditSink).
//!
//! It keeps writing the gateway's `audit_log` table byte for byte as before
//! the engine/gateway split: one row inside the mutation's transaction, with
//! `insecure` derived from `users.is_placeholder` for the local-operator
//! placeholder (ADR 0008 §5). Liria installs its own sink writing
//! `catalog_audit_log`; the engine only knows the trait.

use crate::auth::AuthError;
use async_trait::async_trait;
use pareto_core::audit::{AuditError, AuditEvent, AuditSink};
use sqlx::SqliteConnection;

pub struct SqliteAudit;

#[async_trait]
impl AuditSink for SqliteAudit {
    async fn record(
        &self,
        conn: &mut SqliteConnection,
        event: &AuditEvent<'_>,
    ) -> Result<(), AuditError> {
        crate::auth::audit(
            conn,
            event.actor_id,
            event.action,
            event.target_type,
            event.target_id,
            event.detail_json,
            event.ip,
        )
        .await
        .map_err(|error| match error {
            AuthError::Db(error) => AuditError::Db(error),
            other => AuditError::Other(other.to_string()),
        })
    }
}

#[cfg(test)]
mod tests {
    use pareto_core::audit::{AuditEvent, AuditSink};
    use sqlx::Connection;

    use super::SqliteAudit;

    /// The gateway sink keeps the pre-seam write: one `audit_log` row per
    /// event, with `insecure` taken from `users.is_placeholder`.
    #[tokio::test]
    async fn preserves_the_audit_row_and_the_insecure_flag() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("gateway-audit-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create data dir");
        let path = dir.join("gateway.db");

        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true)
            .foreign_keys(false);
        let mut conn = sqlx::SqliteConnection::connect_with(&options)
            .await
            .expect("open connection");
        crate::db::GATEWAY_MIGRATOR
            .run(&mut conn)
            .await
            .expect("apply the gateway schema");
        sqlx::query(
            "INSERT INTO users \
               (id, email, display_name, password_hash, role, is_active, is_placeholder) \
             VALUES ('placeholder', 'local@localhost', 'Local', 'x', 'admin', 1, 1), \
                    ('real', 'real@example.com', 'Real', 'x', 'admin', 1, 0)",
        )
        .execute(&mut conn)
        .await
        .expect("users");

        for (actor, action) in [("placeholder", "test.insecure"), ("real", "test.real")] {
            SqliteAudit
                .record(
                    &mut conn,
                    &AuditEvent {
                        actor_id: Some(actor),
                        action,
                        target_type: Some("user"),
                        target_id: Some(actor),
                        detail_json: Some("{\"ok\":true}"),
                        ip: Some("127.0.0.1"),
                    },
                )
                .await
                .expect("record");
        }

        let rows: Vec<(Option<String>, String, String, i64)> = sqlx::query_as(
            "SELECT actor_user_id, action, detail_json, insecure FROM audit_log ORDER BY id",
        )
        .fetch_all(&mut conn)
        .await
        .expect("audit rows");
        assert_eq!(
            rows,
            vec![
                (
                    Some("placeholder".to_string()),
                    "test.insecure".to_string(),
                    "{\"ok\":true}".to_string(),
                    1,
                ),
                (
                    Some("real".to_string()),
                    "test.real".to_string(),
                    "{\"ok\":true}".to_string(),
                    0,
                ),
            ],
            "the sink writes the same columns and only marks the placeholder insecure"
        );

        drop(conn);
        std::fs::remove_dir_all(&dir).ok();
    }
}

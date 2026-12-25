//! Gateway database startup: the combined migrator and the opener.
//!
//! The gateway applies the frozen `0001`-`0032` range, its own `5001`+ forward
//! range, and the engine range (`1001`+). The engine owns the pragmas, the
//! file sets, and `open_pool`; this module only wires the ranges together and
//! is the `db::open` the gateway's startup and its tests call (ADR 0008 §4,
//! SPLIT_PLAN.md §4.2).

use std::path::Path;
use std::sync::LazyLock;

use anyhow::{Context, Result};
use sqlx::SqlitePool;
use sqlx::migrate::{MigrateError, Migrator};

use pareto_core::audit::AuditSink;
use pareto_core::db::{GATEWAY_FORWARD_MIGRATOR, LEGACY_MIGRATOR, migrator_for_host};

/// The full gateway schema: `0001`-`0032`, the `5001`+ forward range, and the
/// engine range.
///
/// The gateway owns the eight auth/admin tables; on a database that already ran
/// `0001`-`0032` the engine baseline adds nothing, because every one of its
/// statements is idempotent (ADR 0008 §8).
pub static GATEWAY_MIGRATOR: LazyLock<Migrator> = LazyLock::new(|| {
    migrator_for_host(
        LEGACY_MIGRATOR
            .iter()
            .chain(GATEWAY_FORWARD_MIGRATOR.iter())
            .cloned(),
    )
});

/// The pre-split name for [`GATEWAY_MIGRATOR`]; kept for existing callers.
pub use self::GATEWAY_MIGRATOR as MIGRATOR;

/// Applies every pending migration of the gateway schema to `pool`.
pub async fn migrate(pool: &SqlitePool) -> Result<(), MigrateError> {
    GATEWAY_MIGRATOR.run(pool).await
}

/// Opens (or creates) the gateway database, applies its migrations, and
/// returns a pool.
///
/// `audit` receives the one-time model-merge audit row (if the repair finds
/// duplicates); the gateway passes its `SqliteAudit`.
pub async fn open(path: &Path, audit: &dyn AuditSink) -> Result<SqlitePool> {
    let (pool, _report) = pareto_core::db::open_pool(path, &GATEWAY_MIGRATOR, audit)
        .await
        .with_context(|| format!("opening database {}", path.display()))?;
    Ok(pool)
}

/// Opens the database like [`open`], additionally logging every statement at
/// `TRACE` (the performance harness counts them; see `perf_bench`). Test-only:
/// production never pays for statement logging.
#[cfg(test)]
pub async fn open_logged(path: &Path, audit: &dyn AuditSink) -> Result<SqlitePool> {
    let (pool, _report) = pareto_core::db::open_pool_logged(path, &GATEWAY_MIGRATOR, audit)
        .await
        .with_context(|| format!("opening database {}", path.display()))?;
    Ok(pool)
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use sqlx::Connection;
    use sqlx::migrate::{Migration, Migrator};
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    use super::*;

    use pareto_core::db::{
        ENGINE_MIGRATOR, GATEWAY_FORWARD_MIGRATOR, LEGACY_MIGRATOR, migrator_for_host,
    };

    /// The 27 engine tables (SPLIT_PLAN.md §3.1), in `sqlite_master` order.
    const ENGINE_TABLES: [&str; 27] = [
        "benchmark_sync_runs",
        "benchmarks",
        "breaker_trips",
        "combo_models",
        "combo_sticky_choices",
        "connector_runs",
        "db_meta",
        "model_aliases",
        "model_quality_overrides",
        "model_registry",
        "models",
        "offering_capabilities",
        "offering_tests",
        "offerings",
        "price_sync_runs",
        "prices",
        "provider_connectors",
        "provider_credentials",
        "provider_events",
        "providers",
        "request_logs",
        "settings",
        "telemetry_attempts",
        "telemetry_snapshots",
        "token_mix_profiles",
        "usage_daily",
        "usage_events",
    ];

    /// The eight gateway auth/admin tables (SPLIT_PLAN.md §3.2).
    const GATEWAY_TABLES: [&str; 8] = [
        "api_keys",
        "audit_log",
        "budgets",
        "grants",
        "reservations",
        "sessions",
        "token_caps",
        "users",
    ];

    /// A fresh, empty temporary directory; the test removes it at the end.
    fn temp_dir(prefix: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", pareto_core::ulid::new_id()));
        std::fs::create_dir_all(&dir).expect("create data dir");
        dir
    }

    /// Applies `migrator` to `path` the way [`open_inner`] does: one dedicated
    /// connection with foreign keys off, because a rebuild migration drops a
    /// referenced table.
    async fn apply(path: &Path, migrator: &Migrator) {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .foreign_keys(false);
        let mut connection = sqlx::SqliteConnection::connect_with(&options)
            .await
            .expect("open the migration connection");
        migrator
            .run(&mut connection)
            .await
            .expect("apply the migrations");
    }

    /// Opens a pool (foreign keys on, like production) for assertions.
    async fn read_pool(path: &Path) -> SqlitePool {
        SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(path)
                    .create_if_missing(false),
            )
            .await
            .expect("open the assertion pool")
    }

    async fn table_names(pool: &SqlitePool) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT name FROM sqlite_master \
             WHERE type = 'table' AND name NOT LIKE 'sqlite_%' \
               AND name != '_sqlx_migrations' ORDER BY name",
        )
        .fetch_all(pool)
        .await
        .expect("query tables")
    }

    async fn applied_versions(pool: &SqlitePool) -> Vec<i64> {
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(pool)
            .await
            .expect("query applied migrations")
    }

    /// Every schema object as one line; a rebuild or re-created index changes
    /// the text even when the columns look the same.
    async fn schema_snapshot(pool: &SqlitePool) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT type || ':' || name || ':' || COALESCE(sql, '') FROM sqlite_master \
             WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name",
        )
        .fetch_all(pool)
        .await
        .expect("snapshot sqlite_master")
    }

    #[tokio::test]
    async fn opens_and_migrates_a_fresh_database() {
        let dir =
            std::env::temp_dir().join(format!("gateway-test-{}", pareto_core::ulid::new_id()));
        let pool = open(&dir.join("gateway.db"), &pareto_core::audit::NullAudit)
            .await
            .expect("open database");
        pareto_core::db::ping(&pool)
            .await
            .expect("database answers ping");

        // The documented pragmas (docs/research/06-database-choice.md §4 and
        // docs/research/13-performance.md): WAL, NORMAL, busy timeout.
        let journal: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&pool)
            .await
            .expect("journal_mode");
        assert_eq!(journal, "wal");
        let synchronous: i64 = sqlx::query_scalar("PRAGMA synchronous")
            .fetch_one(&pool)
            .await
            .expect("synchronous");
        assert_eq!(synchronous, 1, "synchronous = NORMAL");
        let busy_timeout: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
            .fetch_one(&pool)
            .await
            .expect("busy_timeout");
        assert_eq!(busy_timeout, 5_000);

        let tables: Vec<String> =
            sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
                .fetch_all(&pool)
                .await
                .expect("query sqlite_master");

        for table in ["settings", "users", "sessions", "audit_log"] {
            assert!(
                tables.contains(&table.to_string()),
                "missing table {table}: {tables:?}"
            );
        }

        let indexes: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .fetch_all(&pool)
        .await
        .expect("query indexes");

        for index in [
            "idx_sessions_token_hash",
            "idx_sessions_user_id",
            "idx_audit_log_occurred_at",
            "idx_audit_log_actor_user_id",
        ] {
            assert!(
                indexes.contains(&index.to_string()),
                "missing index {index}: {indexes:?}"
            );
        }

        std::fs::remove_dir_all(&dir).ok();
    }

    /// The public migrator is the schema contract with liria: a fresh database
    /// receives every embedded migration, and a second run is a no-op.
    #[tokio::test]
    async fn migrate_applies_every_embedded_migration_once() {
        let dir =
            std::env::temp_dir().join(format!("gateway-schema-{}", pareto_core::ulid::new_id()));
        std::fs::create_dir_all(&dir).expect("create data dir");
        let path = dir.join("schema.db");

        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&path)
                    .create_if_missing(true),
            )
            .await
            .expect("open pool");

        // Exercise the crate-root API a host (liria) is expected to call.
        migrate(&pool).await.expect("first migration run");
        let applied: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations")
            .fetch_one(&pool)
            .await
            .expect("count applied migrations");
        assert_eq!(
            applied as usize,
            GATEWAY_MIGRATOR.migrations.len(),
            "every embedded migration is applied"
        );
        assert_eq!(
            applied as usize,
            32 + ENGINE_MIGRATOR.migrations.len() + GATEWAY_FORWARD_MIGRATOR.migrations.len(),
            "32 historical migrations, the engine range, and the forward gateway range"
        );

        migrate(&pool)
            .await
            .expect("second migration run is a no-op");
        let after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations")
            .fetch_one(&pool)
            .await
            .expect("count applied migrations after the second run");
        assert_eq!(after, applied, "a second run applies nothing");

        drop(pool);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Regression for the 0028 rebuild (D71): dropping the referenced
    /// `offerings` table with foreign keys ON cascades the child rows away.
    /// The upgrade path must run migrations with foreign keys off, so a
    /// non-empty database keeps its `prices` and `usage_events` rows and the
    /// rebuilt `offerings` gains the new `route`/`routing_json` columns.
    #[tokio::test]
    async fn upgrading_past_0028_keeps_child_rows() {
        let dir =
            std::env::temp_dir().join(format!("gateway-migrate-{}", pareto_core::ulid::new_id()));
        std::fs::create_dir_all(&dir).expect("create data dir");
        let path = dir.join("gateway.db");

        // Build the database a pre-D71 install has: migrations 0001..0020
        // applied, then the provider/model/offering/price/usage rows the 0028
        // rebuild must preserve. Running the embedded migrations filtered to
        // `<= 20` records the same checksums the real runner then expects.
        // The frozen `0001`-`0032` file set lives in `pareto-core` (one schema
        // owner); clone it and keep only the migrations a pre-D71 install has.
        let mut pre_upgrade = Migrator {
            migrations: Cow::Owned(LEGACY_MIGRATOR.iter().cloned().collect()),
            ..Migrator::DEFAULT
        };
        let subset: Vec<_> = pre_upgrade
            .migrations
            .iter()
            .filter(|migration| migration.version <= 20)
            .cloned()
            .collect();
        pre_upgrade.migrations = std::borrow::Cow::Owned(subset);

        let options = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true);
        let mut connection = sqlx::SqliteConnection::connect_with(&options)
            .await
            .expect("open raw connection");
        pre_upgrade
            .run(&mut connection)
            .await
            .expect("apply migrations 0001..0020");

        let now = "2026-01-01T00:00:00.000Z";
        sqlx::query(
            "INSERT INTO providers (id, name, base_url, enabled, created_at, updated_at) \
             VALUES ('p', 'openrouter', 'https://openrouter.ai/api/v1', 1, ?, ?)",
        )
        .bind(now)
        .bind(now)
        .execute(&mut connection)
        .await
        .expect("provider");
        sqlx::query(
            "INSERT INTO models (id, canonical_name, created_at, updated_at) \
             VALUES ('m', 'openai/gpt-4o', ?, ?)",
        )
        .bind(now)
        .bind(now)
        .execute(&mut connection)
        .await
        .expect("model");
        sqlx::query(
            "INSERT INTO offerings \
               (id, provider_id, model_id, upstream_model_id, enabled, created_at, updated_at) \
             VALUES ('o', 'p', 'm', 'openai/gpt-4o', 1, ?, ?)",
        )
        .bind(now)
        .bind(now)
        .execute(&mut connection)
        .await
        .expect("offering");
        sqlx::query(
            "INSERT INTO prices (id, offering_id, input_per_m, source, created_at, updated_at) \
             VALUES ('pr', 'o', 2.5, 'openrouter', ?, ?)",
        )
        .bind(now)
        .bind(now)
        .execute(&mut connection)
        .await
        .expect("price");
        sqlx::query(
            "INSERT INTO usage_events (request_id, offering_id, occurred_at) \
             VALUES ('req-1', 'o', ?)",
        )
        .bind(now)
        .execute(&mut connection)
        .await
        .expect("usage event");
        drop(connection);

        // Exercise the real production entry point: `open` runs the remaining
        // migrations with foreign keys off (the 0028 rebuild drops the
        // referenced `offerings` table; with foreign keys on the child rows
        // cascade away) and returns a pool whose own connections keep foreign
        // keys on. Reverting `open_inner`'s call site would break this test.
        let pool = open(&path, &pareto_core::audit::NullAudit)
            .await
            .expect("upgrade through the production entry point");

        let prices: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM prices WHERE offering_id = 'o'")
            .fetch_one(&pool)
            .await
            .expect("price count");
        assert_eq!(prices, 1, "the price row survives the offerings rebuild");
        let linked: Option<String> =
            sqlx::query_scalar("SELECT offering_id FROM usage_events WHERE request_id = 'req-1'")
                .fetch_one(&pool)
                .await
                .expect("usage event");
        assert_eq!(
            linked.as_deref(),
            Some("o"),
            "usage_events.offering_id is not nulled by the rebuild"
        );
        let route: Option<String> =
            sqlx::query_scalar("SELECT route FROM offerings WHERE id = 'o'")
                .fetch_one(&pool)
                .await
                .expect("rebuilt offering");
        assert_eq!(
            route.as_deref(),
            Some(""),
            "the copied row keeps an empty route"
        );
        let columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('offerings')")
                .fetch_all(&pool)
                .await
                .expect("offering columns");
        assert!(
            columns.contains(&"route".to_string()),
            "columns: {columns:?}"
        );
        assert!(
            columns.contains(&"routing_json".to_string()),
            "columns: {columns:?}"
        );

        // The pool's own connections enforce foreign keys even though the
        // migration connection did not.
        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&pool)
            .await
            .expect("foreign_keys pragma");
        assert_eq!(foreign_keys, 1, "the pool enforces foreign keys");

        drop(pool);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// The real gateway migrator builds every table and records each migration
    /// once: 32 historical rows, the engine range, and the forward gateway row.
    #[tokio::test]
    async fn gateway_set_builds_the_full_schema() {
        let dir = temp_dir("gateway-full-schema");
        let path = dir.join("gateway.db");
        apply(&path, &GATEWAY_MIGRATOR).await;

        let pool = read_pool(&path).await;
        let tables = table_names(&pool).await;
        assert_eq!(
            tables.len(),
            35,
            "the gateway schema has 27 engine and 8 gateway tables: {tables:?}"
        );
        for table in ENGINE_TABLES.iter().chain(GATEWAY_TABLES.iter()) {
            assert!(
                tables.contains(&table.to_string()),
                "missing table {table}: {tables:?}"
            );
        }
        let versions = applied_versions(&pool).await;
        assert_eq!(
            versions.len(),
            32 + ENGINE_MIGRATOR.migrations.len() + GATEWAY_FORWARD_MIGRATOR.migrations.len(),
            "32 historical migrations, the engine range, and the forward gateway range"
        );
        assert_eq!(
            versions.iter().filter(|version| **version == 1001).count(),
            1,
            "1001 is applied exactly once: {versions:?}"
        );
        assert_eq!(
            versions.iter().filter(|version| **version == 1003).count(),
            1,
            "1003 is applied exactly once: {versions:?}"
        );
        assert_eq!(
            versions.iter().filter(|version| **version == 1004).count(),
            1,
            "1004 is applied exactly once: {versions:?}"
        );
        assert_eq!(
            versions.iter().filter(|version| **version == 1005).count(),
            1,
            "1005 is applied exactly once: {versions:?}"
        );
        assert_eq!(
            versions.iter().filter(|version| **version == 1006).count(),
            1,
            "1006 is applied exactly once: {versions:?}"
        );
        assert_eq!(
            versions.iter().filter(|version| **version == 1007).count(),
            1,
            "1007 is applied exactly once: {versions:?}"
        );
        assert_eq!(
            versions.iter().filter(|version| **version == 1008).count(),
            1,
            "1008 is applied exactly once: {versions:?}"
        );
        assert_eq!(
            versions.iter().filter(|version| **version == 5001).count(),
            1,
            "5001 is applied exactly once: {versions:?}"
        );

        drop(pool);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// An existing `0001`-`0032` database gains the baseline row and no schema
    /// change: every `1001` statement is a no-op there (ADR 0008 §8). The 5001
    /// forward range then rebuilds `grants`, and an upgraded database matches a
    /// fresh one.
    #[tokio::test]
    async fn engine_baseline_is_a_noop_on_a_legacy_database() {
        let dir = temp_dir("engine-noop");
        let path = dir.join("gateway.db");
        apply(&path, &LEGACY_MIGRATOR).await;

        let (before_schema, before_versions) = {
            let pool = read_pool(&path).await;
            let snapshot = schema_snapshot(&pool).await;
            let versions = applied_versions(&pool).await;
            drop(pool);
            (snapshot, versions)
        };
        assert_eq!(before_versions.len(), 32, "the pre-split gateway set");

        // Only the engine baseline (`1001`): it must leave the frozen schema as
        // it was. Later engine refinements are applied by the same range, so
        // they are excluded here to keep testing the baseline in isolation.
        // `migrator_for_host` sets `ignore_missing`, as the real host does.
        let baseline = Migrator {
            migrations: Cow::Owned(
                ENGINE_MIGRATOR
                    .iter()
                    .filter(|migration| migration.version == 1001)
                    .cloned()
                    .collect(),
            ),
            ..Migrator::DEFAULT
        };
        let mut baseline = baseline;
        baseline.set_ignore_missing(true);
        apply(&path, &baseline).await;

        let pool = read_pool(&path).await;
        assert_eq!(
            schema_snapshot(&pool).await,
            before_schema,
            "sqlite_master is unchanged after the baseline"
        );
        let after_versions = applied_versions(&pool).await;
        assert_eq!(after_versions.len(), 33, "only the baseline row is added");
        assert_eq!(
            &after_versions[..32],
            &before_versions[..],
            "the historical rows keep their versions and order"
        );
        assert_eq!(after_versions[32], 1001, "the new row is the baseline");
        drop(pool);

        // The forward range then upgrades the schema; a fresh gateway database
        // ends with the same sqlite_master.
        let forward = migrator_for_host(GATEWAY_FORWARD_MIGRATOR.iter().cloned());
        apply(&path, &forward).await;
        let upgraded_schema = {
            let pool = read_pool(&path).await;
            let snapshot = schema_snapshot(&pool).await;
            drop(pool);
            snapshot
        };
        let fresh_path = dir.join("fresh.db");
        apply(&fresh_path, &GATEWAY_MIGRATOR).await;
        let fresh = read_pool(&fresh_path).await;
        assert_eq!(
            schema_snapshot(&fresh).await,
            upgraded_schema,
            "a fresh gateway database has the same schema as the upgraded one"
        );
        drop(fresh);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// The real upgrade order: a released gateway database already has the
    /// `5001` forward row, and the engine range (`1001`-`1006`) arrives later
    /// with lower versions. `sqlx` must still apply it, and the reported-cost
    /// columns must exist.
    #[tokio::test]
    async fn engine_range_applies_after_the_forward_range() {
        let dir = temp_dir("engine-after-forward");
        let path = dir.join("gateway.db");

        let mut pre_engine: Vec<Migration> = LEGACY_MIGRATOR
            .iter()
            .chain(GATEWAY_FORWARD_MIGRATOR.iter())
            .cloned()
            .collect();
        pre_engine.sort_by_key(|migration| migration.version);
        let pre_engine = Migrator {
            migrations: Cow::Owned(pre_engine),
            ..Migrator::DEFAULT
        };
        apply(&path, &pre_engine).await;

        let before = {
            let pool = read_pool(&path).await;
            let versions = applied_versions(&pool).await;
            drop(pool);
            versions
        };
        assert_eq!(before.len(), 33, "32 historical + the 5001 forward row");
        assert!(before.contains(&5001));
        assert!(
            !before.contains(&1001),
            "the engine range is not applied yet"
        );

        apply(&path, &migrator_for_host(std::iter::empty())).await;

        let pool = read_pool(&path).await;
        let after = applied_versions(&pool).await;
        assert!(
            after.contains(&1001)
                && after.contains(&1003)
                && after.contains(&1004)
                && after.contains(&1005)
                && after.contains(&1006),
            "the engine rows are appended below the highest applied version: {after:?}"
        );
        assert!(after.contains(&5001), "the forward row is not re-run");
        for (table, columns) in [
            ("usage_events", &["reported_cost_usd"][..]),
            (
                "usage_daily",
                &["reported_cost_usd", "reported_cost_requests"][..],
            ),
        ] {
            let names: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info(?1)")
                .bind(table)
                .fetch_all(&pool)
                .await
                .expect("table columns");
            for column in columns {
                assert!(
                    names.contains(&column.to_string()),
                    "{table} gained {column}: {names:?}"
                );
            }
        }
        drop(pool);

        std::fs::remove_dir_all(&dir).ok();
    }
}

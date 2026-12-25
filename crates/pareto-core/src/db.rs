//! Engine SQLite connection pool, migrations, and open boundary.
//!
//! One file, WAL mode, foreign keys on. The engine owns the pragmas, the
//! engine range (`1001`+), and the `open_pool` entry point a host calls. The
//! gateway's own startup (its combined migrator and `open`) lives in
//! `pareto_gateway::db`; this module still embeds the frozen `0001`-`0032`
//! and `5001`+ file sets so every host opens one schema definition, and
//! exposes them for the gateway to merge (ADR 0008 §4).

use anyhow::Result;
use sqlx::migrate::{Migration, Migrator};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{Connection, SqlitePool};
use std::borrow::Cow;
use std::path::Path;

use crate::audit::AuditSink;
use crate::catalog::MergeReport;
use crate::engine::EngineError;

/// The historical gateway migrations, `0001`-`0032`, frozen.
///
/// sqlx verifies the checksum of every applied file, so these are never
/// edited; a gateway-only schema change after the split goes into the `5001`+
/// range instead (ADR 0008 §7).
pub static LEGACY_MIGRATOR: Migrator = sqlx::migrate!("./migrations");

/// The engine migrations, `1001`+.
///
/// `1001` is the squashed engine baseline: the 25 engine tables in their final
/// shape, without the five `users` foreign keys a gateway database has. Liria
/// applies this set plus its own `2001`+ range and never the eight gateway
/// auth/admin tables.
pub static ENGINE_MIGRATOR: Migrator = sqlx::migrate!("./migrations-engine");

/// Gateway-only forward migrations, `5001`+ (ADR 0008 §7).
///
/// A gateway schema change after the split never edits `0001`-`0032`; it lands
/// here so the frozen checksums stay valid.
pub static GATEWAY_FORWARD_MIGRATOR: Migrator = sqlx::migrate!("./migrations-forward");

/// Merges the engine migrations with a host's own set.
///
/// `sqlx::migrate!` sorts one directory by version, but `Migrator::run` applies
/// the slice in order, so the merged list is sorted here. `ignore_missing` is
/// on because `_sqlx_migrations` is one table shared by every host: a row
/// recorded by another host's range must not stop startup (ADR 0008,
/// SPLIT_PLAN.md §4.2). It suppresses `VersionMissing` only; it does not make a
/// duplicate `CREATE TABLE` safe, so each host still applies a superset of its
/// own schema.
pub fn migrator_for_host(host: impl IntoIterator<Item = Migration>) -> Migrator {
    let mut migrations: Vec<Migration> = ENGINE_MIGRATOR.iter().cloned().collect();
    migrations.extend(host);
    migrations.sort_by_key(|migration| migration.version);

    let mut migrator = Migrator {
        migrations: Cow::Owned(migrations),
        ..Migrator::DEFAULT
    };
    migrator.set_ignore_missing(true);
    migrator
}

/// Opens (or creates) the engine database.
///
/// This is the engine boundary a host (the gateway, liria) calls: it applies
/// the host's own `migrator` with foreign keys off for table rebuilds, runs the
/// documented engine repairs, and returns the pool plus the model-merge report
/// so the host can repoint any of its own references in the same startup.
///
/// `audit` receives the one-time model-merge audit row (if the repair finds
/// duplicates). The gateway passes its `SqliteAudit`; an engine-only host
/// passes its own sink.
pub async fn open_pool(
    path: &Path,
    migrator: &Migrator,
    audit: &dyn AuditSink,
) -> Result<(SqlitePool, MergeReport), EngineError> {
    open_inner(path, migrator, false, audit).await
}

/// Opens the engine database like [`open_pool`], additionally logging every
/// SQL statement at `TRACE` (the gateway's performance harness counts them).
#[cfg(any(test, feature = "test-support"))]
pub async fn open_pool_logged(
    path: &Path,
    migrator: &Migrator,
    audit: &dyn AuditSink,
) -> Result<(SqlitePool, MergeReport), EngineError> {
    open_inner(path, migrator, true, audit).await
}

async fn open_inner(
    path: &Path,
    migrator: &Migrator,
    log_statements: bool,
    audit: &dyn AuditSink,
) -> Result<(SqlitePool, MergeReport), EngineError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| EngineError::DataDir {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    let mut options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
        // Documented in docs/research/06-database-choice.md §4: WAL with
        // `synchronous = NORMAL` survives a process crash; a machine power
        // loss may lose the newest commits (usage data only, never
        // corruption). Without this, SQLite stays at its default FULL and
        // fsyncs every write commit — three commits per chat request
        // (auth `last_used_at`, reservation, settlement), measured at
        // ~0.33 ms per fsync on NVMe.
        .synchronous(sqlx::sqlite::SqliteSynchronous::Normal)
        .foreign_keys(true)
        .busy_timeout(std::time::Duration::from_secs(5));
    if log_statements {
        use sqlx::ConnectOptions;
        options = options.log_statements(log::LevelFilter::Trace);
    }

    // Migrations run on a dedicated connection with foreign keys OFF. SQLite
    // cannot drop a table-level constraint, so a rebuild (e.g. 0028 widening
    // the `UNIQUE` on `offerings`) must create a new table, copy, drop the old
    // one, and rename. `DROP TABLE` runs an implicit DELETE, so with foreign
    // keys ON the child rows of `offerings` (`prices`, `usage_events`,
    // `telemetry_attempts`, combo members, ...) cascade away. `PRAGMA
    // foreign_keys` cannot be toggled inside the transaction `Migrator::apply`
    // always opens, so the connection itself must start with it off; the
    // pool's own connections keep it ON (see the `foreign_keys(true)` above).
    let migration_options = options.clone().foreign_keys(false);
    run_migrations(&migration_options, migrator).await?;

    let pool = SqlitePoolOptions::new()
        .max_connections(8)
        .connect_with(options)
        .await?;

    // One-time data repair that pure SQL cannot express: the strict catalog
    // identity is computed in Rust. It is guarded by a `db_meta` key and is a
    // no-op on a fresh database, so it belongs to the migration boundary.
    let report = crate::catalog::repair_duplicate_models(&pool, audit)
        .await
        .map_err(|error| EngineError::Repair(error.to_string()))?;
    crate::connectors::migrate_pointer_fields(&pool).await?;

    Ok((pool, report))
}

/// Applies every pending migration on one fresh connection.
///
/// The connection is built from `options`, so the caller decides the foreign
/// keys state: [`open_inner`] passes them off (a rebuild drops a referenced
/// table; see the comment there). `migrator` is the host's set (the gateway's
/// frozen `0001`-`0032` plus the `5001`+ forward range and the engine range, or
/// liria's combined set). Failure mode: any connection or migration error.
async fn run_migrations(
    options: &SqliteConnectOptions,
    migrator: &Migrator,
) -> Result<(), EngineError> {
    let mut connection = sqlx::SqliteConnection::connect_with(options).await?;
    // The migration files live in this crate so every host (the gateway
    // binary, tests, and liria) opens the same schema from one owner per range.
    let result = migrator
        .run(&mut connection)
        .await
        .map_err(EngineError::from);
    drop(connection);
    result
}

/// Cheap liveness probe used by the health endpoint.
pub async fn ping(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query_scalar::<_, i64>("SELECT 1")
        .fetch_one(pool)
        .await
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// The five engine columns whose gateway schema carries
    /// `REFERENCES users (id) ON DELETE SET NULL` (SPLIT_PLAN.md §3.4).
    const USERS_FOREIGN_KEYS: [(&str, &str); 5] = [
        ("model_quality_overrides", "updated_by"),
        ("prices", "updated_by"),
        ("provider_connectors", "updated_by"),
        ("provider_credentials", "balance_updated_by"),
        ("usage_events", "user_id"),
    ];

    /// A fresh, empty temporary directory; the test removes it at the end.
    fn temp_dir(prefix: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", crate::ulid::new_id()));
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

    /// One line per column: `cid:name:type:notnull:default:pk`.
    async fn columns(pool: &SqlitePool, table: &str) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT cid || ':' || name || ':' || type || ':' || \"notnull\" || ':' || \
                    COALESCE(dflt_value, '') || ':' || pk \
             FROM pragma_table_info(?1)",
        )
        .bind(table)
        .fetch_all(pool)
        .await
        .unwrap_or_else(|error| panic!("table_info for {table}: {error}"))
    }

    /// The non-automatic indexes of one table.
    async fn index_names(pool: &SqlitePool, table: &str) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT name FROM sqlite_master \
             WHERE type = 'index' AND tbl_name = ?1 AND sql IS NOT NULL ORDER BY name",
        )
        .bind(table)
        .fetch_all(pool)
        .await
        .expect("query indexes")
    }

    /// `(referenced table, referencing column)` pairs of one table.
    async fn foreign_keys(pool: &SqlitePool, table: &str) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT \"table\", \"from\" FROM pragma_foreign_key_list(?1) \
             ORDER BY \"table\", \"from\"",
        )
        .bind(table)
        .fetch_all(pool)
        .await
        .expect("query foreign keys")
    }

    #[tokio::test]
    async fn engine_schema_applies_alone() {
        let dir = temp_dir("engine-schema");
        let path = dir.join("engine.db");
        apply(&path, &ENGINE_MIGRATOR).await;

        let pool = read_pool(&path).await;
        let tables = table_names(&pool).await;
        let expected: Vec<String> = ENGINE_TABLES.iter().map(|name| name.to_string()).collect();
        assert_eq!(
            tables, expected,
            "the engine schema is the 27 engine tables"
        );
        for gateway_table in GATEWAY_TABLES {
            assert!(
                !tables.contains(&gateway_table.to_string()),
                "the engine schema must not create {gateway_table}: {tables:?}"
            );
        }
        let versions = applied_versions(&pool).await;
        assert_eq!(
            versions.first(),
            Some(&1001),
            "the engine range starts at the baseline: {versions:?}"
        );
        assert_eq!(
            versions.last(),
            Some(&1008),
            "the engine range ends at the newest refinement: {versions:?}"
        );
        assert!(
            versions.contains(&1004) && versions.contains(&1005),
            "the reported-cost and alias-owner migrations are applied: {versions:?}"
        );
        assert!(
            versions.contains(&1006),
            "the credential attribution migration is applied: {versions:?}"
        );
        assert!(
            versions.contains(&1007),
            "the offering-test migration is applied: {versions:?}"
        );
        assert!(
            versions.contains(&1008),
            "the provider reported-cost migration is applied: {versions:?}"
        );
        assert!(
            versions
                .iter()
                .all(|version| (1001..2001).contains(version)),
            "only the engine range is applied: {versions:?}"
        );

        drop(pool);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A gateway database applies the frozen `0001`-`0032` range, its `5001`+
    /// forward range, and the current engine range; the engine-only database
    /// must carry the same engine tables and columns.
    #[tokio::test]
    async fn engine_and_gateway_schemas_agree() {
        let dir = temp_dir("engine-parity");
        let gateway_path = dir.join("gateway.db");
        let engine_path = dir.join("engine.db");
        let gateway_migrator = migrator_for_host(
            LEGACY_MIGRATOR
                .iter()
                .chain(GATEWAY_FORWARD_MIGRATOR.iter())
                .cloned(),
        );
        apply(&gateway_path, &gateway_migrator).await;
        apply(&engine_path, &ENGINE_MIGRATOR).await;
        let gateway = read_pool(&gateway_path).await;
        let engine = read_pool(&engine_path).await;

        for table in ENGINE_TABLES {
            assert_eq!(
                columns(&engine, table).await,
                columns(&gateway, table).await,
                "columns differ for {table}"
            );
            assert_eq!(
                index_names(&engine, table).await,
                index_names(&gateway, table).await,
                "indexes differ for {table}"
            );

            let gateway_fks = foreign_keys(&gateway, table).await;
            let engine_fks = foreign_keys(&engine, table).await;
            assert!(
                engine_fks
                    .iter()
                    .all(|foreign_key| gateway_fks.contains(foreign_key)),
                "the engine schema kept a foreign key the gateway lacks on {table}: \
                 gateway={gateway_fks:?} engine={engine_fks:?}"
            );
            let removed: Vec<(String, String)> = gateway_fks
                .iter()
                .filter(|foreign_key| !engine_fks.contains(foreign_key))
                .cloned()
                .collect();
            let expected: Vec<(String, String)> = USERS_FOREIGN_KEYS
                .iter()
                .filter(|(owner, _)| *owner == table)
                .map(|(_, column)| ("users".to_string(), column.to_string()))
                .collect();
            assert_eq!(
                removed, expected,
                "the only foreign key removed from {table} is its users reference"
            );
        }

        drop(gateway);
        drop(engine);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Version ranges are disjoint, so `_sqlx_migrations` never has two owners
    /// for one version (SPLIT_PLAN.md §4.4).
    #[test]
    fn migration_ranges_are_disjoint() {
        let legacy: Vec<i64> = LEGACY_MIGRATOR
            .iter()
            .map(|migration| migration.version)
            .collect();
        let engine: Vec<i64> = ENGINE_MIGRATOR
            .iter()
            .map(|migration| migration.version)
            .collect();
        let forward: Vec<i64> = GATEWAY_FORWARD_MIGRATOR
            .iter()
            .map(|migration| migration.version)
            .collect();

        assert_eq!(legacy.len(), 32, "the frozen gateway range is 0001-0032");
        assert_eq!(legacy.first(), Some(&1), "the gateway range starts at 0001");
        assert_eq!(legacy.last(), Some(&32), "the gateway range ends at 0032");
        assert!(
            engine.iter().all(|version| (1001..2001).contains(version)),
            "the engine range lives in 1001-2000: {engine:?}"
        );
        assert!(
            forward.iter().all(|version| (5001..6001).contains(version)),
            "the forward gateway range lives in 5001-6000: {forward:?}"
        );

        let legacy_last = *legacy.last().expect("the gateway range is not empty");
        let engine_first = *engine.first().expect("the engine range is not empty");
        let engine_last = *engine.last().expect("the engine range is not empty");
        let forward_first = *forward
            .first()
            .expect("the forward gateway range is not empty");
        let forward_last = *forward
            .last()
            .expect("the forward gateway range is not empty");
        assert!(
            legacy_last < engine_first,
            "max(gateway 0001-0032) < min(engine)"
        );
        assert!(
            legacy_last < forward_first,
            "max(gateway 0001-0032) < min(gateway-forward)"
        );
        // The other two ranges live in other repositories: liria renumbers its
        // 0001-0008 to 2001-2008, and the gateway's forward range starts at
        // 5001 (ADR 0008 §7). Only their starts can be checked from here.
        assert!(engine_last < 2001, "max(engine) < min(liria)");
        assert!(
            engine_last < forward_first,
            "max(engine) < min(gateway-forward)"
        );
        assert!(forward_last < 6001, "max(gateway-forward) < 6001");

        // `Migrator::run` applies the slice in order, so the merged gateway set
        // must be sorted and free of duplicate versions.
        let merged: Vec<i64> = migrator_for_host(
            LEGACY_MIGRATOR
                .iter()
                .chain(GATEWAY_FORWARD_MIGRATOR.iter())
                .cloned(),
        )
        .iter()
        .map(|migration| migration.version)
        .collect();
        assert!(
            merged.windows(2).all(|pair| pair[0] < pair[1]),
            "the merged gateway set is sorted and unique: {merged:?}"
        );
    }
}

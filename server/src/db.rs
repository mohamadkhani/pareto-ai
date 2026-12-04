//! SQLite connection pool and migrations.
//!
//! One file, WAL mode, foreign keys on. The pool is created at startup and
//! passed to routes; opening the database creates the data directory when it
//! does not exist yet.

use std::path::Path;

use anyhow::{Context, Result};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{Connection, SqlitePool};

/// Opens (or creates) the database, applies migrations, and returns a pool.
pub async fn open(path: &Path) -> Result<SqlitePool> {
    open_inner(path, false).await
}

/// Opens the database like [`open`], additionally logging every statement at
/// `TRACE` (the performance harness counts them; see `perf_bench`). Test-only:
/// production never pays for statement logging.
#[cfg(test)]
pub async fn open_logged(path: &Path) -> Result<SqlitePool> {
    open_inner(path, true).await
}

async fn open_inner(path: &Path, log_statements: bool) -> Result<SqlitePool> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating data directory {}", parent.display()))?;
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
    run_migrations(&migration_options)
        .await
        .with_context(|| format!("opening database {}", path.display()))?;

    let pool = SqlitePoolOptions::new()
        .max_connections(8)
        .connect_with(options)
        .await
        .with_context(|| format!("opening database {}", path.display()))?;

    // One-time data repair that pure SQL cannot express: the strict catalog
    // identity is computed in Rust. It is guarded by a `db_meta` key and is a
    // no-op on a fresh database, so it belongs to the migration boundary.
    crate::catalog::repair_duplicate_models(&pool)
        .await
        .context("repairing duplicate catalog models")?;
    crate::connectors::migrate_pointer_fields(&pool)
        .await
        .context("rewriting connector fields to expression syntax")?;

    Ok(pool)
}

/// Applies every pending migration on one fresh connection.
///
/// The connection is built from `options`, so the caller decides the foreign
/// keys state: [`open_inner`] passes them off (a rebuild drops a referenced
/// table; see the comment there). Failure mode: any connection or migration
/// error, wrapped by the caller.
async fn run_migrations(options: &SqliteConnectOptions) -> Result<()> {
    let mut connection = sqlx::SqliteConnection::connect_with(options)
        .await
        .context("opening the migration connection")?;
    let migrator = sqlx::migrate!("./migrations");
    let result = async {
        migrator
            .run(&mut connection)
            .await
            .context("running migrations")
    }
    .await;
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

    #[tokio::test]
    async fn opens_and_migrates_a_fresh_database() {
        let dir = std::env::temp_dir().join(format!("gateway-test-{}", crate::ulid::new_id()));
        let pool = open(&dir.join("gateway.db")).await.expect("open database");
        ping(&pool).await.expect("database answers ping");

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

    /// Regression for the 0028 rebuild (D71): dropping the referenced
    /// `offerings` table with foreign keys ON cascades the child rows away.
    /// The upgrade path must run migrations with foreign keys off, so a
    /// non-empty database keeps its `prices` and `usage_events` rows and the
    /// rebuilt `offerings` gains the new `route`/`routing_json` columns.
    #[tokio::test]
    async fn upgrading_past_0028_keeps_child_rows() {
        let dir = std::env::temp_dir().join(format!("gateway-migrate-{}", crate::ulid::new_id()));
        std::fs::create_dir_all(&dir).expect("create data dir");
        let path = dir.join("gateway.db");

        // Build the database a pre-D71 install has: migrations 0001..0020
        // applied, then the provider/model/offering/price/usage rows the 0028
        // rebuild must preserve. Running the embedded migrations filtered to
        // `<= 20` records the same checksums the real runner then expects.
        let mut pre_upgrade = sqlx::migrate!("./migrations");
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
        let pool = open(&path)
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

    /// Regression for the duplicate-collapse added to the 0028 rebuild: a
    /// database that somehow holds two offerings with the same
    /// `(provider_id, upstream_model_id)` (a manual restore, an out-of-band
    /// edit, a pre-release build — the released schema has always carried
    /// `UNIQUE (provider_id, upstream_model_id)`) used to abort the copy with a
    /// UNIQUE violation and wedge the gateway at this migration on every boot.
    /// The rebuild keeps the oldest offering and repoints the dropped row's
    /// children at it: keeper-wins where the child has its own unique key, a
    /// plain repoint otherwise.
    #[tokio::test]
    async fn upgrading_past_0028_collapses_duplicate_offerings() {
        let dir = std::env::temp_dir().join(format!("gateway-dedupe-{}", crate::ulid::new_id()));
        std::fs::create_dir_all(&dir).expect("create data dir");
        let path = dir.join("gateway.db");

        // Build the database a pre-0028 install has: migrations 0001..0027
        // applied (so every child table 0028 repoints already exists), then
        // strip the old UNIQUE and seed a duplicate — the anomalous state.
        let mut pre_upgrade = sqlx::migrate!("./migrations");
        let subset: Vec<_> = pre_upgrade
            .migrations
            .iter()
            .filter(|migration| migration.version <= 27)
            .cloned()
            .collect();
        pre_upgrade.migrations = std::borrow::Cow::Owned(subset);

        let options = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true)
            .foreign_keys(false);
        let mut connection = sqlx::SqliteConnection::connect_with(&options)
            .await
            .expect("open raw connection");
        pre_upgrade
            .run(&mut connection)
            .await
            .expect("apply migrations 0001..0027");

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
             VALUES ('m1', 'openai/gpt-4o', ?, ?), \
                    ('m2', 'openai/gpt-4o-2024', ?, ?), \
                    ('m3', 'openai/gpt-4o-2024-05', ?, ?)",
        )
        .bind(now)
        .bind(now)
        .bind(now)
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(&mut connection)
        .await
        .expect("models");

        // Rebuild `offerings` without the UNIQUE so the duplicate can exist,
        // exactly the field anomaly 0028 must now tolerate. Foreign keys are
        // off on this raw connection, so the child rows survive the drop.
        sqlx::query("CREATE TABLE offerings_old AS SELECT * FROM offerings")
            .execute(&mut connection)
            .await
            .expect("snapshot offerings");
        sqlx::query("DROP TABLE offerings")
            .execute(&mut connection)
            .await
            .expect("drop offerings");
        sqlx::query(
            "CREATE TABLE offerings (\
                id TEXT PRIMARY KEY,\
                provider_id TEXT NOT NULL REFERENCES providers (id) ON DELETE CASCADE,\
                model_id TEXT NOT NULL REFERENCES models (id) ON DELETE CASCADE,\
                upstream_model_id TEXT NOT NULL,\
                context_override INTEGER,\
                max_output_override INTEGER,\
                enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),\
                headers_json TEXT,\
                created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),\
                updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))\
            )",
        )
        .execute(&mut connection)
        .await
        .expect("recreate offerings without unique");
        sqlx::query("INSERT INTO offerings SELECT * FROM offerings_old")
            .execute(&mut connection)
            .await
            .expect("restore offerings");
        sqlx::query("DROP TABLE offerings_old")
            .execute(&mut connection)
            .await
            .expect("drop snapshot");

        // Keeper `o1` is the oldest; `o2` and `o3` are duplicates in the same
        // (provider, upstream) group. The keeper has no price and no snapshot,
        // while both duplicates do — the exact shape that made the first cut of
        // this migration collide on `telemetry_snapshots`. The keeper does have
        // a `manual` capability, so the duplicate's colliding claim is dropped.
        sqlx::query(
            "INSERT INTO offerings \
               (id, provider_id, model_id, upstream_model_id, enabled, created_at, updated_at) \
             VALUES ('o1', 'p', 'm1', 'openai/gpt-4o', 1, ?, ?), \
                    ('o2', 'p', 'm2', 'openai/gpt-4o', 1, ?, ?), \
                    ('o3', 'p', 'm3', 'openai/gpt-4o', 1, ?, ?)",
        )
        .bind(now)
        .bind(now)
        .bind("2026-02-01T00:00:00.000Z")
        .bind("2026-02-01T00:00:00.000Z")
        .bind("2026-03-01T00:00:00.000Z")
        .bind("2026-03-01T00:00:00.000Z")
        .execute(&mut connection)
        .await
        .expect("duplicate offerings");
        sqlx::query(
            "INSERT INTO prices (id, offering_id, input_per_m, source, created_at, updated_at) \
             VALUES ('pr2', 'o2', 9.9, 'openrouter', ?, ?), \
                    ('pr3', 'o3', 7.7, 'openrouter', ?, ?)",
        )
        .bind(now)
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(&mut connection)
        .await
        .expect("duplicate prices");
        sqlx::query(
            "INSERT INTO usage_events (request_id, offering_id, occurred_at) \
             VALUES ('req-2', 'o2', ?), ('req-3', 'o3', ?)",
        )
        .bind(now)
        .bind(now)
        .execute(&mut connection)
        .await
        .expect("duplicate usage");
        sqlx::query(
            "INSERT INTO telemetry_attempts (request_id, offering_id, occurred_at) \
             VALUES ('att-2', 'o2', ?), ('att-3', 'o3', ?)",
        )
        .bind(now)
        .bind(now)
        .execute(&mut connection)
        .await
        .expect("duplicate attempts");
        sqlx::query(
            "INSERT INTO telemetry_snapshots (offering_id, window_json, updated_at) \
             VALUES ('o2', '{\"samples\":[]}', ?), ('o3', '{\"samples\":[]}', ?)",
        )
        .bind(now)
        .bind(now)
        .execute(&mut connection)
        .await
        .expect("duplicate snapshots");
        sqlx::query(
            "INSERT INTO offering_capabilities (offering_id, source, reasoning, updated_at) \
             VALUES ('o1', 'manual', 1, ?), ('o2', 'manual', 0, ?), ('o3', 'observed', 1, ?)",
        )
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(&mut connection)
        .await
        .expect("colliding capabilities");
        drop(connection);

        // The production entry point applies 0028 with foreign keys off; the
        // duplicate collapses instead of aborting the migration.
        let pool = open(&path)
            .await
            .expect("upgrade through the production entry point");

        let offerings: Vec<String> = sqlx::query_scalar("SELECT id FROM offerings ORDER BY id")
            .fetch_all(&pool)
            .await
            .expect("offerings");
        assert_eq!(
            offerings,
            ["o1".to_string()],
            "the oldest offering is the keeper"
        );

        // Exactly one price survives (the keeper had none, so one duplicate's
        // price is repointed; the other lost the collision and was swept).
        let prices: Vec<String> = sqlx::query_scalar("SELECT offering_id FROM prices ORDER BY id")
            .fetch_all(&pool)
            .await
            .expect("prices");
        assert_eq!(
            prices,
            ["o1".to_string()],
            "one price survives, repointed at the keeper"
        );

        // Plain references from both duplicates are repointed at the keeper.
        let usage: Vec<String> =
            sqlx::query_scalar("SELECT offering_id FROM usage_events ORDER BY request_id")
                .fetch_all(&pool)
                .await
                .expect("usage");
        assert_eq!(usage, ["o1".to_string(), "o1".to_string()]);
        let attempts: Vec<String> =
            sqlx::query_scalar("SELECT offering_id FROM telemetry_attempts ORDER BY request_id")
                .fetch_all(&pool)
                .await
                .expect("attempts");
        assert_eq!(attempts, ["o1".to_string(), "o1".to_string()]);

        // Exactly one snapshot survives (the keeper had none, so one duplicate's
        // is repointed; the other lost the collision and was swept). This is the
        // collision that wedged the first cut of the migration.
        let snapshots: Vec<String> =
            sqlx::query_scalar("SELECT offering_id FROM telemetry_snapshots")
                .fetch_all(&pool)
                .await
                .expect("snapshots");
        assert_eq!(
            snapshots,
            ["o1".to_string()],
            "one snapshot survives, repointed at the keeper"
        );

        // Keeper-wins on the `manual` claim; the duplicate's non-colliding
        // `observed` claim is repointed onto the keeper.
        let caps: Vec<(String, String, Option<i64>)> = sqlx::query_as(
            "SELECT offering_id, source, reasoning FROM offering_capabilities ORDER BY source",
        )
        .fetch_all(&pool)
        .await
        .expect("capabilities");
        assert_eq!(
            caps,
            [
                ("o1".to_string(), "manual".to_string(), Some(1)),
                ("o1".to_string(), "observed".to_string(), Some(1)),
            ],
            "the keeper's claim wins, the other source moves"
        );

        drop(pool);

        std::fs::remove_dir_all(&dir).ok();
    }
}

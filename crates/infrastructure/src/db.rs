use sqlx::migrate::Migrator;
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteSynchronous,
};
use sqlx::Connection;
use std::str::FromStr;
use std::time::Duration;

use crate::error::{InfraError, InfraResult};

pub static MIGRATOR: Migrator = sqlx::migrate!("../../migrations");

// Commit 5d033b4 prepended recovery comments to three already applied
// migrations. Keep the original SQLx history intact on those installations.
// Never substitute a checksum for any other file or any further edit.
static LEGACY: Migrator = sqlx::migrate!("./fixtures/legacy");

pub(crate) async fn migrate(conn: &mut sqlx::SqliteConnection) -> InfraResult<()> {
    let existing: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_sqlx_migrations')",
    )
    .fetch_one(&mut *conn)
    .await?;
    if existing {
        let applied: Vec<(i64, Vec<u8>)> = sqlx::query_as(
            "SELECT version, checksum FROM _sqlx_migrations WHERE version IN (20240112000000,20240113000000,20240114000000)",
        ).fetch_all(&mut *conn).await?;
        let mut compatible = Migrator {
            migrations: MIGRATOR.migrations.clone(),
            ..Migrator::DEFAULT
        };
        for original in LEGACY.iter() {
            if !applied.iter().any(|(version, checksum)| {
                *version == original.version && checksum == original.checksum.as_ref()
            }) {
                continue;
            }
            if let Some(current) = compatible
                .migrations
                .to_mut()
                .iter_mut()
                .find(|m| m.version == original.version)
            {
                // Only the exact historical comment prefixes are supported.
                if legacy_pair(current, original) {
                    *current = original.clone();
                }
            }
        }
        compatible.run_direct(None, conn, false).await?;
    } else {
        MIGRATOR.run_direct(None, conn, false).await?;
    }
    Ok(())
}

fn legacy_pair(current: &sqlx::migrate::Migration, original: &sqlx::migrate::Migration) -> bool {
    let Some(prefix) = current.sql.as_str().strip_suffix(original.sql.as_str()) else {
        return false;
    };
    let expected = match original.version {
        20_240_112_000_000 => include_str!("../fixtures/20240112.comments"),
        20_240_113_000_000 => include_str!("../fixtures/20240113.comments"),
        20_240_114_000_000 => include_str!("../fixtures/20240114.comments"),
        _ => return false,
    };
    prefix == expected
}

/// How long a connection waits on a locked database before surfacing
/// `SQLITE_BUSY` (Phase 2.2): concurrent writers (offering creates, meeting
/// creates) serialise instead of failing immediately.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// # Errors
///
/// Returns [`RepoError`] if the database operation fails or stored data is invalid.
pub async fn connect(path: &str) -> InfraResult<SqlitePool> {
    open_pool(path, true).await
}

pub(crate) async fn open_pool(path: &str, create: bool) -> InfraResult<SqlitePool> {
    let options = SqliteConnectOptions::from_str(path)
        .map_err(|e| InfraError::Message(format!("invalid sqlite path: {e}")))?
        .create_if_missing(create)
        .foreign_keys(true)
        .busy_timeout(BUSY_TIMEOUT)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal);
    // Upgrade on a dedicated connection before opening the pool. Otherwise a
    // second connection can retain pre-upgrade column metadata and fail on
    // the first SELECT * from a table changed by ALTER TABLE.
    let mut conn = sqlx::SqliteConnection::connect_with(&options).await?;
    let result = migrate(&mut conn).await;
    conn.close().await?;
    result?;
    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        .connect_with(options.create_if_missing(false))
        .await?;
    Ok(pool)
}

/// # Errors
///
/// Returns [`RepoError`] if the database operation fails or stored data is invalid.
pub async fn connect_in_memory() -> InfraResult<SqlitePool> {
    let db_name = format!("offrec_mem_{}", uuid::Uuid::new_v4());
    let url = format!("sqlite:file:{db_name}?mode=memory&cache=shared");
    let options = SqliteConnectOptions::from_str(&url)
        .map_err(|e| InfraError::Message(format!("invalid sqlite path: {e}")))?
        .foreign_keys(true)
        .busy_timeout(BUSY_TIMEOUT);
    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        .connect_with(options)
        .await?;
    MIGRATOR.run(&pool).await?;
    Ok(pool)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    async fn table_columns(pool: &SqlitePool, table: &str) -> HashSet<String> {
        let rows: Vec<(String,)> = sqlx::query_as("SELECT name FROM pragma_table_info(?)")
            .bind(table)
            .fetch_all(pool)
            .await
            .unwrap();
        rows.into_iter().map(|(n,)| n).collect()
    }

    /// Compile-time SQL checking (sqlx query! macros) is not used in this
    /// codebase, so a renamed column would ship to users instead of failing
    /// the build (plan Phase 8.3). This test pins the columns every query
    /// depends on, failing `cargo test` instead.
    #[tokio::test]
    async fn schema_columns_match_query_expectations() {
        let pool = connect_in_memory().await.unwrap();
        let donations = table_columns(&pool, "donations").await;
        for col in [
            "id",
            "offering_id",
            "donor_id",
            "amount_pence",
            "donation_type",
            "payment_method",
            "classification",
            "reference",
            "date",
            "created_at",
            "updated_at",
        ] {
            assert!(donations.contains(col), "donations missing column {col}");
        }
        let decls = table_columns(&pool, "gift_aid_declarations").await;
        for col in [
            "id",
            "donor_id",
            "declaration_type",
            "effective_from",
            "effective_until",
            "status",
            "charity_name",
            "donor_full_name",
            "donor_address_line1",
            "donor_address_line2",
            "donor_address_line3",
            "donor_address_postcode",
            "declaration_method",
            "received_at",
            "declaration_text_version",
            "single_donation_id",
            "cancelled_at",
            "cancellation_reason",
            "created_by",
            "created_at",
            "version",
        ] {
            assert!(
                decls.contains(col),
                "gift_aid_declarations missing column {col}"
            );
        }
        let donors = table_columns(&pool, "donors").await;
        for col in [
            "id",
            "first_name",
            "last_name",
            "preferred_name",
            "donor_type",
            "address_line1",
            "postcode",
            "email",
            "phone",
            "lawful_basis",
            "privacy_notice_version",
            "is_active",
        ] {
            assert!(donors.contains(col), "donors missing column {col}");
        }
        let offerings = table_columns(&pool, "offerings").await;
        for col in [
            "id",
            "meeting_id",
            "offering_number",
            "attendance",
            "counter_signature",
            "checker_signature",
            "status",
            "created_at",
            "updated_at",
        ] {
            assert!(offerings.contains(col), "offerings missing column {col}");
        }
        let audit = table_columns(&pool, "audit_events").await;
        for col in [
            "entity",
            "entity_id",
            "user_id",
            "old_state",
            "new_state",
            "timestamp",
        ] {
            assert!(audit.contains(col), "audit_events missing column {col}");
        }
    }

    #[tokio::test]
    async fn file_connections_use_wal_and_busy_timeout() {
        // Phase 2.2: lock contention must wait (busy_timeout) rather than
        // fail with SQLITE_BUSY, and readers must not block writers (WAL).
        let dir = std::env::temp_dir().join(format!("offrec_pragma_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("app.sqlite");
        let pool = connect(db_path.to_str().unwrap()).await.unwrap();
        let journal: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            journal.to_lowercase(),
            "wal",
            "file databases must run in WAL mode"
        );
        let timeout: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(timeout, 5000, "busy_timeout must be 5s");
        drop(pool);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn money_check_triggers_reject_negative_amounts() {
        let pool = connect_in_memory().await.unwrap();
        let res = sqlx::query(
            "INSERT INTO donations (id, offering_id, donor_id, amount_pence, donation_type, payment_method, classification, reference, date, created_at, updated_at)
             VALUES ('d1', NULL, NULL, -1, 'Tithe', 'Cash', 'Anon', NULL, '2026-08-20', '2026-08-20', '2026-08-20')",
        )
        .execute(&pool)
        .await;
        assert!(res.is_err(), "negative donation should be rejected");
        let err = format!("{}", res.unwrap_err());
        assert!(
            err.contains("amount_pence must be >= 0"),
            "expected money trigger message, got: {err}"
        );
    }

    #[tokio::test]
    async fn donation_cash_breakdown_rejects_negative_counts() {
        let pool = connect_in_memory().await.unwrap();
        let res = sqlx::query(
            "INSERT INTO donation_cash_denominations (donation_id, denomination, count) VALUES ('d1', '\"Note500p\"', -1)",
        )
        .execute(&pool)
        .await;
        assert!(res.is_err(), "negative breakdown count should be rejected");
        let err = format!("{}", res.unwrap_err());
        assert!(
            err.contains("count must be >= 0"),
            "expected count trigger message, got: {err}"
        );
    }
}

#[cfg(test)]
mod upgrade_tests;

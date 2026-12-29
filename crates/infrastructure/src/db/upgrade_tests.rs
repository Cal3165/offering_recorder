use super::*;
use crate::{BackupManager, SqliteBackupStorage, SqliteStore};
use offering_application::banking::BankingService;
use offering_application::ports::BackupStorage;
use offering_persistence::{BankDepositRepository, RepoError};
use std::path::{Path, PathBuf};
use uuid::Uuid;

const AUDITED_ZERO: Uuid = Uuid::from_u128(4);
const PENDING: Uuid = Uuid::from_u128(5);

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("offrec-upgrade-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn earlier_database(path: &Path, historical: bool) {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(true),
        )
        .await
        .unwrap();
    let mut source = Migrator {
        migrations: MIGRATOR.migrations.clone(),
        ..Migrator::DEFAULT
    };
    if historical {
        assert_eq!(LEGACY.iter().count(), 3);
        for old in LEGACY.iter() {
            let migration = source
                .migrations
                .to_mut()
                .iter_mut()
                .find(|m| m.version == old.version)
                .unwrap();
            assert!(legacy_pair(migration, old));
            *migration = old.clone();
        }
    }
    source.run_to(20_240_122_000_000, &pool).await.unwrap();
    let banker = Uuid::new_v4();
    let date = chrono::Utc::now();
    sqlx::query(
        "INSERT INTO users (id,username,display_name,roles,created_at,updated_at)
                 VALUES (?,'old','Fixture','[]',?,?)",
    )
    .bind(banker)
    .bind(date)
    .bind(date)
    .execute(&pool)
    .await
    .unwrap();
    for (id, cash, cheques, other) in [
        (Uuid::from_u128(1), 1000, 0, 0),
        (Uuid::from_u128(2), 0, 1000, 0),
        (Uuid::from_u128(3), 0, 0, 1000),
        (AUDITED_ZERO, 0, 0, 0),
        (PENDING, 0, 0, 0),
    ] {
        sqlx::query("INSERT INTO bank_deposits
            (id,deposit_date,banker_id,actual_cash_pence,actual_cheques_pence,actual_other_pence,created_at,updated_at)
            VALUES (?,?,?,?,?,?,?,?)")
            .bind(id).bind(date).bind(banker).bind(cash).bind(cheques).bind(other)
            .bind(date).bind(date).execute(&pool).await.unwrap();
    }
    sqlx::query(
        r#"INSERT INTO audit_events(id,user_id,timestamp,action,entity,entity_id,created_at)
        VALUES (?,?,?,'"BankDepositUpdated"','BankDeposit',?,?)"#,
    )
    .bind(Uuid::new_v4())
    .bind(banker)
    .bind(date)
    .bind(AUDITED_ZERO)
    .bind(date)
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
}

async fn verify_upgrade(pool: &SqlitePool) {
    let store = SqliteStore::from_pool(pool.clone());
    let banking = BankingService::new(
        &store.bank_deposits,
        &store.offerings,
        &store.meetings,
        &store.amendments,
        &store.audit,
    );
    let actor = offering_domain::entities::user::User::create(
        "admin",
        "Admin",
        None,
        offering_domain::entities::role::RoleSet::admin(),
    )
    .unwrap();
    let deposits = store.bank_deposits.list().await.unwrap();
    assert_eq!(deposits.len(), 5);
    for deposit in deposits {
        assert_eq!(deposit.actuals_recorded, deposit.id != PENDING);
        if deposit.id != PENDING {
            assert!(matches!(
                banking.delete_deposit(&actor, deposit.id).await,
                Err(offering_application::error::AppError::Validation(_))
            ));
            assert!(matches!(
                store
                    .bank_deposits
                    .delete(deposit.id, deposit.updated_at)
                    .await,
                Err(RepoError::Conflict(_))
            ));
        }
    }
    let applied: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE success")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(usize::try_from(applied).unwrap(), MIGRATOR.iter().count());
}

#[tokio::test]
async fn upgrade_and_restore_both_sql_histories_without_editing_the_backup() {
    for historical in [true, false] {
        let dir = TestDir::new();
        let old = dir.0.join("old.sqlite");
        earlier_database(&old, historical).await;
        let before = std::fs::read(&old).unwrap();
        let live = dir.0.join("live.sqlite");
        let store = SqliteStore::open(live.to_str().unwrap()).await.unwrap();
        let storage = SqliteBackupStorage::new(store.pool.clone());
        storage.validate_backup_file(&old, "").await.unwrap();
        storage
            .restore_backup_file(&live, &old, &dir.0.join("pre_restore"), "", None)
            .await
            .unwrap();
        verify_upgrade(&store.pool.get()).await;
        store.pool.get().close().await;
        assert_eq!(std::fs::read(&old).unwrap(), before);
        for path in [&old, &live] {
            let upgraded = connect(path.to_str().unwrap()).await.unwrap();
            verify_upgrade(&upgraded).await;
            upgraded.close().await;
        }
    }
}

#[tokio::test]
async fn unknown_checksum_and_failed_migration_leave_original_available_after_restart() {
    let dir = TestDir::new();
    let live = dir.0.join("live.sqlite");
    let store = SqliteStore::open(live.to_str().unwrap()).await.unwrap();
    let storage = SqliteBackupStorage::new(store.pool.clone());
    sqlx::query("CREATE TABLE marker (value INTEGER)")
        .execute(&store.pool.get())
        .await
        .unwrap();
    sqlx::query("INSERT INTO marker VALUES (42)")
        .execute(&store.pool.get())
        .await
        .unwrap();
    for (name, statement) in [
        (
            "checksum",
            "UPDATE _sqlx_migrations SET checksum=x'01' WHERE version=20240112000000",
        ),
        (
            "migration",
            "ALTER TABLE bank_deposits ADD COLUMN actuals_recorded INTEGER",
        ),
    ] {
        let old = dir.0.join(name);
        earlier_database(&old, true).await;
        let pool = SqlitePoolOptions::new()
            .connect_with(SqliteConnectOptions::new().filename(&old))
            .await
            .unwrap();
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
        assert!(BackupManager::validate_backup(&old, "").await.is_err());
        assert!(storage
            .restore_backup_file(&live, &old, &dir.0.join("pre_restore"), "", None)
            .await
            .is_err());
        assert!(!dir.0.join("pre_restore").exists());
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT value FROM marker")
                .fetch_one(&store.pool.get())
                .await
                .unwrap(),
            42
        );
    }
    store.pool.get().close().await;
    let reopened = connect(live.to_str().unwrap()).await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT value FROM marker")
            .fetch_one(&reopened)
            .await
            .unwrap(),
        42
    );
    reopened.close().await;
}

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool};
use sqlx::Connection;
use std::fs;
use std::path::{Path, PathBuf};

use crate::crypto;
use crate::db::MIGRATOR;
use crate::error::{InfraError, InfraResult};
use crate::SharedPool;
use offering_domain::entities::audit_event::AuditEvent;
use offering_domain::entities::backup::Backup;
use offering_persistence::AuditRepository;

pub struct BackupManager;

#[derive(Clone)]
pub struct SqliteBackupStorage {
    pool: SharedPool,
}

impl SqliteBackupStorage {
    #[must_use]
    pub fn new(pool: SharedPool) -> Self {
        SqliteBackupStorage { pool }
    }
}

#[async_trait::async_trait]
impl offering_application::ports::BackupStorage for SqliteBackupStorage {
    async fn available_backups(
        &self,
        catalog: Vec<Backup>,
        include_safety: bool,
    ) -> offering_application::error::AppResult<Vec<Backup>> {
        let options = self.pool.get().connect_options();
        let db = options.get_filename();
        if !db.is_file() {
            return Ok(catalog);
        }
        let root = db.parent().unwrap_or_else(|| Path::new(".")).to_path_buf();
        tokio::task::spawn_blocking(move || discover(&root, catalog, include_safety))
            .await
            .map_err(|e| log_and_persist(InfraError::Message(e.to_string())))?
            .map_err(log_and_persist)
    }

    async fn create_backup_file(
        &self,
        backup_dir: &Path,
        passphrase: &str,
    ) -> offering_application::error::AppResult<(String, u64)> {
        let pool = self.pool.get();
        BackupManager::create_backup(&pool, backup_dir, passphrase)
            .await
            .map_err(log_and_persist)
    }

    async fn validate_backup_file(
        &self,
        path: &Path,
        passphrase: &str,
    ) -> offering_application::error::AppResult<()> {
        BackupManager::validate_backup(path, passphrase)
            .await
            .map_err(log_and_persist)
    }

    async fn restore_backup_file(
        &self,
        db_path: &Path,
        backup_path: &Path,
        safety_dir: &Path,
        passphrase: &str,
        completion: Option<AuditEvent>,
    ) -> offering_application::error::AppResult<()> {
        let db = db_path.to_path_buf();
        let safety = safety_dir.to_path_buf();
        let staged = prepare_restore(&db, backup_path, passphrase)
            .await
            .map_err(log_and_persist)?;
        let shared = self.pool.clone();
        // Finish the swap and any rollback even if the caller goes away.
        tokio::spawn(async move {
            let _restore = shared.restore_lock.lock().await;
            // Closing first prevents new acquisitions and waits for checked-out
            // connections. No writes can land on a displaced file.
            shared.get().close().await;
            match install(&db, staged, &safety, completion).await {
                Ok(pool) => {
                    shared.replace_draining(pool).await;
                    Ok(())
                }
                Err(error) => {
                    // install restored the original file, or never moved it.
                    let original = open_existing(&db).await?;
                    shared.replace_draining(original).await;
                    Err(error)
                }
            }
        })
        .await
        .map_err(|e| log_and_persist(InfraError::Message(e.to_string())))?
        .map_err(log_and_persist)
    }
}

/// Resolve a file in one of the two managed directories, never a link or a
/// path supplied by another installation's restored catalogue.
/// # Errors
/// Returns an error for a missing, unmanaged or unsupported file.
pub fn resolve_restore_path(root: &Path, candidate: &Path) -> InfraResult<PathBuf> {
    let invalid = || InfraError::Message("Choose a local backup or safety copy".into());
    if !candidate.symlink_metadata()?.is_file() {
        return Err(invalid());
    }
    let file = candidate.canonicalize()?;
    let root = root.canonicalize()?;
    let name = file
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(invalid)?;
    let normal = file.parent() == Some(root.join("backups").as_path())
        && (name.ends_with(".sqlite") || name.ends_with(".sqlite.enc"));
    let safety = file.parent() == Some(root.join("pre_restore").as_path())
        && name.starts_with("pre_restore_")
        && name.ends_with(".sqlite");
    if !normal && !safety {
        return Err(invalid());
    }
    Ok(file)
}

fn discover(root: &Path, catalog: Vec<Backup>, include_safety: bool) -> InfraResult<Vec<Backup>> {
    let mut known = std::collections::HashMap::new();
    for row in catalog {
        if let Ok(path) = resolve_restore_path(root, Path::new(&row.backup_path)) {
            known.insert(path, row);
        }
    }
    let mut files = Vec::new();
    for folder in ["backups", "pre_restore"] {
        let safety = folder == "pre_restore";
        if safety && !include_safety {
            continue;
        }
        let directory = root.join(folder);
        if !directory.try_exists()? || directory.is_symlink() {
            continue;
        }
        for entry in fs::read_dir(&directory)? {
            let Ok(file) = resolve_restore_path(root, &entry?.path()) else {
                continue;
            };
            let metadata = file.metadata()?;
            let encrypted = crypto::is_encrypted(&file);
            let path = file.to_string_lossy().into_owned();
            // A snapshot cannot contain its own catalogue entry, or any later ones.
            // Never invent an expiry date for rediscovered files or prune them.
            let mut row = known.remove(&file).unwrap_or_else(|| {
                let mut b = Backup::create_manual(path.clone(), encrypted);
                b.created_at = metadata.modified().unwrap_or(std::time::UNIX_EPOCH).into();
                b.retained_until = None;
                b
            });
            row.backup_path = path;
            row.encryption_enabled = encrypted;
            row.is_automatic = safety;
            row.mark_completed(metadata.len());
            files.push(row);
        }
    }
    files.sort_by_key(|b| std::cmp::Reverse(b.created_at));
    Ok(files)
}

/// Map an infrastructure failure to the generic `Persistence` IPC error AFTER
/// logging the full detail (plan Phase 5.1): the `WebView` must never see
/// SQLite internals or file paths, but the operational log must.
#[allow(clippy::needless_pass_by_value)] // by-value keeps `map_err(log_and_persist)` usable as a fn pointer
fn log_and_persist(e: InfraError) -> offering_application::error::AppError {
    tracing::error!(detail = %e, "backup storage operation failed");
    offering_application::error::AppError::Persistence(e.to_string())
}

/// A temporary file that is best-effort removed when dropped, so that a panic or
/// early return never leaves a plaintext copy of the database (donor PII + Argon2
/// password hashes) on disk. Created with owner-only permissions on Unix.
struct TempFileGuard {
    path: std::path::PathBuf,
}

impl TempFileGuard {
    fn new(dir: &Path, name: &str) -> InfraResult<Self> {
        let path = dir.join(format!("{name}_{}", uuid::Uuid::new_v4()));
        // Phase 5.5: create the file atomically with owner-only permissions.
        // The previous create-then-chmod left a window where the plaintext
        // database (donor PII + Argon2 hashes) was world-readable, and
        // `create_new` refuses to truncate a pre-existing file (no symlink
        // plant followed).
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .map_err(|e| InfraError::Message(format!("create owner-only temp file: {e}")))?;
        }
        #[cfg(not(unix))]
        {
            fs::write(&path, [])?;
        }
        Ok(TempFileGuard { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }

    /// Take ownership of the path without deleting it on drop (used when the
    /// file is promoted into the live database via rename).
    fn keep(mut self) -> std::path::PathBuf {
        let p = self.path.clone();
        self.path = PathBuf::new();
        p
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if !self.path.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.path);
            let _ = remove_sidecars(&self.path);
        }
    }
}

impl BackupManager {
    /// # Errors
    ///
    /// Returns [`RepoError`] if the database operation fails or stored data is invalid.
    pub async fn create_backup(
        pool: &SqlitePool,
        backup_dir: &Path,
        passphrase: &str,
    ) -> InfraResult<(String, u64)> {
        fs::create_dir_all(backup_dir)?;
        let timestamp = chrono::Utc::now().format("%Y%m%d_%H%M%S").to_string();
        // Short uuid suffix: two backups in the same second must not collide
        // (VACUUM INTO fails if the target exists) (review O22).
        let suffix = &uuid::Uuid::new_v4().simple().to_string()[..6];
        let plain_path = backup_dir.join(format!("backup_{timestamp}_{suffix}.sqlite"));
        let final_path = if passphrase.trim().is_empty() {
            plain_path.clone()
        } else {
            backup_dir.join(format!("backup_{timestamp}_{suffix}.sqlite.enc"))
        };

        // VACUUM INTO writes the full plaintext database (donor PII + password
        // hashes). Stage it through a TempFileGuard so an encryption failure,
        // panic, or crash between write and encrypt never leaves the plaintext
        // on disk; on success it is promoted by rename or encrypted and the
        // guard removes the plaintext (review R10).
        let staging = TempFileGuard::new(backup_dir, "backup_staging")?;
        let staging_str = staging.path().to_string_lossy().to_string();

        sqlx::query("VACUUM INTO ?")
            .bind(staging_str)
            .execute(pool)
            .await
            .map_err(InfraError::Database)?;

        if passphrase.trim().is_empty() {
            fs::rename(staging.path(), &plain_path)?;
            staging.keep(); // promoted into place; do not delete on drop
        } else {
            // Argon2 key derivation is CPU-bound; keep it off the async
            // workers (review O12).
            let src = staging.path().to_path_buf();
            let dst = final_path.clone();
            let pw = passphrase.to_string();
            tokio::task::spawn_blocking(move || crypto::encrypt_file(&src, &dst, &pw))
                .await
                .map_err(|e| InfraError::Message(e.to_string()))??;
        }

        let size = fs::metadata(&final_path)?.len();
        Ok((final_path.to_string_lossy().to_string(), size))
    }

    /// # Errors
    ///
    /// Returns [`RepoError`] if the database operation fails or stored data is invalid.
    pub async fn validate_backup(path: &Path, passphrase: &str) -> InfraResult<()> {
        let staged = stage_plaintext(&std::env::temp_dir(), path, passphrase).await?;
        validate_and_migrate(staged.path()).await
    }

    /// Offline restore for an installation without a running store.
    /// # Errors
    ///
    /// Returns an error when validation, promotion, or reopening fails.
    pub async fn restore_backup_files(
        db_path: &Path,
        backup_path: &Path,
        safety_dir: &Path,
        passphrase: &str,
    ) -> InfraResult<()> {
        let staged = prepare_restore(db_path, backup_path, passphrase).await?;
        install(db_path, staged, safety_dir, None)
            .await?
            .close()
            .await;
        Ok(())
    }
}

async fn prepare_restore(db: &Path, backup: &Path, passphrase: &str) -> InfraResult<TempFileGuard> {
    let dir = db
        .parent()
        .ok_or_else(|| InfraError::Message("missing database directory".into()))?;
    fs::create_dir_all(dir)?;
    let staged = stage_plaintext(dir, backup, passphrase).await?;
    validate_and_migrate(staged.path()).await?;
    Ok(staged)
}

// Run SQLx against the private copy, never the input backup or live file.
// A rollback journal keeps the migrated database self-contained for rename.
async fn validate_and_migrate(path: &Path) -> InfraResult<()> {
    validate_db_file(path).await?;
    let options = SqliteConnectOptions::new()
        .filename(path)
        .journal_mode(SqliteJournalMode::Delete)
        .foreign_keys(true);
    let mut conn = sqlx::SqliteConnection::connect_with(&options).await?;
    let result = crate::db::migrate(&mut conn).await;
    conn.close().await?;
    result?;
    validate_db_file(path).await
}

/// Open `path` read-only and verify it is a healthy `offering_recorder`
/// database (Phase 2.3): `integrity_check`, `foreign_key_check`, the
/// `offerings` table, and no `_sqlx_migrations` version newer than this
/// binary knows (a newer backup needs a newer app, not a silent downgrade).
/// # Errors
///
/// Returns [`InfraError`] describing the first failed check.
async fn validate_db_file(path: &Path) -> InfraResult<()> {
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .foreign_keys(true);
    let mut conn = sqlx::SqliteConnection::connect_with(&options)
        .await
        .map_err(InfraError::Database)?;

    let integrity: String = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(&mut conn)
        .await
        .map_err(InfraError::Database)?;
    if !integrity.eq_ignore_ascii_case("ok") {
        return Err(InfraError::Message(format!(
            "backup failed integrity check: {integrity}"
        )));
    }

    let table: Option<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'offerings'",
    )
    .fetch_optional(&mut conn)
    .await
    .map_err(InfraError::Database)?;
    if table.is_none() {
        return Err(InfraError::Message(
            "backup is not a valid offering_recorder database".into(),
        ));
    }

    let fk_violations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pragma_foreign_key_check")
        .fetch_one(&mut conn)
        .await
        .map_err(InfraError::Database)?;
    if fk_violations > 0 {
        return Err(InfraError::Message(format!(
            "backup failed foreign-key check ({fk_violations} violation(s)); \
             it references records that do not exist"
        )));
    }

    // A backup carrying migrations this binary has never seen must not be
    // restored: the schema would be ahead of the code reading it.
    let applied: Vec<i64> = sqlx::query_scalar("SELECT version FROM _sqlx_migrations")
        .fetch_all(&mut conn)
        .await
        .map_err(|_| {
            InfraError::Message("backup is not a valid offering_recorder database".into())
        })?;
    let known: std::collections::HashSet<i64> =
        MIGRATOR.migrations.iter().map(|m| m.version).collect();
    if let Some(newest) = applied.iter().find(|v| !known.contains(v)) {
        return Err(InfraError::Message(format!(
            "backup was created by a newer version of the application \
             (migration {newest}); upgrade before restoring"
        )));
    }

    conn.close().await?;
    Ok(())
}

/// Materialise the backup's plaintext into an owner-only temp file in
/// `staging_dir` (same filesystem as the live DB, so promotion is a rename).
/// Encrypted backups are decrypted on the blocking pool (Argon2id); plaintext
/// backups are copied so validation and promotion see a stable snapshot.
async fn stage_plaintext(
    staging_dir: &Path,
    backup_path: &Path,
    passphrase: &str,
) -> InfraResult<TempFileGuard> {
    if crypto::is_encrypted(backup_path) {
        let p = backup_path.to_path_buf();
        let pw = passphrase.to_string();
        let body = tokio::task::spawn_blocking(move || crypto::decrypt_file(&p, &pw))
            .await
            .map_err(|e| InfraError::Message(e.to_string()))??;
        let tmp = TempFileGuard::new(staging_dir, ".decrypted")?;
        fs::write(tmp.path(), &body)?;
        Ok(tmp)
    } else {
        let src = backup_path.to_path_buf();
        let tmp = TempFileGuard::new(staging_dir, ".staged")?;
        let dst = tmp.path().to_path_buf();
        tokio::task::spawn_blocking(move || copy_private(&src, &dst))
            .await
            .map_err(|e| InfraError::Message(e.to_string()))?
            .map_err(|e| InfraError::Message(format!("stage backup: {e}")))?;
        Ok(tmp)
    }
}

fn copy_private(source: &Path, target: &Path) -> std::io::Result<()> {
    // Opening the pre-created 0600 file preserves its permissions. fs::copy
    // would propagate the source permissions, including on the safety copy.
    let mut input = fs::File::open(source)?;
    let mut output = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(target)?;
    std::io::copy(&mut input, &mut output)?;
    output.sync_all()
}

async fn open_existing(db: &Path) -> InfraResult<SqlitePool> {
    let path = db
        .to_str()
        .ok_or_else(|| InfraError::Message("invalid database path".into()))?;
    crate::db::open_pool(path, false).await
}

async fn checkpoint(db: &Path) -> InfraResult<()> {
    let options = SqliteConnectOptions::new().filename(db);
    let mut conn = sqlx::SqliteConnection::connect_with(&options).await?;
    let (busy, frames, copied): (i64, i64, i64) = sqlx::query_as("PRAGMA wal_checkpoint(TRUNCATE)")
        .fetch_one(&mut conn)
        .await?;
    if busy != 0 || frames != copied {
        return Err(InfraError::Message(
            "The database is busy. Close other copies and retry.".into(),
        ));
    }
    // Switching out of WAL requires an exclusive lock. Abort if an external
    // reader still has the old database open. SQLite removes its own sidecars.
    let mode: String = sqlx::query_scalar("PRAGMA journal_mode=DELETE")
        .fetch_one(&mut conn)
        .await?;
    conn.close().await?;
    if !mode.eq_ignore_ascii_case("delete") {
        return Err(InfraError::Message(
            "Cannot safely close the live database".into(),
        ));
    }
    Ok(())
}

fn sync_parent(path: &Path) -> InfraResult<()> {
    #[cfg(unix)]
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::File::open(dir)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn safety_copy(db: &Path, dir: &Path) -> InfraResult<PathBuf> {
    fs::create_dir_all(dir)?;
    let stamp = chrono::Utc::now().format("%Y%m%d_%H%M%S");
    let file = dir.join(format!(
        "pre_restore_{stamp}_{}.sqlite",
        uuid::Uuid::new_v4().simple()
    ));
    let tmp = TempFileGuard::new(dir, ".snapshot")?;
    copy_private(db, tmp.path())?;
    fs::rename(tmp.path(), &file)?;
    sync_parent(&file)?;
    Ok(file)
}

async fn install(
    db: &Path,
    staged: TempFileGuard,
    safety: &Path,
    completion: Option<AuditEvent>,
) -> InfraResult<SqlitePool> {
    let original = if db.try_exists()? {
        checkpoint(db).await?;
        let live = db.to_path_buf();
        let dir = safety.to_path_buf();
        Some(
            tokio::task::spawn_blocking(move || safety_copy(&live, &dir))
                .await
                .map_err(|e| InfraError::Message(e.to_string()))??,
        )
    } else {
        // An offline first-run recovery may have orphaned sidecars.
        remove_sidecars(db)?;
        None
    };
    fs::File::open(staged.path())?.sync_all()?;
    fs::rename(staged.path(), db)?;
    let reopened = async {
        sync_parent(db)?;
        let pool = open_existing(db).await?;
        if let Some(mut event) = completion {
            event.timestamp = chrono::Utc::now();
            let audit = crate::SqliteAuditRepository::new(SharedPool::new(pool.clone()));
            if let Err(error) = audit.create(event).await {
                pool.close().await;
                return Err(InfraError::Message(format!("recording restore: {error}")));
            }
        }
        Ok(pool)
    }
    .await;
    if let Err(ref error) = reopened {
        tracing::error!(%error, "deployment of restored database failed, rolling back");
        rollback(db, original.as_deref())?;
    }
    reopened
}

fn rollback(db: &Path, original: Option<&Path>) -> InfraResult<()> {
    if let Some(snapshot) = original {
        let dir = db
            .parent()
            .ok_or_else(|| InfraError::Message("invalid database directory".into()))?;
        let rollback = TempFileGuard::new(dir, ".rollback")?;
        copy_private(snapshot, rollback.path())?;
        remove_sidecars(db)?;
        fs::rename(rollback.path(), db)?;
    } else {
        remove_sidecars(db)?;
        fs::remove_file(db)?;
    }
    sync_parent(db)
}

fn remove_sidecars(db: &Path) -> InfraResult<()> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut file = db.as_os_str().to_owned();
        file.push(suffix);
        match fs::remove_file(file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::connect;
    use crate::SqliteStore;
    use offering_application::ports::BackupStorage;
    use offering_domain::entities::role::{Role, RoleSet};
    use offering_domain::entities::user::User;
    use offering_persistence::UserRepository;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("offrec_{tag}_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn backup_and_validate_roundtrip() {
        let dir = temp_dir("backup_roundtrip");
        let db_path = dir.join("app.sqlite");
        let pool = connect(db_path.to_str().unwrap()).await.unwrap();

        let (path, size) = BackupManager::create_backup(&pool, &dir, "").await.unwrap();
        assert!(size > 0);
        BackupManager::validate_backup(std::path::Path::new(&path), "")
            .await
            .unwrap();

        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn encrypted_backup_roundtrip() {
        let dir = temp_dir("encrypted_roundtrip");
        let db_path = dir.join("app.sqlite");
        let pool = connect(db_path.to_str().unwrap()).await.unwrap();

        let (path, size) = BackupManager::create_backup(&pool, &dir, "hunter2backup")
            .await
            .unwrap();
        assert!(size > 0);
        assert!(crate::crypto::is_encrypted(std::path::Path::new(&path)));
        BackupManager::validate_backup(std::path::Path::new(&path), "hunter2backup")
            .await
            .unwrap();
        assert!(
            BackupManager::validate_backup(std::path::Path::new(&path), "wrong")
                .await
                .is_err()
        );
        assert!(
            BackupManager::validate_backup(std::path::Path::new(&path), "")
                .await
                .is_err()
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn encrypted_backup_leaves_no_plaintext_behind() {
        // Regression (review R10): the VACUUM INTO plaintext used to be
        // written to the final unencrypted name and deleted only after
        // successful encryption.
        let dir = temp_dir("no_plaintext");
        let db_path = dir.join("app.sqlite");
        let pool = connect(db_path.to_str().unwrap()).await.unwrap();

        let (path, _) = BackupManager::create_backup(&pool, &dir, "hunter2backup")
            .await
            .unwrap();
        assert!(crate::crypto::is_encrypted(std::path::Path::new(&path)));

        let leftovers: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(std::result::Result::ok)
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|name| {
                (name.starts_with("backup_staging") || name.starts_with("backup_2"))
                    && !std::path::Path::new(name)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("enc"))
            })
            .collect();
        assert_eq!(
            leftovers.len(),
            0,
            "plaintext database copies must not survive an encrypted backup: {leftovers:?}"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn restore_then_reload_reads_restored_data() {
        let dir = temp_dir("restore_reload");
        let db_path = dir.join("app.sqlite");
        let store = SqliteStore::open(db_path.to_str().unwrap()).await.unwrap();
        let storage = SqliteBackupStorage::new(store.pool.clone());

        let mk_user =
            |name: &str| User::create(name, "U", None, RoleSet::new(vec![Role::Admin])).unwrap();
        store
            .users
            .create(mk_user("alice"))
            .await
            .expect("seed user");
        let (backup_path, _) = storage
            .create_backup_file(&dir, "")
            .await
            .expect("create backup");

        store
            .users
            .create(mk_user("bob"))
            .await
            .expect("seed second user");
        assert_eq!(store.users.list().await.unwrap().len(), 2);

        storage
            .restore_backup_file(
                &db_path,
                std::path::Path::new(&backup_path),
                &dir.join("safety"),
                "",
                None,
            )
            .await
            .expect("restore backup");
        // The shared-pool swap must propagate to every repository without any
        // explicit reopen (review O23).
        let remaining = store.users.list().await.expect("list after restore");
        assert_eq!(remaining.len(), 1);

        fs::remove_dir_all(&dir).unwrap();
    }

    async fn marker(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT value FROM marker")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn backup_before_marker(store: &SqliteStore, dir: &Path) -> PathBuf {
        let pool = store.pool.get();
        let (backup, _) = BackupManager::create_backup(&pool, dir, "").await.unwrap();
        sqlx::query("CREATE TABLE marker AS SELECT 42 AS value")
            .execute(&pool)
            .await
            .unwrap();
        backup.into()
    }

    #[tokio::test]
    async fn failed_reopen_restores_the_original_and_keeps_a_safety_copy() {
        let dir = temp_dir("restore_reopen");
        let db = dir.join("app.sqlite");
        let safety = dir.join("pre_restore");
        let store = SqliteStore::open(db.to_str().unwrap()).await.unwrap();
        let backup = backup_before_marker(&store, &dir).await;
        let staged = prepare_restore(&db, &backup, "").await.unwrap();
        store.pool.get().close().await;
        // Force an open failure after staging and successful validation.
        fs::write(staged.path(), b"damaged after validation").unwrap();
        assert!(install(&db, staged, &safety, None).await.is_err());
        let snapshot = fs::read_dir(&safety)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        for path in [db, snapshot] {
            let reopened = open_existing(&path).await.unwrap();
            assert_eq!(marker(&reopened).await, 42);
            reopened.close().await;
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn failed_completion_event_rolls_back_before_publishing_the_new_pool() {
        let dir = temp_dir("restore_audit");
        let db = dir.join("app.sqlite");
        let store = SqliteStore::open(db.to_str().unwrap()).await.unwrap();
        let storage = SqliteBackupStorage::new(store.pool.clone());
        let event = AuditEvent::create(
            uuid::Uuid::new_v4(),
            offering_domain::entities::audit_event::AuditAction::Restore,
            "Backup",
            None,
            None,
            None,
            None,
        );
        // Seed the same primary key in the snapshot to force the final insert to fail.
        store.audit.create(event.clone()).await.unwrap();
        let backup = backup_before_marker(&store, &dir).await;
        let safety = dir.join("pre_restore");
        assert!(storage
            .restore_backup_file(&db, &backup, &safety, "", Some(event))
            .await
            .is_err());
        assert!(safety.is_dir());
        assert_eq!(marker(&store.pool.get()).await, 42);
        store.pool.get().close().await;
        let reopened = open_existing(&db).await.unwrap();
        assert_eq!(marker(&reopened).await, 42);
        reopened.close().await;
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn busy_wal_reader_blocks_restore_without_losing_newer_writes() {
        let dir = temp_dir("restore_busy");
        let db = dir.join("app.sqlite");
        let store = SqliteStore::open(db.to_str().unwrap()).await.unwrap();
        let storage = SqliteBackupStorage::new(store.pool.clone());
        let backup = backup_before_marker(&store, &dir).await;
        let external = open_existing(&db).await.unwrap();
        let mut reader = external.begin().await.unwrap();
        let before: i64 = sqlx::query_scalar("SELECT value FROM marker")
            .fetch_one(&mut *reader)
            .await
            .unwrap();
        assert_eq!(before, 42);
        sqlx::query("UPDATE marker SET value = 43")
            .execute(&store.pool.get())
            .await
            .unwrap();
        let safety = dir.join("pre_restore");
        let error = storage
            .restore_backup_file(&db, &backup, &safety, "", None)
            .await
            .unwrap_err();
        assert!(
            matches!(error, offering_application::error::AppError::Persistence(detail) if detail.contains("busy"))
        );
        assert!(!safety.exists());
        assert_eq!(marker(&store.pool.get()).await, 43);
        reader.rollback().await.unwrap();
        external.close().await;
        store.pool.get().close().await;
        let reopened = open_existing(&db).await.unwrap();
        assert_eq!(marker(&reopened).await, 43);
        reopened.close().await;
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn first_run_restore_creates_missing_database() {
        // Phase 8.2: restoring onto a fresh install (no live database yet)
        // creates the database file instead of failing with "active database
        // not found".
        let dir = temp_dir("first_run_restore");
        let db_path = dir.join("app.sqlite");
        let store = SqliteStore::open(db_path.to_str().unwrap()).await.unwrap();
        let storage = SqliteBackupStorage::new(store.pool.clone());

        let mk_user =
            |name: &str| User::create(name, "U", None, RoleSet::new(vec![Role::Admin])).unwrap();
        store.users.create(mk_user("alice")).await.unwrap();
        let (backup_path, _) = storage.create_backup_file(&dir, "").await.unwrap();
        drop(store);

        // Simulate a fresh install: the live database is gone entirely.
        fs::remove_file(&db_path).unwrap();
        assert!(!db_path.exists());

        BackupManager::restore_backup_files(
            &db_path,
            std::path::Path::new(&backup_path),
            &dir.join("safety"),
            "",
        )
        .await
        .expect("first-run restore must create the database");
        assert!(db_path.exists(), "restored database file must exist");

        // The restored content reads back through a fresh pool.
        let reopened = SqliteStore::open(db_path.to_str().unwrap()).await.unwrap();
        let users = reopened.users.list().await.unwrap();
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].username, "alice");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn validate_rejects_invalid_file() {
        let dir =
            std::env::temp_dir().join(format!("offrec_test_invalid_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bad.sqlite");
        fs::write(&path, b"not a database").unwrap();

        let result = BackupManager::validate_backup(&path, "").await;
        assert!(result.is_err());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn corrupt_restore_leaves_live_db_untouched() {
        // Phase 2.3: validation runs BEFORE the safety copy, so a corrupt
        // backup aborts with the live database byte-identical and no safety
        // copy taken.
        let dir = temp_dir("corrupt_restore");
        let db_path = dir.join("app.sqlite");
        let store = SqliteStore::open(db_path.to_str().unwrap()).await.unwrap();
        let storage = SqliteBackupStorage::new(store.pool.clone());

        let mk_user =
            |name: &str| User::create(name, "U", None, RoleSet::new(vec![Role::Admin])).unwrap();
        store.users.create(mk_user("alice")).await.unwrap();
        let (backup_path, _) = storage.create_backup_file(&dir, "").await.unwrap();

        // Truncate the copy: structural damage that `integrity_check`
        // reliably rejects (bit flips inside cell payloads can pass as valid
        // data, which a restore must accept — it validates structure).
        let bad_path = dir.join("corrupt.sqlite");
        let mut bytes = fs::read(&backup_path).unwrap();
        bytes.truncate(bytes.len() / 3);
        fs::write(&bad_path, &bytes).unwrap();

        let safety = dir.join("safety");
        let result = storage
            .restore_backup_file(&db_path, &bad_path, &safety, "", None)
            .await;
        assert!(result.is_err(), "corrupt backup must not restore");

        assert_eq!(
            store.users.list().await.unwrap().len(),
            1,
            "live pool must still serve queries after a failed restore"
        );
        // A post-backup write must still land (pool/connection healthy).
        store.users.create(mk_user("carol")).await.unwrap();
        assert_eq!(store.users.list().await.unwrap().len(), 2);
        let safety_copies: Vec<_> = std::fs::read_dir(&safety)
            .map(|rd| rd.filter_map(std::result::Result::ok).collect())
            .unwrap_or_default();
        assert_eq!(
            safety_copies.len(),
            0,
            "no safety copy may be taken when validation fails first"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn wrong_passphrase_restore_leaves_live_db_untouched() {
        // Phase 2.3 + 2.4: a wrong passphrase fails decryption during staging
        // — before any safety copy — so the live database is untouched.
        let dir = temp_dir("wrong_pw_restore");
        let db_path = dir.join("app.sqlite");
        let store = SqliteStore::open(db_path.to_str().unwrap()).await.unwrap();
        let storage = SqliteBackupStorage::new(store.pool.clone());

        let mk_user =
            |name: &str| User::create(name, "U", None, RoleSet::new(vec![Role::Admin])).unwrap();
        store.users.create(mk_user("alice")).await.unwrap();
        let (backup_path, _) = storage
            .create_backup_file(&dir, "correct horse")
            .await
            .unwrap();

        let result = storage
            .restore_backup_file(
                &db_path,
                std::path::Path::new(&backup_path),
                &dir.join("safety"),
                "wrong passphrase",
                None,
            )
            .await;
        assert!(result.is_err(), "wrong passphrase must not restore");
        // Content untouched (byte comparison is WAL-fragile: the pre-restore
        // checkpoint may flush frames into the file without changing rows).
        let users = store.users.list().await.unwrap();
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].username, "alice");

        fs::remove_dir_all(&dir).unwrap();
    }
}

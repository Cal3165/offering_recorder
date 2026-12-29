use std::sync::{Arc, RwLock};

use sqlx::sqlite::SqlitePool;

/// A swappable pool handle shared between the store and the backup storage.
///
/// All repositories use the new pool immediately after a successful restore.
#[derive(Clone, Debug)]
pub struct SharedPool {
    inner: Arc<RwLock<SqlitePool>>,
    pub(crate) restore_lock: Arc<tokio::sync::Mutex<()>>,
}

impl SharedPool {
    #[must_use]
    pub fn new(pool: SqlitePool) -> Self {
        SharedPool {
            inner: Arc::new(RwLock::new(pool)),
            restore_lock: Arc::default(),
        }
    }

    /// # Panics
    ///
    /// Panics if the pool lock is poisoned (a prior holder panicked while
    /// holding it). Poisoning is fatal by design: under the release profile
    /// (`panic = "unwind"`, see root `Cargo.toml`) the panic unwinds through
    /// the Tauri command boundary and surfaces as a window error, and the
    /// process cannot safely continue with a suspect pool.
    #[must_use]
    pub fn get(&self) -> SqlitePool {
        self.inner.read().expect("pool lock poisoned").clone()
    }

    /// Install a new pool, draining the displaced one.
    ///
    /// Restore closes the live pool before replacing the file. Closing an
    /// already-drained pool here is safe.
    ///
    /// # Panics
    ///
    /// Panics if the pool lock is poisoned; see [`SharedPool::get`].
    pub async fn replace_draining(&self, pool: SqlitePool) {
        let old = {
            let mut guard = self.inner.write().expect("pool lock poisoned");
            std::mem::replace(&mut *guard, pool)
        };
        old.close().await;
    }
}

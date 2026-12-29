use tauri::{AppHandle, Manager, State};

use crate::commands::AppState;
use crate::commands::{check_byte_len, MAX_PASSPHRASE_BYTES};
use offering_application::error::AppErrorDto;
use offering_domain::entities::backup::Backup;

/// Tauri path errors name OS directories: return a generic internal error
/// instead of leaking paths to the `WebView` (plan Phase 8.1). The detail is
/// logged, never shown.
fn internal_dir_error(e: &tauri::Error) -> AppErrorDto {
    tracing::error!(detail = %e, "application directory unavailable");
    AppErrorDto {
        code: "internal".into(),
        message: "application directory unavailable".into(),
    }
}

/// # Errors
///
/// Returns a user-facing error string if authentication fails, validation rejects the input, or the service call fails.
#[tauri::command(rename_all = "snake_case")]
pub async fn create_backup(
    state: State<'_, AppState>,
    app: AppHandle,
    passphrase: String,
) -> Result<Backup, AppErrorDto> {
    let (_operation, actor) = with_actor!(state);
    check_byte_len(&passphrase, MAX_PASSPHRASE_BYTES, "passphrase").map_err(AppErrorDto::from)?;
    let backup_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| internal_dir_error(&e))?
        .join("backups");
    state
        .services
        .backups
        .create_backup(&actor, &backup_dir, &passphrase)
        .await
        .map_err(AppErrorDto::from)
}

/// # Errors
///
/// Returns a user-facing error string if authentication fails, validation rejects the input, or the service call fails.
#[tauri::command(rename_all = "snake_case")]
pub async fn list_backups(
    state: State<'_, AppState>,
    include_safety: Option<bool>,
) -> Result<Vec<Backup>, AppErrorDto> {
    let (_operation, actor) = with_actor!(state);
    let backups = &state.services.backups;
    if include_safety.unwrap_or(false) {
        backups.restore_choices(&actor).await
    } else {
        backups.list_backups(&actor).await
    }
    .map_err(AppErrorDto::from)
}

/// # Errors
///
/// Returns a user-facing error string if authentication fails, validation rejects the input, or the service call fails.
#[tauri::command(rename_all = "snake_case")]
pub async fn prune_expired_backups(state: State<'_, AppState>) -> Result<usize, AppErrorDto> {
    // Same permission as backup creation (`can_backup`: Admin or Trustee —
    // enforced in the service). Deletion here is expiry-driven with a
    // keep-2-latest safety floor, not arbitrary destruction.
    let (_operation, actor) = with_actor!(state);
    state
        .services
        .backups
        .prune_expired_backups(&actor)
        .await
        .map_err(AppErrorDto::from)
}

/// # Errors
///
/// Returns a user-facing error string if authentication fails, validation rejects the input, or the service call fails.
#[tauri::command(rename_all = "snake_case")]
pub async fn restore_backup(
    state: State<'_, AppState>,
    app: AppHandle,
    backup_path: String,
    passphrase: String,
) -> Result<(), AppErrorDto> {
    check_byte_len(&passphrase, MAX_PASSPHRASE_BYTES, "passphrase").map_err(AppErrorDto::from)?;
    // The fair write lock drains existing commands and stops new readers.
    // Authenticate after the drain so a queued restore cannot reuse a stale session.
    let _exclusive = state.operations.write().await;
    let actor = super::session_actor(&state)
        .await
        .map_err(AppErrorDto::from)?;
    let app_data = app
        .path()
        .app_data_dir()
        .map_err(|e| internal_dir_error(&e))?;
    let db_path = app_data.join("offering_recorder.sqlite");
    let safety_dir = app_data.join("pre_restore");

    let resolved = offering_infrastructure::backup::resolve_restore_path(
        &app_data,
        std::path::Path::new(&backup_path),
    )
    .map_err(|_| AppErrorDto {
        code: "validation".into(),
        message: "Choose an existing backup or a pre-restore safety copy.".into(),
    })?;
    state
        .services
        .backups
        .restore_backup(&actor, &db_path, &resolved, &safety_dir, &passphrase)
        .await
        .map_err(AppErrorDto::from)?;
    // The restored database may have a different user table.
    *state
        .session
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    Ok(())
}

use offering_infrastructure::{PasswordHasherService, SqliteBackupStorage, SqliteStore};
use offering_recorder_lib::commands::{self, AppState};

use std::sync::Mutex;
use tauri::test::{get_ipc_response, mock_builder, mock_context, noop_assets};
use tauri::Manager;

#[test]
fn dispatch_svelte_arguments_and_pause_commands_during_restore() {
    let store = tauri::async_runtime::block_on(async {
        SqliteStore::from_pool(offering_infrastructure::connect_in_memory().await.unwrap())
    });
    let store_ref: &'static SqliteStore = Box::leak(Box::new(store));
    let hasher: &'static PasswordHasherService = Box::leak(Box::new(PasswordHasherService));
    let backup_storage: &'static SqliteBackupStorage =
        Box::leak(Box::new(SqliteBackupStorage::new(store_ref.pool.clone())));
    let services = offering_application::services::Services::new(
        &store_ref.users,
        &store_ref.meetings,
        &store_ref.offerings,
        &store_ref.donors,
        &store_ref.donations,
        &store_ref.gift_aid,
        &store_ref.declaration_amendments,
        &store_ref.gasds_claims,
        &store_ref.community_buildings,
        &store_ref.bank_deposits,
        &store_ref.amendments,
        &store_ref.reports,
        &store_ref.backups,
        &store_ref.audit,
        hasher,
        backup_storage,
    );
    let state = AppState {
        services,
        session: Mutex::new(None),
        store: Mutex::new(store_ref),
        operations: tokio::sync::RwLock::new(()),
    };
    let app = mock_builder()
        .manage(state)
        .invoke_handler(tauri::generate_handler![
            commands::bootstrap,
            commands::import_donors_csv
        ])
        .build(mock_context(noop_assets()))
        .unwrap();
    let webview = tauri::WebviewWindowBuilder::new(&app, "main", tauri::WebviewUrl::default())
        .build()
        .unwrap();
    let run = |cmd: &str, body| {
        get_ipc_response(
            &webview,
            tauri::webview::InvokeRequest {
                cmd: cmd.into(),
                callback: tauri::ipc::CallbackFn(0),
                error: tauri::ipc::CallbackFn(1),
                url: "tauri://localhost/".parse().unwrap(),
                body: tauri::ipc::InvokeBody::Json(body),
                headers: tauri::http::HeaderMap::default(),
                invoke_key: tauri::test::INVOKE_KEY.to_string(),
            },
        )
    };

    let wire: serde_json::Value = serde_json::from_str(include_str!("wire.json")).unwrap();
    let state = app.state::<AppState>();
    {
        let _restore = state.operations.try_write().unwrap();
        let blocked = run("bootstrap", wire["bootstrap"].clone()).unwrap_err();
        assert_eq!(blocked["code"], "unavailable");
    }
    run("bootstrap", wire["bootstrap"].clone()).expect("required display_name must arrive");
    {
        let _restore = state.operations.try_write().unwrap();
        let blocked = run("import_donors_csv", wire["import_donors_csv"].clone()).unwrap_err();
        assert_eq!(blocked["code"], "unavailable");
    }
    let result = run("import_donors_csv", wire["import_donors_csv"].clone())
        .unwrap()
        .deserialize::<serde_json::Value>()
        .unwrap();
    let note = result["basis_note"].as_str().unwrap();
    assert!(
        note.contains("Consent"),
        "optional lawful_basis was lost: {note}"
    );
}

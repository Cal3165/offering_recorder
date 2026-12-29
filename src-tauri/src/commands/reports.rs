use chrono::NaiveDate;
use tauri::State;

use crate::commands::parse_uuid;
use crate::commands::AppState;
use offering_application::error::AppErrorDto;
use offering_application::retention::RetentionReport;
use offering_domain::tax_year::TaxYear;
use offering_persistence::{
    BookkeepingEntry, DonorReportEntry, GasdsReportEntry, GdprReport, GiftAidReportEntry,
};

/// # Errors
///
/// Returns a user-facing error string if authentication fails, validation rejects the input, or the service call fails.
#[tauri::command(rename_all = "snake_case")]
pub async fn bookkeeping_report(
    state: State<'_, AppState>,
    start: NaiveDate,
    end: NaiveDate,
    meeting_id: Option<String>,
) -> Result<Vec<BookkeepingEntry>, AppErrorDto> {
    let (_operation, actor) = with_actor!(state);
    let meeting_id = meeting_id.map(|s| parse_uuid(&s)).transpose()?;
    state
        .services
        .reports
        .bookkeeping_report(&actor, start, end, meeting_id)
        .await
        .map_err(AppErrorDto::from)
}

/// # Errors
///
/// Returns a user-facing error string if authentication fails, validation rejects the input, or the service call fails.
#[tauri::command(rename_all = "snake_case")]
pub async fn donor_report(
    state: State<'_, AppState>,
    start: NaiveDate,
    end: NaiveDate,
) -> Result<Vec<DonorReportEntry>, AppErrorDto> {
    let (_operation, actor) = with_actor!(state);
    state
        .services
        .reports
        .donor_report(&actor, start, end)
        .await
        .map_err(AppErrorDto::from)
}

/// # Errors
///
/// Returns a user-facing error string if authentication fails, validation rejects the input, or the service call fails.
#[tauri::command(rename_all = "snake_case")]
pub async fn gift_aid_report(
    state: State<'_, AppState>,
    tax_year: TaxYear,
) -> Result<Vec<GiftAidReportEntry>, AppErrorDto> {
    let (_operation, actor) = with_actor!(state);
    state
        .services
        .reports
        .gift_aid_report(&actor, tax_year)
        .await
        .map_err(AppErrorDto::from)
}

/// Gift Aid claim readiness for a tax year: eligible total plus
/// past/near-deadline warnings (plan Phase 6.1; feeds the dashboard warning).
/// # Errors
///
/// Returns a user-facing error string if authentication fails, validation rejects the input, or the service call fails.
#[tauri::command(rename_all = "snake_case")]
pub async fn gift_aid_readiness(
    state: State<'_, AppState>,
    tax_year: TaxYear,
) -> Result<offering_application::reports::GiftAidReadiness, AppErrorDto> {
    let (_operation, actor) = with_actor!(state);
    state
        .services
        .reports
        .gift_aid_readiness(&actor, tax_year)
        .await
        .map_err(AppErrorDto::from)
}

/// # Errors
///
/// Returns a user-facing error string if authentication fails, validation rejects the input, or the service call fails.
#[tauri::command(rename_all = "snake_case")]
pub async fn gasds_report(
    state: State<'_, AppState>,
    start: NaiveDate,
    end: NaiveDate,
) -> Result<Vec<GasdsReportEntry>, AppErrorDto> {
    let (_operation, actor) = with_actor!(state);
    state
        .services
        .reports
        .gasds_report(&actor, start, end)
        .await
        .map_err(AppErrorDto::from)
}

/// # Errors
///
/// Returns a user-facing error string if authentication fails, validation rejects the input, or the service call fails.
#[tauri::command(rename_all = "snake_case")]
pub async fn gdpr_report(
    state: State<'_, AppState>,
    donor_id: String,
) -> Result<GdprReport, AppErrorDto> {
    let (_operation, actor) = with_actor!(state);
    let id = parse_uuid(&donor_id)?;
    state
        .services
        .reports
        .gdpr_report(&actor, id)
        .await
        .map_err(AppErrorDto::from)
}

/// # Errors
///
/// Returns a user-facing error string if authentication fails, validation rejects the input, or the service call fails.
#[tauri::command(rename_all = "snake_case")]
pub async fn deposit_report(
    state: State<'_, AppState>,
    start: NaiveDate,
    end: NaiveDate,
) -> Result<Vec<offering_domain::entities::BankDeposit>, AppErrorDto> {
    let (_operation, actor) = with_actor!(state);
    state
        .services
        .reports
        .deposit_report(&actor, start, end)
        .await
        .map_err(AppErrorDto::from)
}

/// # Errors
///
/// Returns a user-facing error string if authentication fails, validation rejects the input, or the service call fails.
#[tauri::command(rename_all = "snake_case")]
pub async fn retention_report(state: State<'_, AppState>) -> Result<RetentionReport, AppErrorDto> {
    let (_operation, actor) = with_actor!(state);
    state
        .services
        .retention
        .report(&actor)
        .await
        .map_err(AppErrorDto::from)
}

/// # Errors
///
/// Returns a user-facing error string if authentication fails, validation rejects the input, or the service call fails.
#[tauri::command(rename_all = "snake_case")]
pub async fn export_iif(
    state: State<'_, AppState>,
    start: NaiveDate,
    end: NaiveDate,
) -> Result<String, AppErrorDto> {
    let (_operation, actor) = with_actor!(state);
    state
        .services
        .reports
        .iif_export(&actor, start, end)
        .await
        .map_err(AppErrorDto::from)
}

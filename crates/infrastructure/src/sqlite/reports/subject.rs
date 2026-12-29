//! A subject's original and amended gift history. Ledger amounts use current
//! gifts, but subject access also preserves the record of withdrawn gifts.

use super::{
    invalid_data, map_db_err, row_to_amendment, row_to_declaration, row_to_donor, rows_for_ids,
};
use crate::sqlite::audit::row_to_event;
use crate::sqlite::declaration_amendments::row_to_declaration_amendment;
use crate::sqlite::donations::row_to_donation;
use offering_domain::entities::amendment::AmendmentChange;
use offering_domain::{Amendment, AuditEvent, Donation, OfferingNumber, Signature};
use offering_persistence::{GdprDonation, GdprReport, RepoResult};
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

pub(super) async fn report(conn: &mut SqliteConnection, donor_id: Uuid) -> RepoResult<GdprReport> {
    let row = sqlx::query("SELECT * FROM donors WHERE id = ?")
        .bind(donor_id)
        .fetch_one(&mut *conn)
        .await
        .map_err(map_db_err)?;
    let donor = row_to_donor(&row)?;
    let mut donations = original_gifts(conn, donor_id).await?;
    let mut entities = HashSet::from([("Donor", donor_id), ("Report", donor_id)]);
    // Direct donation events describe the original entry. A correction can
    // reuse its ID when transferring a gift to someone else. The new owner's
    // audit history starts with the amendment, not the prior owner's entry.
    entities.extend(donations.iter().map(|g| ("Donation", g.donation.id)));
    let amendments = append_amended_gifts(conn, donor_id, &mut donations).await?;
    let gift_aid_declarations = sqlx::query(
        "SELECT * FROM gift_aid_declarations WHERE donor_id = ? ORDER BY effective_from",
    )
    .bind(donor_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(map_db_err)?
    .iter()
    .map(row_to_declaration)
    .collect::<RepoResult<Vec<_>>>()?;
    let declaration_amendments = sqlx::query(
        "SELECT da.* FROM declaration_amendments da
         JOIN gift_aid_declarations g ON g.id = da.declaration_id
         WHERE g.donor_id = ? ORDER BY da.created_at",
    )
    .bind(donor_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(map_db_err)?
    .iter()
    .map(row_to_declaration_amendment)
    .collect::<RepoResult<Vec<_>>>()?;

    entities.extend(amendments.iter().map(|a| ("Amendment", a.id())));
    entities.extend(
        gift_aid_declarations
            .iter()
            .map(|d| ("GiftAidDeclaration", d.id)),
    );
    entities.extend(
        declaration_amendments
            .iter()
            .map(|a| ("DeclarationAmendment", a.id)),
    );
    let audit_events = audit_history(conn, &entities).await?;
    Ok(GdprReport {
        donor,
        donations,
        gift_aid_declarations,
        declaration_amendments,
        amendments,
        audit_events,
    })
}

fn gift_record(row: &SqliteRow, donation: Donation) -> RepoResult<GdprDonation> {
    Ok(GdprDonation {
        donation,
        offering_number: OfferingNumber::new(row.get("offering_number")).map_err(invalid_data)?,
        offering_date: row.get("offering_date"),
        meeting_name: row.get("meeting_name"),
    })
}

async fn original_gifts(
    conn: &mut SqliteConnection,
    donor_id: Uuid,
) -> RepoResult<Vec<GdprDonation>> {
    sqlx::query(
        "SELECT d.*, o.offering_number, o.created_at AS offering_date, m.name AS meeting_name
         FROM donations d JOIN offerings o ON o.id = d.offering_id
         JOIN meetings m ON m.id = o.meeting_id WHERE d.donor_id = ?",
    )
    .bind(donor_id)
    .fetch_all(conn)
    .await
    .map_err(map_db_err)?
    .iter()
    .map(|row| gift_record(row, row_to_donation(row)?))
    .collect()
}

async fn append_amended_gifts(
    conn: &mut SqliteConnection,
    donor_id: Uuid,
    donations: &mut Vec<GdprDonation>,
) -> RepoResult<Vec<Amendment>> {
    let mut active: HashMap<Uuid, HashSet<Uuid>> = HashMap::new();
    for record in donations.iter() {
        let gift = &record.donation;
        active.entry(gift.offering_id).or_default().insert(gift.id);
    }

    // A donor may appear only inside the JSON change list. Follow additions
    // and removals in approval order, then show pending proposals separately
    // without letting them change membership or create booked gifts.
    let rows = sqlx::query(
        "SELECT a.*, o.offering_number, o.created_at AS offering_date, m.name AS meeting_name
         FROM amendments a JOIN offerings o ON o.id = a.offering_id
         JOIN meetings m ON m.id = o.meeting_id
         ORDER BY a.offering_id, a.approval_seq IS NULL, a.approval_seq, a.created_at, a.rowid",
    )
    .fetch_all(conn)
    .await
    .map_err(map_db_err)?;
    let mut amendments = Vec::new();
    for row in rows {
        let amendment = row_to_amendment(&row)?;
        let ids = active.entry(amendment.offering_id()).or_default();
        // A standalone attendance correction is collection context. A
        // headcount bundled with another donor's change must not pull that
        // amendment or its audit metadata into this subject's report.
        let attendance_only = !ids.is_empty()
            && amendment
                .changes()
                .iter()
                .all(|c| matches!(c, AmendmentChange::SetAttendance(_)));
        let mut changes = Vec::new();
        for change in amendment.changes() {
            match change {
                AmendmentChange::AddDonation(gift) if gift.donor_id == Some(donor_id) => {
                    if amendment.is_approved() {
                        ids.insert(gift.id);
                        donations.push(gift_record(&row, gift.clone())?);
                    }
                }
                AmendmentChange::RemoveDonation(id) if ids.contains(id) => {
                    if amendment.is_approved() {
                        ids.remove(id);
                    }
                }
                AmendmentChange::SetAttendance(_) if attendance_only => {}
                _ => continue,
            }
            changes.push(change.clone());
        }
        if !changes.is_empty() {
            amendments.push(scoped_amendment(&amendment, changes)?);
        }
    }
    donations.sort_by_key(|g| (g.donation.created_at, g.donation.id));
    Ok(amendments)
}

fn scoped_amendment(source: &Amendment, changes: Vec<AmendmentChange>) -> RepoResult<Amendment> {
    // Free-text reasons and guest signatures can identify other donors.
    let signature = |s: &Signature| Signature {
        user_name: "[withheld]".into(),
        ..s.clone()
    };
    Amendment::reconstitute(
        source.id(),
        source.offering_id(),
        "[shared reason withheld]".into(),
        changes,
        source.created_by(),
        source.created_at(),
        source.counter_signature().map(signature),
        source.checker_signature().map(signature),
        source.status(),
        source.approved_by(),
        source.approved_at(),
        source.updated_at(),
    )
    .map_err(invalid_data)
}

async fn audit_history(
    conn: &mut SqliteConnection,
    entities: &HashSet<(&str, Uuid)>,
) -> RepoResult<Vec<AuditEvent>> {
    // Even a donation-keyed audit snapshot can hold an entire offering.
    // Project only event metadata, never free text or unscoped snapshots.
    let ids: HashSet<_> = entities.iter().map(|&(_, id)| id).collect();
    let rows = rows_for_ids(
        conn,
        "SELECT id, user_id, timestamp, action, entity, entity_id,
                NULL AS old_state, NULL AS new_state, NULL AS reason
         FROM audit_events WHERE entity_id",
        &ids.into_iter().collect::<Vec<_>>(),
    )
    .await?;
    let mut events = Vec::new();
    for row in rows {
        let event = row_to_event(&row)?;
        if event
            .entity_id
            .is_some_and(|id| entities.contains(&(event.entity.as_str(), id)))
        {
            events.push(event);
        }
    }
    events.sort_by_key(|event| (event.timestamp, event.id));
    Ok(events)
}

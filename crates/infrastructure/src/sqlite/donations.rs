use super::{from_json, map_db_err, to_json};
use crate::SharedPool;
use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, Utc};
use offering_domain::donation_type::DonationType;
use offering_domain::entities::amendment::AmendmentChange;
use offering_domain::entities::cash_denomination::{CashTotal, Denomination};
use offering_domain::entities::donation::{Donation, DonationClassification};
use offering_domain::money::Money;
use offering_domain::payment_method::PaymentMethod;
use offering_persistence::{
    DonationHistory, DonationRepository, RepoError, RepoResult, RetainedDonation,
};
use sqlx::sqlite::SqliteRow;
use sqlx::{Pool, Row, Sqlite};
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct SqliteDonationRepository {
    pool: SharedPool,
}

impl SqliteDonationRepository {
    #[must_use]
    pub fn new(pool: SharedPool) -> Self {
        SqliteDonationRepository { pool }
    }
}

/// # Errors
///
/// Returns [`RepoError`] if the database operation fails or stored data is invalid.
pub fn row_to_donation(row: &SqliteRow) -> Result<Donation, RepoError> {
    let donation_type: DonationType = from_json(&row.get::<String, _>("donation_type"))?;
    let payment_method: PaymentMethod = from_json(&row.get::<String, _>("payment_method"))?;
    let classification: DonationClassification =
        from_json(&row.get::<String, _>("classification"))?;
    let amount_pence: i64 = row.get("amount_pence");
    // Validated decode (Phase 3.2): a negative in storage is corrupt data,
    // surfaced as InvalidData — never an unchecked negative Money.
    let amount =
        Money::from_pence(amount_pence).map_err(|e| RepoError::InvalidData(e.to_string()))?;
    Ok(Donation {
        id: row.get("id"),
        donor_id: row.get("donor_id"),
        offering_id: row.get("offering_id"),
        amount,
        donation_type,
        payment_method,
        classification,
        reference: row.get("reference"),
        cash_denominations: None,
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
        date: {
            let raw: Option<String> = row.get("date");
            match raw.as_deref() {
                Some(value) if !value.is_empty() => NaiveDate::parse_from_str(value, "%F")
                    .map_err(|e| {
                        RepoError::InvalidData(format!("invalid donation date {value:?}: {e}"))
                    })?,
                _ => row.get::<DateTime<Utc>, _>("created_at").date_naive(),
            }
        },
    })
}

impl SqliteDonationRepository {
    /// Attach denomination breakdowns to parsed rows with ONE query instead of
    /// N per-donation round trips (plan Phase 8; mirrors the offering batch
    /// loaders).
    async fn attach_breakdowns(
        &self,
        rows: Vec<sqlx::sqlite::SqliteRow>,
    ) -> RepoResult<Vec<Donation>> {
        use sqlx::Row as _;
        let mut out = Vec::with_capacity(rows.len());
        let mut ids = Vec::with_capacity(rows.len());
        for row in &rows {
            let mut donation = row_to_donation(row)?;
            ids.push(donation.id);
            donation.cash_denominations = None;
            out.push(donation);
        }
        if ids.is_empty() {
            return Ok(out);
        }
        // Chunked (plan Phase 4.5): one statement per 500 ids.
        let pool = self.pool.get();
        let mut totals: std::collections::HashMap<Uuid, CashTotal> =
            std::collections::HashMap::new();
        for chunk in ids.chunks(super::IN_CHUNK_SIZE) {
            let placeholders = super::in_placeholders(chunk.len());
            let query = format!(
                "SELECT donation_id, denomination, count FROM donation_cash_denominations WHERE donation_id IN ({placeholders})"
            );
            // The interpolated fragment contains only bind placeholders.
            let mut q = sqlx::query(sqlx::AssertSqlSafe(query));
            for id in chunk {
                q = q.bind(id);
            }
            let breakdown_rows = q.fetch_all(&pool).await.map_err(map_db_err)?;
            for row in breakdown_rows {
                let did: Uuid = row.get("donation_id");
                let denom: Denomination = super::from_json(&row.get::<String, _>("denomination"))?;
                let count: u32 = row.get("count");
                totals.entry(did).or_default().set(denom, count);
            }
        }
        for donation in &mut out {
            if let Some(total) = totals.remove(&donation.id) {
                donation.cash_denominations = Some(total);
            }
        }
        Ok(out)
    }
}

pub(crate) async fn load_cash_breakdown(
    pool: &Pool<Sqlite>,
    donation_id: Uuid,
) -> RepoResult<Option<CashTotal>> {
    let rows = sqlx::query(
        "SELECT denomination, count FROM donation_cash_denominations WHERE donation_id = ?",
    )
    .bind(donation_id)
    .fetch_all(pool)
    .await
    .map_err(map_db_err)?;
    let mut total = CashTotal::new();
    for row in rows {
        let denom: Denomination = from_json(&row.get::<String, _>("denomination"))?;
        let count: u32 = row.get("count");
        total.set(denom, count);
    }
    if total.iter().next().is_none() {
        Ok(None)
    } else {
        Ok(Some(total))
    }
}

async fn persist_cash_denominations(
    conn: &mut sqlx::SqliteConnection,
    donation_id: Uuid,
    breakdown: Option<&CashTotal>,
) -> RepoResult<()> {
    sqlx::query("DELETE FROM donation_cash_denominations WHERE donation_id = ?")
        .bind(donation_id)
        .execute(&mut *conn)
        .await
        .map_err(map_db_err)?;
    if let Some(total) = breakdown {
        for (denom, count) in total.iter() {
            sqlx::query(
                "INSERT INTO donation_cash_denominations (donation_id, denomination, count) VALUES (?, ?, ?)",
            )
            .bind(donation_id)
            .bind(to_json(denom)?)
            .bind(*count)
            .execute(&mut *conn)
            .await
            .map_err(map_db_err)?;
        }
    }
    Ok(())
}

#[async_trait]
impl DonationRepository for SqliteDonationRepository {
    async fn create(&self, donation: Donation) -> RepoResult<Donation> {
        // One transaction: a donation whose denomination rows failed to write
        // must not exist with an amount that matches no stored breakdown
        // (review R7).
        let mut tx = self.pool.get().begin().await.map_err(map_db_err)?;
        sqlx::query(
            "INSERT INTO donations (id, offering_id, donor_id, amount_pence, donation_type, payment_method, classification, reference, created_at, updated_at, date)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(donation.id)
        .bind(donation.offering_id)
        .bind(donation.donor_id)
        .bind(donation.amount.pence())
        .bind(to_json(&donation.donation_type)?)
        .bind(to_json(&donation.payment_method)?)
        .bind(to_json(&donation.classification)?)
        .bind(&donation.reference)
        .bind(donation.created_at)
        .bind(donation.updated_at)
        .bind(donation.date)
        .execute(&mut *tx)
        .await
        .map_err(map_db_err)?;
        persist_cash_denominations(&mut tx, donation.id, donation.cash_denominations.as_ref())
            .await?;
        tx.commit().await.map_err(map_db_err)?;
        Ok(donation)
    }

    async fn get(&self, id: Uuid) -> RepoResult<Option<Donation>> {
        let row = sqlx::query("SELECT * FROM donations WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool.get())
            .await
            .map_err(map_db_err)?;
        let Some(row) = row else { return Ok(None) };
        let mut donation = row_to_donation(&row)?;
        let breakdown = load_cash_breakdown(&self.pool.get(), donation.id).await?;
        donation.cash_denominations = breakdown;
        Ok(Some(donation))
    }

    async fn list_by_offering(&self, offering_id: Uuid) -> RepoResult<Vec<Donation>> {
        let rows =
            sqlx::query("SELECT * FROM donations WHERE offering_id = ? ORDER BY created_at, id")
                .bind(offering_id)
                .fetch_all(&self.pool.get())
                .await
                .map_err(map_db_err)?;
        self.attach_breakdowns(rows).await
    }

    async fn list_by_donor(&self, donor_id: Uuid) -> RepoResult<Vec<Donation>> {
        let rows =
            sqlx::query("SELECT * FROM donations WHERE donor_id = ? ORDER BY created_at, id")
                .bind(donor_id)
                .fetch_all(&self.pool.get())
                .await
                .map_err(map_db_err)?;
        self.attach_breakdowns(rows).await
    }

    async fn retention_history(&self, donor_id: Option<Uuid>) -> RepoResult<DonationHistory> {
        let mut tx = self.pool.get().begin().await.map_err(map_db_err)?;
        // The evidence triggers include donations, amendments and declarations.
        // Take the revision in the same snapshot as the retention history.
        let evidence_revision =
            sqlx::query_scalar("SELECT revision FROM gasds_evidence WHERE singleton = 1")
                .fetch_one(&mut *tx)
                .await
                .map_err(map_db_err)?;
        let mut gifts = std::collections::BTreeMap::<Uuid, RetainedDonation>::new();
        let mut retain = |row: &SqliteRow, gift: &Donation| {
            // A change of ownership can reuse an ID. Scope by donor before
            // taking the latest date so neither owner loses their history.
            if donor_id.is_some() && donor_id != gift.donor_id {
                return;
            }
            if gifts
                .get(&gift.id)
                .is_some_and(|prior| prior.date > gift.date)
            {
                return;
            }
            gifts.insert(
                gift.id,
                RetainedDonation {
                    id: gift.id,
                    date: gift.date,
                    offering_number: row.get("offering_number"),
                    donation_type: gift.donation_type,
                    payment_method: gift.payment_method,
                },
            );
        };
        let originals = sqlx::query(
            "SELECT d.*, o.offering_number FROM donations d
             JOIN offerings o ON o.id = d.offering_id
             WHERE ? IS NULL OR d.donor_id = ?",
        )
        .bind(donor_id)
        .bind(donor_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(map_db_err)?;
        for row in originals {
            retain(&row, &row_to_donation(&row)?);
        }
        // Unlike a current ledger, removals never shorten retention.
        let amendments = sqlx::query(
            r#"SELECT a.changes, o.offering_number FROM amendments a
               JOIN offerings o ON o.id = a.offering_id
               WHERE a.status = '"Approved"' ORDER BY a.offering_id, a.approval_seq"#,
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(map_db_err)?;
        for row in amendments {
            let changes: Vec<AmendmentChange> = from_json(row.get("changes"))?;
            for change in changes {
                if let AmendmentChange::AddDonation(gift) = change {
                    retain(&row, &gift);
                }
            }
        }
        tx.commit().await.map_err(map_db_err)?;
        Ok(DonationHistory {
            donations: gifts.into_values().collect(),
            evidence_revision,
        })
    }

    async fn delete_by_offering(&self, offering_id: Uuid) -> RepoResult<()> {
        sqlx::query("DELETE FROM donations WHERE offering_id = ?")
            .bind(offering_id)
            .execute(&self.pool.get())
            .await
            .map_err(map_db_err)?;
        Ok(())
    }

    async fn delete(&self, id: Uuid) -> RepoResult<()> {
        // Phase 4.4: deleting a donation that is not there is NotFound, not a
        // silent no-op.
        let result = sqlx::query("DELETE FROM donations WHERE id = ?")
            .bind(id)
            .execute(&self.pool.get())
            .await
            .map_err(map_db_err)?;
        if result.rows_affected() == 0 {
            return Err(RepoError::NotFound);
        }
        Ok(())
    }

    async fn delete_all(&self) -> RepoResult<()> {
        sqlx::query("DELETE FROM donations")
            .execute(&self.pool.get())
            .await
            .map_err(map_db_err)?;
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::connect_in_memory;

    #[tokio::test]
    async fn create_persists_donation_with_breakdown_atomically() {
        let pool = connect_in_memory().await.unwrap();
        let now = Utc::now().to_rfc3339();
        let meeting = Uuid::new_v4();
        sqlx::query("INSERT INTO meetings (id, name, day_of_week, time_of_day, is_active, meeting_seq, created_at, updated_at) VALUES (?, 'Test', 0, '10:00', 1, 1, ?, ?)")
            .bind(meeting).bind(&now).bind(&now)
            .execute(&pool)
            .await
            .unwrap();
        let offering = Uuid::new_v4();
        sqlx::query("INSERT INTO offerings (id, meeting_id, offering_number, status, created_at, updated_at) VALUES (?, ?, '1', 'Draft', ?, ?)")
            .bind(offering)
            .bind(meeting)
            .bind(&now)
            .bind(&now)
            .execute(&pool)
            .await
            .unwrap();

        let repo = SqliteDonationRepository::new(SharedPool::new(pool));
        let mut ct = CashTotal::new();
        ct.add(Denomination::Note500p, 2);
        let donation = Donation::loose_cash(offering, ct.clone()).unwrap();
        repo.create(donation.clone()).await.unwrap();

        let loaded = repo.get(donation.id).await.unwrap().unwrap();
        assert_eq!(loaded.amount.pence(), 1000);
        let breakdown = loaded.cash_denominations.expect("breakdown must roundtrip");
        assert_eq!(breakdown.total().pence(), 1000);
    }

    #[tokio::test]
    async fn delete_missing_donation_is_not_found() {
        // Phase 4.4: deleting what is not there is NotFound, not a silent
        // no-op.
        let pool = connect_in_memory().await.unwrap();
        let repo = SqliteDonationRepository::new(SharedPool::new(pool));
        let err = repo.delete(Uuid::new_v4()).await.unwrap_err();
        assert!(
            matches!(err, RepoError::NotFound),
            "expected NotFound, got {err:?}"
        );
    }
}

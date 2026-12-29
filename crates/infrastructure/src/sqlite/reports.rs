mod subject;

use super::amendments::row_to_amendment;
use super::donors::row_to_donor;
use super::gift_aid::row_to_declaration;
use super::{map_db_err, SqliteOfferingRepository};
use crate::SharedPool;
use async_trait::async_trait;
use chrono::{NaiveDate, NaiveTime};
use offering_domain::errors::DomainError;
use offering_domain::gasds::{GasdsCalculator, TaxTreatment};
use offering_domain::tax_year::TaxYear;
use offering_domain::{
    Donation, DonationClassification, Donor, DonorType, GiftAidDeclaration, Money, Offering,
};
use offering_persistence::{
    BookkeepingEntry, DonorReportEntry, GasdsReportEntry, GdprReport, GiftAidReportEntry,
    IifDonationRow, RepoError, RepoResult, ReportRepository,
};
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::RangeInclusive;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct SqliteReportRepository {
    pool: SharedPool,
}

impl SqliteReportRepository {
    #[must_use]
    pub fn new(pool: SharedPool) -> Self {
        SqliteReportRepository { pool }
    }
}

fn invalid_data(error: DomainError) -> RepoError {
    match error {
        DomainError::Validation(message) => RepoError::InvalidData(message),
        other => RepoError::InvalidData(other.to_string()),
    }
}

/// One read transaction per report. A newly approved amendment or a donor
/// edit must not become visible halfway through assembling the schedule.
struct Period {
    dates: RangeInclusive<NaiveDate>,
    offerings: Vec<Offering>,
    meeting_names: HashMap<Uuid, String>,
}

impl Period {
    async fn load(
        conn: &mut SqliteConnection,
        start: NaiveDate,
        end: NaiveDate,
        meeting_id: Option<Uuid>,
    ) -> RepoResult<Self> {
        // An addition can be the only gift in range, even on an offering with
        // no original donations. Include every amended candidate, replay the
        // approved changes, then filter individual gifts in donations().
        let rows = sqlx::query(
            r#"SELECT o.*, m.name AS meeting_name
               FROM offerings o JOIN meetings m ON m.id = o.meeting_id
               WHERE (? IS NULL OR o.meeting_id = ?)
                 AND o.id IN (
                     SELECT offering_id FROM donations WHERE date BETWEEN ? AND ?
                     UNION
                     SELECT offering_id FROM amendments WHERE status = '"Approved"'
                 )"#,
        )
        .bind(meeting_id)
        .bind(meeting_id)
        .bind(start)
        .bind(end)
        .fetch_all(&mut *conn)
        .await
        .map_err(map_db_err)?;
        let meeting_names = rows
            .iter()
            .map(|row| (row.get("meeting_id"), row.get("meeting_name")))
            .collect();
        let mut offerings = SqliteOfferingRepository::assemble_rows(conn, rows).await?;
        let indices: HashMap<_, _> = offerings
            .iter()
            .enumerate()
            .map(|(index, offering)| (offering.id(), index))
            .collect();
        let amendments = sqlx::query(
            r#"SELECT a.* FROM amendments a JOIN offerings o ON o.id = a.offering_id
               WHERE a.status = '"Approved"' AND (? IS NULL OR o.meeting_id = ?)
               ORDER BY a.offering_id, a.approval_seq"#,
        )
        .bind(meeting_id)
        .bind(meeting_id)
        .fetch_all(conn)
        .await
        .map_err(map_db_err)?;
        for row in amendments {
            let amendment = row_to_amendment(&row)?;
            let index = indices
                .get(&amendment.offering_id())
                .ok_or(RepoError::NotFound)?;
            let offering = &mut offerings[*index];
            *offering = offering.apply_amendment(&amendment).map_err(invalid_data)?;
        }
        Ok(Self {
            dates: start..=end,
            offerings,
            meeting_names,
        })
    }

    fn donations(&self) -> impl Iterator<Item = (&Offering, &Donation)> {
        self.offerings.iter().flat_map(|offering| {
            offering
                .donations()
                .iter()
                .filter(|gift| self.dates.contains(&gift.date))
                .map(move |gift| (offering, gift))
        })
    }

    fn donor_ids(&self) -> Vec<Uuid> {
        self.donations()
            .filter_map(|(_, gift)| gift.donor_id)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect()
    }
}

/// All prefixes are static. Only the list of bind placeholders is dynamic.
async fn rows_for_ids(
    conn: &mut SqliteConnection,
    prefix: &'static str,
    ids: &[Uuid],
) -> RepoResult<Vec<SqliteRow>> {
    let mut rows = Vec::new();
    for chunk in ids.chunks(super::IN_CHUNK_SIZE) {
        let sql = format!("{prefix} IN ({})", super::in_placeholders(chunk.len()));
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        for id in chunk {
            query = query.bind(id);
        }
        rows.extend(query.fetch_all(&mut *conn).await.map_err(map_db_err)?);
    }
    Ok(rows)
}

async fn load_donors(
    conn: &mut SqliteConnection,
    ids: &[Uuid],
) -> RepoResult<HashMap<Uuid, Donor>> {
    rows_for_ids(conn, "SELECT * FROM donors WHERE id", ids)
        .await?
        .iter()
        .map(|row| row_to_donor(row).map(|donor| (donor.id, donor)))
        .collect()
}

#[derive(Default)]
struct Declarations(HashMap<Uuid, Vec<GiftAidDeclaration>>);

impl Declarations {
    async fn load(conn: &mut SqliteConnection, ids: &[Uuid]) -> RepoResult<Self> {
        let rows = rows_for_ids(
            conn,
            "SELECT * FROM gift_aid_declarations WHERE donor_id",
            ids,
        )
        .await?;
        let mut result = Self::default();
        for row in rows {
            let declaration = row_to_declaration(&row)?;
            result
                .0
                .entry(declaration.donor_id)
                .or_default()
                .push(declaration);
        }
        Ok(result)
    }

    fn for_gift(&self, donation: &Donation) -> &[GiftAidDeclaration] {
        donation
            .donor_id
            .and_then(|id| self.0.get(&id))
            .map_or(&[], Vec::as_slice)
    }

    fn qualifying(&self, donation: &Donation, donor: &Donor) -> Option<&GiftAidDeclaration> {
        // Use the current taxpayer status, just as GASDS matching does.
        if donor.donor_type != DonorType::Uk
            || donation.classification != DonationClassification::Named
        {
            return None;
        }
        TaxTreatment::claim_declaration(
            donation,
            self.for_gift(donation),
            donation.date.and_time(NaiveTime::MIN).and_utc(),
        )
    }
}

#[async_trait]
impl ReportRepository for SqliteReportRepository {
    async fn bookkeeping_report(
        &self,
        start: NaiveDate,
        end: NaiveDate,
        meeting_id: Option<Uuid>,
    ) -> RepoResult<Vec<BookkeepingEntry>> {
        let mut tx = self.pool.get().begin().await.map_err(map_db_err)?;
        let period = Period::load(&mut tx, start, end, meeting_id).await?;
        tx.commit().await.map_err(map_db_err)?;
        let mut totals = HashMap::new();
        for (_, gift) in period.donations() {
            let entry = totals
                .entry(gift.donation_type)
                .or_insert(BookkeepingEntry {
                    donation_type: gift.donation_type,
                    total: Money::zero(),
                    count: 0,
                });
            entry.total = entry.total.add(&gift.amount).map_err(invalid_data)?;
            entry.count = entry.count.saturating_add(1);
        }
        let mut entries: Vec<_> = totals.into_values().collect();
        entries.sort_by_key(|entry| entry.donation_type.to_string());
        Ok(entries)
    }

    async fn donor_report(
        &self,
        start: NaiveDate,
        end: NaiveDate,
    ) -> RepoResult<Vec<DonorReportEntry>> {
        let mut tx = self.pool.get().begin().await.map_err(map_db_err)?;
        let period = Period::load(&mut tx, start, end, None).await?;
        let ids = period.donor_ids();
        let donors = load_donors(&mut tx, &ids).await?;
        let declarations = Declarations::load(&mut tx, &ids).await?;
        tx.commit().await.map_err(map_db_err)?;
        let mut totals = BTreeMap::new();
        for (_, gift) in period.donations() {
            let Some(donor) = gift.donor_id.and_then(|id| donors.get(&id)) else {
                continue;
            };
            let entry = totals
                .entry((&donor.last_name, &donor.first_name, donor.id))
                .or_insert_with(|| DonorReportEntry {
                    donor_id: donor.id,
                    donor_name: donor.display_name(),
                    address: donor.address.clone(),
                    total_donations: Money::zero(),
                    donation_count: 0,
                    most_recent_donation: None,
                    gift_aid_eligible: false,
                });
            entry.total_donations = entry
                .total_donations
                .add(&gift.amount)
                .map_err(invalid_data)?;
            entry.donation_count = entry.donation_count.saturating_add(1);
            entry.most_recent_donation = entry.most_recent_donation.max(Some(gift.date));
            entry.gift_aid_eligible |= declarations.qualifying(gift, donor).is_some();
        }
        Ok(totals.into_values().collect())
    }

    async fn iif_donation_export(
        &self,
        start: NaiveDate,
        end: NaiveDate,
    ) -> RepoResult<Vec<IifDonationRow>> {
        let mut tx = self.pool.get().begin().await.map_err(map_db_err)?;
        let period = Period::load(&mut tx, start, end, None).await?;
        let donors = load_donors(&mut tx, &period.donor_ids()).await?;
        tx.commit().await.map_err(map_db_err)?;
        let mut gifts: Vec<_> = period.donations().collect();
        gifts.sort_by_key(|(_, gift)| (gift.date, gift.created_at, gift.id));
        Ok(gifts
            .into_iter()
            .map(|(offering, gift)| IifDonationRow {
                donation_date: gift.date,
                offering_number: offering.offering_number().to_string(),
                donor_name: gift
                    .donor_id
                    .and_then(|id| donors.get(&id))
                    .map(Donor::display_name),
                amount_pence: gift.amount.pence(),
                donation_type: gift.donation_type,
                payment_method: gift.payment_method,
            })
            .collect())
    }

    async fn gift_aid_report(&self, tax_year: TaxYear) -> RepoResult<Vec<GiftAidReportEntry>> {
        let mut tx = self.pool.get().begin().await.map_err(map_db_err)?;
        let period =
            Period::load(&mut tx, tax_year.start_date(), tax_year.end_date(), None).await?;
        let ids = period.donor_ids();
        let donors = load_donors(&mut tx, &ids).await?;
        let declarations = Declarations::load(&mut tx, &ids).await?;
        tx.commit().await.map_err(map_db_err)?;
        let mut entries: Vec<_> = period
            .donations()
            .filter_map(|(_, gift)| {
                let donor = donors.get(&gift.donor_id?)?;
                let declaration = declarations.qualifying(gift, donor)?;
                Some(GiftAidReportEntry {
                    donor_id: donor.id,
                    donor_name: declaration.donor_full_name.clone()?,
                    donor_address: declaration.donor_address.clone(),
                    donation_date: gift.date,
                    amount: gift.amount,
                    tax_year: tax_year.clone(),
                })
            })
            .collect();
        entries.sort_by(|a, b| {
            (&a.donor_name, a.donation_date).cmp(&(&b.donor_name, b.donation_date))
        });
        Ok(entries)
    }

    async fn gasds_report(
        &self,
        start: NaiveDate,
        end: NaiveDate,
    ) -> RepoResult<Vec<GasdsReportEntry>> {
        let mut tx = self.pool.get().begin().await.map_err(map_db_err)?;
        let period = Period::load(&mut tx, start, end, None).await?;
        let declarations = Declarations::load(&mut tx, &period.donor_ids()).await?;
        tx.commit().await.map_err(map_db_err)?;
        let mut totals = BTreeMap::new();
        for (offering, gift) in period.donations() {
            let meeting_id = offering.meeting_id();
            let entry = totals
                .entry(meeting_id)
                .or_insert_with(|| GasdsReportEntry {
                    meeting_id,
                    meeting_name: period.meeting_names[&meeting_id].clone(),
                    attendance: None,
                    eligible_amount: Money::zero(),
                    eligible_before_matching: Money::zero(),
                });
            // Largest single collection, only for offerings with in-range
            // gifts. Matching and annual allowances belong to claim readiness.
            entry.attendance = entry
                .attendance
                .max(offering.attendance().filter(|n| *n > 0));
            let eval = GasdsCalculator::evaluate_donation(gift, declarations.for_gift(gift))
                .map_err(invalid_data)?;
            entry.eligible_amount = entry
                .eligible_amount
                .add(&eval.eligible_amount)
                .map_err(invalid_data)?;
            entry.eligible_before_matching = entry.eligible_amount;
        }
        Ok(totals.into_values().collect())
    }

    async fn gdpr_report(&self, donor_id: Uuid) -> RepoResult<GdprReport> {
        let mut tx = self.pool.get().begin().await.map_err(map_db_err)?;
        let report = subject::report(&mut tx, donor_id).await?;
        tx.commit().await.map_err(map_db_err)?;
        Ok(report)
    }
}

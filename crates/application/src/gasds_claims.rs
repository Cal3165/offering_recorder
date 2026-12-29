use chrono::{DateTime, Utc};
use offering_domain::entities::audit_event::AuditAction;
use offering_domain::entities::bank_deposit::BankDeposit;
use offering_domain::entities::donor::DonorType;
use offering_domain::entities::gasds_claim::{
    matching_limit, GasdsClaim, GasdsClaimItem, GasdsClaimMethod, GasdsClaimStatus,
};
use offering_domain::entities::gift_aid::GiftAidDeclaration;
use offering_domain::entities::offering::Offering;
use offering_domain::entities::user::User;
use offering_domain::gasds::{GasdsCalculator, TaxTreatment};
use offering_domain::money::Money;
use offering_domain::payment_method::PaymentMethod;
use offering_domain::tax_year::TaxYear;
use offering_persistence::{
    AmendmentRepository, AuditRepository, BankDepositRepository, CommunityBuildingRepository,
    DonorRepository, GasdsClaimRepository, GiftAidRepository, MeetingRepository,
    OfferingRepository,
};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

use crate::audit::AuditLog;
use crate::error::{unauthorized, AppError, AppResult};
use crate::permissions::{can_manage_gift_aid, can_view_claims};
use crate::validation::ValidationService;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ClaimReadinessItem {
    pub donation_id: Uuid,
    pub donation_date: DateTime<Utc>,
    pub amount: Money,
    pub tax_treatment: TaxTreatment,
    pub banked: bool,
    pub exclusion_reason: Option<String>,
}

impl ClaimReadinessItem {
    #[must_use]
    pub fn is_claimable(&self) -> bool {
        self.tax_treatment == TaxTreatment::Gasds && self.banked && self.amount.is_positive()
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default)]
pub struct ClaimReadiness {
    pub tax_year: Option<TaxYear>,
    pub gift_aid_amount: Money,
    pub gasds_eligible_amount: Money,
    pub unbanked_cash_amount: Money,
    pub matching_limit: Money,
    pub claimable_amount: Money,
    pub gift_aid_deadline: Option<chrono::NaiveDate>,
    pub gasds_deadline: Option<chrono::NaiveDate>,
    pub warnings: Vec<String>,
    pub items: Vec<ClaimReadinessItem>,
}

/// A pending deposit contributes its item snapshot. Explicit bank actuals
/// take precedence, including £0. With several cash offerings on a short
/// deposit, the missing pence cannot be assigned to a particular offering.
#[derive(Clone, Copy)]
enum CashReceipt {
    Banked(Money),
    OnHold(Uuid),
}

fn cash_evidence(deposits: &[BankDeposit]) -> AppResult<HashMap<Uuid, CashReceipt>> {
    let mut cash = HashMap::new();
    for deposit in deposits {
        let short =
            deposit.has_recorded_actuals() && deposit.actual_cash < deposit.expected_cash()?;
        let ambiguous = short
            && deposit
                .items
                .iter()
                .filter(|i| i.cash_amount.is_positive())
                .count()
                > 1;
        for item in &deposit.items {
            let amount = if ambiguous && item.cash_amount.is_positive() {
                CashReceipt::OnHold(deposit.id)
            } else if short {
                CashReceipt::Banked(item.cash_amount.min(deposit.actual_cash))
            } else {
                CashReceipt::Banked(item.cash_amount)
            };
            cash.insert(item.offering_id, amount);
        }
    }
    Ok(cash)
}

/// The matching basis is shared across the whole year. The annual ceiling
/// applies separately to the nationwide schedule and each community building.
#[derive(Default)]
struct Reservations {
    total: Money,
    in_scope: Money,
    by_donation: HashMap<Uuid, Money>,
}

impl Reservations {
    fn from_claims(
        claims: &[GasdsClaim],
        building: Option<Uuid>,
        exclude: Option<Uuid>,
    ) -> AppResult<Self> {
        let mut reserved = Self::default();
        for claim in claims
            .iter()
            .filter(|c| c.status != GasdsClaimStatus::Rejected && Some(c.id) != exclude)
        {
            reserved.total = reserved.total.add(&claim.claimable_amount)?;
            let same_scope = match claim.method {
                GasdsClaimMethod::Nationwide => building.is_none(),
                // Old community claims recorded no building. Conservatively
                // charge their total to every building rather than guess.
                GasdsClaimMethod::CommunityBuildings => {
                    building.is_some()
                        && (claim.community_building_id.is_none()
                            || building == claim.community_building_id)
                }
            };
            if same_scope {
                reserved.in_scope = reserved.in_scope.add(&claim.claimable_amount)?;
            }
            // New schedules record exactly the allocated pence per gift.
            // Old, capped schedules listed whole gifts without saying which
            // were claimed. Keep those gifts reserved until a draft is rejected.
            for item in &claim.items {
                let amount = reserved.by_donation.entry(item.donation_id).or_default();
                *amount = amount.add(&item.amount)?;
            }
        }
        Ok(reserved)
    }

    fn apply(&self, readiness: &mut ClaimReadiness, tax_year: &TaxYear) -> AppResult<()> {
        let annual = GasdsClaim::annual_limit_for_tax_year(tax_year);
        let gross_match = matching_limit(
            &readiness.gift_aid_amount,
            &Money::from_pence(i64::MAX)?,
            tax_year,
        );
        readiness.matching_limit =
            remaining(gross_match, self.total)?.min(remaining(annual, self.in_scope)?);
        readiness.gasds_eligible_amount = Money::zero();
        for item in &mut readiness.items {
            if item.is_claimable() {
                if let Some(used) = self.by_donation.get(&item.donation_id) {
                    item.amount = remaining(item.amount, *used)?;
                    item.exclusion_reason = Some(format!(
                        "{} already reserved by existing claims",
                        used.display()
                    ));
                }
                readiness.gasds_eligible_amount =
                    readiness.gasds_eligible_amount.add(&item.amount)?;
            }
        }
        readiness.claimable_amount = readiness
            .gasds_eligible_amount
            .min(readiness.matching_limit);
        if self.total.is_positive() {
            readiness.warnings.push(format!("{} already allocated to outstanding or approved claims this year. Figures show the remaining allowance.", self.total.display()));
        }
        Ok(())
    }
}

fn remaining(amount: Money, used: Money) -> AppResult<Money> {
    Ok(amount.subtract(&amount.min(used))?)
}

struct GiftAidBasis {
    declarations: Vec<GiftAidDeclaration>,
    uk_donors: HashSet<Uuid>,
}

#[derive(Default)]
struct Evidence {
    seen: HashSet<Uuid>,
    readiness: ClaimReadiness,
    // A donation's link is resolved through the current meeting, then
    // compared with the building stored on the claim at every transition.
    locations: HashMap<Uuid, (Option<Uuid>, u32)>,
}

#[derive(Clone, Copy)]
enum Evaluation {
    Readiness,
    Draft,
    Transition(Uuid),
}

impl Evidence {
    fn add_offering(
        &mut self,
        offering: &Offering,
        year: &TaxYear,
        building: Option<Uuid>,
        location: Option<Uuid>,
        cash: Money,
        basis: &GiftAidBasis,
    ) -> AppResult<()> {
        let readiness = &mut self.readiness;
        let attendance = offering.attendance().unwrap_or_default();
        // Card gifts are treated as banked. Cash receipts fund the earliest
        // eligible gifts first, in the same order used for allocations.
        // Apply any loss to the latest eligible gifts across the *whole*
        // offering before filtering by year, including across 5/6 April.
        let mut shortage = remaining(offering.cash_total(), cash)?;
        let mut gifts: Vec<_> = offering.donations().iter().collect();
        gifts.sort_unstable_by_key(|d| (d.date, d.id));
        for donation in gifts.into_iter().rev() {
            if !self.seen.insert(donation.id) {
                return Err(AppError::Conflict(
                    "duplicate donation ID in claim evidence".into(),
                ));
            }
            let eval = GasdsCalculator::evaluate_donation(donation, &basis.declarations)?;
            let missing = if eval.tax_treatment == TaxTreatment::Gasds
                && donation.payment_method == PaymentMethod::Cash
            {
                let loss = shortage.min(eval.eligible_amount);
                shortage = shortage.subtract(&loss)?;
                loss
            } else {
                Money::zero()
            };
            if !year.contains_date(donation.date) {
                continue;
            }
            let date = donation.date.and_time(chrono::NaiveTime::MIN).and_utc();
            let mut item = ClaimReadinessItem {
                donation_id: donation.id,
                donation_date: date,
                amount: eval.amount,
                tax_treatment: eval.tax_treatment,
                banked: true,
                exclusion_reason: None,
            };
            match eval.tax_treatment {
                TaxTreatment::GiftAid => {
                    if !donation
                        .donor_id
                        .is_some_and(|id| basis.uk_donors.contains(&id))
                    {
                        readiness.warnings.push(format!(
                            "donation {} excluded because the donor is not currently recorded as a UK taxpayer",
                            donation.id
                        ));
                        continue;
                    }
                    readiness.gift_aid_amount = readiness.gift_aid_amount.add(&eval.amount)?;
                }
                TaxTreatment::Gasds => {
                    if building.is_some() && (building != location || attendance < 10) {
                        continue;
                    }
                    self.locations.insert(donation.id, (location, attendance));
                    item.amount = eval.eligible_amount.subtract(&missing)?;
                    item.banked = item.amount.is_positive();
                    if missing.is_positive() {
                        readiness.unbanked_cash_amount =
                            readiness.unbanked_cash_amount.add(&missing)?;
                        readiness.warnings.push(format!(
                            "{} of unbanked cash was recorded but not deposited and is excluded from the claim",
                            missing.display()
                        ));
                        item.exclusion_reason = Some("cash shortfall: not fully banked".into());
                    } else {
                        item.exclusion_reason = eval.exclusion_reason.map(|e| e.to_string());
                    }
                }
                TaxTreatment::Neither => {
                    if TaxTreatment::covered_by_declaration(donation, &basis.declarations, date) {
                        readiness.warnings.push(format!(
                            "donation {} excluded until the incomplete Gift Aid declaration is completed",
                            donation.id
                        ));
                    }
                    continue;
                }
            }
            readiness.items.push(item);
        }
        Ok(())
    }

    fn select_building(&mut self, building: Uuid) -> usize {
        let mut occasions = HashSet::new();
        self.readiness.items.retain(|item| {
            if item.tax_treatment == TaxTreatment::GiftAid {
                return true;
            }
            let Some(&(Some(id), attendance)) = self.locations.get(&item.donation_id) else {
                return false;
            };
            if id != building || attendance < 10 {
                return false;
            }
            if item.is_claimable() {
                occasions.insert(item.donation_date.date_naive());
            }
            true
        });
        occasions.len()
    }

    /// Backwards-compatible single-building workflow. A mixed schedule
    /// requires an explicit selection and never silently chooses a building.
    fn infer_building(&self) -> AppResult<Uuid> {
        let ids: HashSet<_> = self
            .readiness
            .items
            .iter()
            .filter(|i| i.is_claimable())
            .filter_map(|i| self.locations.get(&i.donation_id).map(|l| l.0))
            .collect();
        if ids.len() > 1 {
            return Err(AppError::Conflict(
                "choose a building and prepare one community-buildings claim per building".into(),
            ));
        }
        ids.into_iter().next().flatten().ok_or_else(|| {
            AppError::Conflict("link the qualifying offerings to a community building first".into())
        })
    }
}

impl ClaimReadiness {
    fn allocate(&self, tax_year: &TaxYear) -> AppResult<Vec<GasdsClaimItem>> {
        let mut left = self.claimable_amount;
        let mut items = Vec::new();
        for item in self.items.iter().filter(|i| i.is_claimable()) {
            if left.is_zero() {
                break;
            }
            let allocation = left.min(item.amount);
            items.push(GasdsClaimItem::new(
                item.donation_id,
                item.donation_date,
                allocation,
                tax_year.clone(),
            ));
            left = left.subtract(&allocation)?;
        }
        if items.is_empty() {
            return Err(AppError::Conflict("no unclaimed banked GASDS gifts or remaining matching allowance for this year and selection".into()));
        }
        Ok(items)
    }

    fn revalidate(&self, claim: &mut GasdsClaim) -> AppResult<()> {
        let mut available: HashMap<_, _> = self
            .items
            .iter()
            .filter(|i| i.is_claimable())
            .map(|i| (i.donation_id, i))
            .collect();
        let stale = claim.items.iter().any(|item| {
            item.tax_year != claim.tax_year
                || item.amount.is_zero()
                || available.remove(&item.donation_id).is_none_or(|current| {
                    current.donation_date != item.donation_date || current.amount < item.amount
                })
        });
        if stale
            || claim.claimable_amount.is_zero()
            || claim.claimable_amount > self.claimable_amount
            || claim.total_amount != claim.claimable_amount
            || Money::sum(claim.items.iter().map(|i| i.amount))? != claim.claimable_amount
        {
            return Err(AppError::Conflict("claim no longer supported by current donations, banking or matching allowance. Reject and prepare a new draft.".into()));
        }
        claim.gift_aid_claimed = self.gift_aid_amount;
        claim.matching_limit = self.matching_limit;
        Ok(())
    }
}

#[derive(Clone)]
pub struct GasdsClaimService<'a> {
    claims: &'a dyn GasdsClaimRepository,
    offerings: &'a dyn OfferingRepository,
    gift_aid: &'a dyn GiftAidRepository,
    deposits: &'a dyn BankDepositRepository,
    donors: &'a dyn DonorRepository,
    meetings: &'a dyn MeetingRepository,
    buildings: &'a dyn CommunityBuildingRepository,
    amendments: &'a dyn AmendmentRepository,
    audit: AuditLog<'a>,
}

impl<'a> GasdsClaimService<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        claims: &'a dyn GasdsClaimRepository,
        offerings: &'a dyn OfferingRepository,
        gift_aid: &'a dyn GiftAidRepository,
        deposits: &'a dyn BankDepositRepository,
        donors: &'a dyn DonorRepository,
        meetings: &'a dyn MeetingRepository,
        buildings: &'a dyn CommunityBuildingRepository,
        amendments: &'a dyn AmendmentRepository,
        audit_repo: &'a dyn AuditRepository,
    ) -> Self {
        GasdsClaimService {
            claims,
            offerings,
            gift_aid,
            deposits,
            donors,
            meetings,
            buildings,
            amendments,
            audit: AuditLog::new(audit_repo),
        }
    }

    fn require_claim_permission(actor: &User) -> AppResult<()> {
        if can_manage_gift_aid(actor) {
            Ok(())
        } else {
            Err(unauthorized("manage GASDS claims"))
        }
    }

    /// Read-only claim access for oversight roles (Trustee): readiness, get
    /// and list. Mutations (prepare/approve/reject/submit) stay behind
    /// [`require_claim_permission`].
    fn require_view_permission(actor: &User) -> AppResult<()> {
        if can_view_claims(actor) {
            Ok(())
        } else {
            Err(unauthorized("view GASDS claims"))
        }
    }

    /// Year-to-date nationwide figures after outstanding reservations.
    /// # Errors
    ///
    /// Returns an error if the user cannot view the schedule or loading fails.
    pub async fn claim_readiness(
        &self,
        actor: &User,
        tax_year: TaxYear,
    ) -> AppResult<ClaimReadiness> {
        self.claim_readiness_for_building(actor, tax_year, None)
            .await
    }

    /// Select a community building for its remaining annual allowance.
    /// Gift Aid matching remains shared across the charity.
    /// # Errors
    ///
    /// Returns an error for unauthorized actors, stale evidence or invalid data.
    pub async fn claim_readiness_for_building(
        &self,
        actor: &User,
        tax_year: TaxYear,
        community_building_id: Option<Uuid>,
    ) -> AppResult<ClaimReadiness> {
        Self::require_view_permission(actor)?;
        let revision = self.claims.evidence_revision().await?;
        let method = if community_building_id.is_some() {
            GasdsClaimMethod::CommunityBuildings
        } else {
            GasdsClaimMethod::Nationwide
        };
        let (readiness, _) = self
            .evaluate(
                &tax_year,
                method,
                community_building_id,
                Evaluation::Readiness,
            )
            .await?;
        if self.claims.evidence_revision().await? != revision {
            return Err(AppError::Conflict(
                "claim evidence changed. Refresh to recalculate.".into(),
            ));
        }
        self.audit.record(
            actor, AuditAction::ReportGenerated, "GasdsClaim", None, None, None,
            Some(format!("GASDS claim readiness for tax year {tax_year}, {method}, building {community_building_id:?}")),
        ).await?;
        Ok(readiness)
    }

    async fn evaluate(
        &self,
        tax_year: &TaxYear,
        method: GasdsClaimMethod,
        building: Option<Uuid>,
        purpose: Evaluation,
    ) -> AppResult<(ClaimReadiness, Option<Uuid>)> {
        if method == GasdsClaimMethod::Nationwide && building.is_some() {
            return Err(AppError::Validation(
                "choose a building only for community-buildings claims".into(),
            ));
        }
        let mut evidence = self.collect_evidence(tax_year, building).await?;
        let selected = match (method, building) {
            (GasdsClaimMethod::CommunityBuildings, None) => Some(evidence.infer_building()?),
            _ => building,
        };
        let existing = self.claims.list_by_tax_year(tax_year.clone()).await?;
        let exclude = match purpose {
            Evaluation::Transition(id) => Some(id),
            Evaluation::Readiness | Evaluation::Draft => None,
        };
        let reservations = Reservations::from_claims(&existing, selected, exclude)?;
        let mut building_issue = None;
        if let Some(id) = selected {
            let occasions = evidence.select_building(id);
            let record = self
                .buildings
                .get(id)
                .await?
                .ok_or_else(|| AppError::NotFound("community building not found".into()))?;
            if record.address.is_none()
                || record
                    .local_authority
                    .as_deref()
                    .is_none_or(|s| s.trim().is_empty())
            {
                building_issue = Some(format!(
                    "community building '{}' needs an address and local authority",
                    record.name
                ));
            } else if occasions < 6 {
                building_issue = Some(format!("only {occasions} qualifying collection dates. A community building needs at least 6 occasions with attendance of 10 or more in this tax year."));
            }
        }
        let mut readiness = evidence.readiness;
        reservations.apply(&mut readiness, tax_year)?;
        if let Some(reason) = building_issue {
            if !matches!(purpose, Evaluation::Readiness) {
                return Err(AppError::Conflict(reason));
            }
            readiness.warnings.push(reason);
            readiness.claimable_amount = Money::zero();
        }
        if readiness.items.is_empty() {
            readiness.warnings.push(format!(
                "no qualifying donations found for tax year {tax_year}"
            ));
        }
        let days = tax_year.days_until_gasds_deadline(Utc::now().date_naive());
        if days < 0 {
            let reason = format!(
                "tax year {tax_year} is past the GASDS claim deadline ({})",
                tax_year.gasds_claim_deadline()
            );
            if !matches!(purpose, Evaluation::Readiness) {
                return Err(AppError::Conflict(reason));
            }
            readiness.warnings.push(reason);
            readiness.claimable_amount = Money::zero();
        } else if days <= TaxYear::CLAIM_DEADLINE_WARNING_DAYS {
            readiness.warnings.push(format!(
                "{days} day(s) left to claim GASDS for tax year {tax_year} (deadline {})",
                tax_year.gasds_claim_deadline()
            ));
        }
        Ok((readiness, selected))
    }

    async fn collect_evidence(
        &self,
        year: &TaxYear,
        building: Option<Uuid>,
    ) -> AppResult<Evidence> {
        let stored = self.offerings.list(None, None).await?;
        let offerings =
            crate::offerings::apply_approved_amendments(self.amendments, stored).await?;
        let declarations = self.gift_aid.list(None, None).await?;
        let uk_donors: HashSet<_> = self
            .donors
            .list(None, None)
            .await?
            .into_iter()
            .filter(|d| d.donor_type == DonorType::Uk)
            .map(|d| d.id)
            .collect();
        let meetings: HashMap<_, _> = self
            .meetings
            .list()
            .await?
            .into_iter()
            .map(|m| (m.id, m.community_building_id))
            .collect();
        let mut evidence = Evidence::default();
        let readiness = &mut evidence.readiness;
        readiness.tax_year = Some(year.clone());
        readiness.gift_aid_deadline = Some(year.gift_aid_claim_deadline());
        readiness.gasds_deadline = Some(year.gasds_claim_deadline());
        let deposited = cash_evidence(&self.deposits.list().await?)?;
        let mut on_hold = HashSet::new();
        let basis = GiftAidBasis {
            declarations,
            uk_donors,
        };
        for offering in &offerings {
            if !offering
                .donations()
                .iter()
                .any(|d| year.contains_date(d.date))
            {
                continue;
            }
            if !offering.is_locked()
                || ValidationService::validate(offering)
                    .iter()
                    .any(|i| i.blocking)
            {
                evidence.readiness.warnings.push(format!(
                    "offering {} excluded until locked and reconciled",
                    offering.offering_number()
                ));
                continue;
            }
            let location = meetings.get(&offering.meeting_id()).copied().flatten();
            let cash = match deposited.get(&offering.id()).copied() {
                Some(CashReceipt::Banked(amount)) => amount,
                Some(CashReceipt::OnHold(id)) => {
                    if (building.is_none() || building == location) && on_hold.insert(id) {
                        evidence.readiness.warnings.push(format!(
                            "deposit {id} has an unresolved cash shortfall across offerings. Reconcile before claiming its cash."
                        ));
                    }
                    Money::zero()
                }
                None => Money::zero(),
            };
            evidence.add_offering(offering, year, building, location, cash, &basis)?;
        }
        evidence
            .readiness
            .items
            .sort_by_key(|i| (i.donation_date, i.donation_id));
        Ok(evidence)
    }

    /// Create a nationwide or unambiguous single-building draft.
    /// # Errors
    ///
    /// Returns an error for unauthorized actors or unavailable allocations.
    pub async fn prepare_claim(
        &self,
        actor: &User,
        tax_year: TaxYear,
        method: GasdsClaimMethod,
    ) -> AppResult<GasdsClaim> {
        self.prepare_claim_for_building(actor, tax_year, method, None)
            .await
    }

    /// Reserve only the pence covered by the remaining annual and matching
    /// allowances. The conditional insert validates every input to this
    /// calculation and the other reservations in the same `SQLite` statement.
    /// # Errors
    ///
    /// Returns a conflict if another operation changes the evidence before commit.
    pub async fn prepare_claim_for_building(
        &self,
        actor: &User,
        tax_year: TaxYear,
        method: GasdsClaimMethod,
        community_building_id: Option<Uuid>,
    ) -> AppResult<GasdsClaim> {
        Self::require_claim_permission(actor)?;
        let revision = self.claims.evidence_revision().await?;
        let (readiness, selected) = self
            .evaluate(&tax_year, method, community_building_id, Evaluation::Draft)
            .await?;
        let items = readiness.allocate(&tax_year)?;
        let annual = GasdsClaim::annual_limit_for_tax_year(&tax_year);
        let mut claim = GasdsClaim::create(
            tax_year,
            method,
            items,
            readiness.gift_aid_amount,
            annual,
            actor.id,
        )?;
        claim.community_building_id = selected;
        claim.matching_limit = readiness.matching_limit;
        let claim = self.claims.create(claim, revision).await?;
        self.audit
            .record(
                actor,
                AuditAction::GasdsClaimCreated,
                "GasdsClaim",
                Some(claim.id),
                None,
                crate::audit::state_json(&claim),
                Some("GASDS claim created as draft".into()),
            )
            .await?;
        Ok(claim)
    }

    async fn revalidate(&self, claim: &mut GasdsClaim) -> AppResult<()> {
        if claim.method == GasdsClaimMethod::CommunityBuildings
            && claim.community_building_id.is_none()
        {
            return Err(AppError::Conflict("legacy community claim has no building selection. Reject and redraft for the correct building.".into()));
        }
        let (current, _) = self
            .evaluate(
                &claim.tax_year,
                claim.method,
                claim.community_building_id,
                Evaluation::Transition(claim.id),
            )
            .await?;
        current.revalidate(claim)
    }

    /// # Errors
    ///
    /// Returns [`AppError`] for unauthorized actors, missing records, conflicting state, or repository failures.
    pub async fn prepare(&self, actor: &User, claim_id: Uuid) -> AppResult<GasdsClaim> {
        Self::require_claim_permission(actor)?;
        let revision = self.claims.evidence_revision().await?;
        let mut claim = self.get_claim(actor, claim_id).await?;
        let old = crate::audit::state_json(&claim);
        // Snapshot for the optimistic-concurrency check at save time (Phase
        // 8.1): `prepare` bumps `updated_at`, so capture first.
        let expected_updated_at = claim.updated_at;
        claim.prepare(actor.id)?;
        self.revalidate(&mut claim).await?;
        let claim = self
            .claims
            .update(claim, expected_updated_at, revision)
            .await?;
        self.audit
            .record(
                actor,
                AuditAction::GasdsClaimPrepared,
                "GasdsClaim",
                Some(claim.id),
                old,
                crate::audit::state_json(&claim),
                Some("GASDS claim prepared".to_string()),
            )
            .await?;
        Ok(claim)
    }

    /// # Errors
    ///
    /// Returns [`AppError`] for unauthorized actors, missing records, conflicting state, or repository failures.
    pub async fn submit_for_review(&self, actor: &User, claim_id: Uuid) -> AppResult<GasdsClaim> {
        Self::require_claim_permission(actor)?;
        let revision = self.claims.evidence_revision().await?;
        let mut claim = self.get_claim(actor, claim_id).await?;
        let old = crate::audit::state_json(&claim);
        // Snapshot for the optimistic-concurrency check at save time (Phase
        // 8.1): `submit_for_review` bumps `updated_at`, so capture first.
        let expected_updated_at = claim.updated_at;
        claim.submit_for_review()?;
        self.revalidate(&mut claim).await?;
        let claim = self
            .claims
            .update(claim, expected_updated_at, revision)
            .await?;
        self.audit
            .record(
                actor,
                AuditAction::GasdsClaimSubmitted,
                "GasdsClaim",
                Some(claim.id),
                old,
                crate::audit::state_json(&claim),
                Some("GASDS claim submitted for review".to_string()),
            )
            .await?;
        Ok(claim)
    }

    /// # Errors
    ///
    /// Returns [`AppError`] for unauthorized actors, missing records, conflicting state, or repository failures.
    pub async fn approve(&self, actor: &User, claim_id: Uuid) -> AppResult<GasdsClaim> {
        Self::require_claim_permission(actor)?;
        let revision = self.claims.evidence_revision().await?;
        let mut claim = self.get_claim(actor, claim_id).await?;
        let old = crate::audit::state_json(&claim);
        // Snapshot for the optimistic-concurrency check at save time (Phase
        // 8.1): `approve` bumps `updated_at`, so capture first.
        let expected_updated_at = claim.updated_at;
        claim.approve(actor.id)?;
        self.revalidate(&mut claim).await?;
        let claim = self
            .claims
            .update(claim, expected_updated_at, revision)
            .await?;
        self.audit
            .record(
                actor,
                AuditAction::GasdsClaimApproved,
                "GasdsClaim",
                Some(claim.id),
                old,
                crate::audit::state_json(&claim),
                Some("GASDS claim approved".into()),
            )
            .await?;
        Ok(claim)
    }

    /// # Errors
    ///
    /// Returns [`AppError`] for unauthorized actors, missing records, conflicting state, or repository failures.
    pub async fn reject(
        &self,
        actor: &User,
        claim_id: Uuid,
        reason: &str,
    ) -> AppResult<GasdsClaim> {
        Self::require_claim_permission(actor)?;
        let revision = self.claims.evidence_revision().await?;
        let mut claim = self.get_claim(actor, claim_id).await?;
        let old = crate::audit::state_json(&claim);
        // Snapshot for the optimistic-concurrency check at save time (Phase
        // 8.1): `reject` bumps `updated_at`, so capture first.
        let expected_updated_at = claim.updated_at;
        claim.reject(actor.id, reason)?;
        let claim = self
            .claims
            .update(claim, expected_updated_at, revision)
            .await?;
        self.audit
            .record(
                actor,
                AuditAction::GasdsClaimRejected,
                "GasdsClaim",
                Some(claim.id),
                old,
                crate::audit::state_json(&claim),
                Some("GASDS claim rejected".into()),
            )
            .await?;
        Ok(claim)
    }

    /// # Errors
    ///
    /// Returns [`AppError`] for unauthorized actors, missing records, conflicting state, or repository failures.
    pub async fn list_claims(
        &self,
        actor: &User,
        tax_year: Option<TaxYear>,
    ) -> AppResult<Vec<GasdsClaim>> {
        Self::require_view_permission(actor)?;
        match tax_year {
            Some(ty) => Ok(self.claims.list_by_tax_year(ty).await?),
            None => Ok(self.claims.list().await?),
        }
    }

    /// # Errors
    ///
    /// Returns [`AppError`] for unauthorized actors, missing records, conflicting state, or repository failures.
    pub async fn get_claim(&self, actor: &User, claim_id: Uuid) -> AppResult<GasdsClaim> {
        Self::require_view_permission(actor)?;
        self.claims
            .get(claim_id)
            .await?
            .ok_or_else(|| AppError::NotFound("GASDS claim not found".into()))
    }
}

mod common;
use chrono::{Duration, NaiveDate, Utc};
use common::*;
use offering_domain::entities::user::User;
use uuid::Uuid;

async fn matching_donor(services: &Services<'static>, admin: &User) -> Uuid {
    let donor = create_uk_donor(services, admin, "Gift", "Aid", "1 Gift Rd", "AA1 1AA").await;
    let details = multiple_declaration_details("Gift Aid", "1 Gift Rd", "AA1 1AA", 800);
    services
        .gift_aid
        .create_declaration(admin, donor.id, details)
        .await
        .unwrap();
    donor.id
}

async fn banked_with_match(
    services: &Services<'static>,
    admin: &User,
    meeting: Uuid,
    match_pence: i64,
    notes: u32,
) -> Uuid {
    let offering = setup_offering_with_loose_cash(
        services,
        admin,
        meeting,
        60,
        1000 * i64::from(notes),
        Denomination::Note1000p,
        notes,
    )
    .await;
    let donor = matching_donor(services, admin).await;
    add_named_cheque_donation(services, admin, offering.id(), donor, match_pence).await;
    lock_and_bank(services, admin, offering.id(), "DEP1").await;
    donor
}

async fn add_dated_match(
    services: &Services<'static>,
    admin: &User,
    meeting: Uuid,
    date: NaiveDate,
) {
    let donor = matching_donor(services, admin).await;
    let offering = create_test_offering(services, admin, meeting).await;
    services
        .offerings
        .set_attendance(admin, offering.id(), 30)
        .await
        .unwrap();
    services
        .offerings
        .add_donation(
            admin,
            offering.id(),
            AddDonationInput {
                donor_id: Some(donor),
                amount_pence: 600,
                donation_type: DonationType::Tithe,
                payment_method: PaymentMethod::Cheque,
                classification: DonationClassification::Named,
                reference: None,
                cash_denominations: None,
                date: Some(date),
            },
        )
        .await
        .unwrap();
    lock_offering(services, admin, offering.id()).await;
}

async fn bank_collection_dates(
    services: &Services<'static>,
    admin: &User,
    meeting: Uuid,
    start: NaiveDate,
    count: i64,
) {
    let mut ids = Vec::new();
    for week in 0..count {
        let offering = create_dated_loose_offering(
            services,
            admin,
            meeting,
            80,
            start + Duration::weeks(week),
        )
        .await;
        ids.push(offering.id());
    }
    services
        .banking
        .create_deposit(admin, ids, Utc::now(), None)
        .await
        .unwrap();
}

#[tokio::test]
async fn gasds_claim_workflow_and_readiness() {
    let (services, admin) = bootstrap_admin().await;
    let donor = create_uk_donor(&services, &admin, "Gift", "Aid", "1 Gift Rd", "AA1 1AA").await;
    let details = multiple_declaration_details("Gift Aid", "1 Gift Rd", "AA1 1AA", 400);
    services
        .gift_aid
        .create_declaration(&admin, donor.id, details)
        .await
        .unwrap();

    let meeting = create_test_meeting(&services, &admin, "Sunday").await;
    let offering = create_test_offering(&services, &admin, meeting.id).await;
    services
        .offerings
        .set_attendance(&admin, offering.id(), 100)
        .await
        .unwrap();
    add_named_cheque_donation(&services, &admin, offering.id(), donor.id, 5000).await;
    let loose = cash_total(Denomination::Note1000p, 2);
    services
        .offerings
        .add_donation(
            &admin,
            offering.id(),
            AddDonationInput {
                donor_id: None,
                amount_pence: 2000,
                donation_type: DonationType::Offering,
                payment_method: PaymentMethod::Cash,
                classification: DonationClassification::LooseCash,
                reference: None,
                cash_denominations: Some(loose.clone()),
                date: None,
            },
        )
        .await
        .unwrap();
    services
        .offerings
        .set_cash_denominations(&admin, offering.id(), loose)
        .await
        .unwrap();
    lock_and_bank(&services, &admin, offering.id(), "DEP1").await;

    // A second offering with unbanked loose cash: it should be excluded.
    let offering2 = setup_offering_with_loose_cash(
        &services,
        &admin,
        meeting.id,
        60,
        500,
        Denomination::Note500p,
        1,
    )
    .await;
    lock_offering(&services, &admin, offering2.id()).await;

    let tax_year = current_tax_year();
    let readiness = services
        .gasds_claims
        .claim_readiness(&admin, tax_year.clone())
        .await
        .unwrap();
    assert_eq!(readiness.gift_aid_amount.pence(), 5000);
    assert_eq!(readiness.gasds_eligible_amount.pence(), 2000);
    assert_eq!(readiness.unbanked_cash_amount.pence(), 500);
    assert_eq!(readiness.matching_limit.pence(), 50_000);
    assert_eq!(readiness.claimable_amount.pence(), 2000);
    assert!(readiness.warnings.iter().any(|w| w.contains("unbanked")));

    let claim = services
        .gasds_claims
        .prepare_claim(&admin, tax_year.clone(), GasdsClaimMethod::Nationwide)
        .await
        .unwrap();
    assert_eq!(claim.status, GasdsClaimStatus::Draft);
    assert_eq!(claim.items.len(), 1);
    assert_eq!(claim.claimable_amount.pence(), 2000);
    assert_eq!(claim.method, GasdsClaimMethod::Nationwide);

    let claim = drive_claim_to_approval(&services, &admin, claim.id).await;
    assert!(claim.status.is_approved());
    assert!(claim.approved_at.is_some());

    let list = services
        .gasds_claims
        .list_claims(&admin, Some(tax_year.clone()))
        .await
        .unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, claim.id);

    // Preparing a second claim for the same tax year must be rejected: every
    // eligible donation is already covered by the approved claim above (C3).
    let second = services
        .gasds_claims
        .prepare_claim(&admin, tax_year.clone(), GasdsClaimMethod::Nationwide)
        .await;
    assert!(
        second.is_err(),
        "a second GASDS claim must not re-claim the same donations"
    );
}

#[tokio::test]
async fn gasds_claim_reject_requires_reason_and_is_terminal() {
    let (services, admin) = bootstrap_admin().await;
    let meeting = create_test_meeting(&services, &admin, "Sunday").await;
    banked_with_match(&services, &admin, meeting.id, 100, 1).await;
    let tax_year = current_tax_year();
    let claim = services
        .gasds_claims
        .prepare_claim(&admin, tax_year, GasdsClaimMethod::Nationwide)
        .await
        .unwrap();
    assert_eq!(claim.status, GasdsClaimStatus::Draft);

    assert!(matches!(
        services
            .gasds_claims
            .submit_for_review(&admin, claim.id)
            .await,
        Err(AppError::Validation(_) | AppError::Conflict(_))
    ));
    services
        .gasds_claims
        .prepare(&admin, claim.id)
        .await
        .unwrap();

    // cannot prepare twice
    assert!(services
        .gasds_claims
        .prepare(&admin, claim.id)
        .await
        .is_err());

    services
        .gasds_claims
        .submit_for_review(&admin, claim.id)
        .await
        .unwrap();
    // reject requires a reason
    assert!(services
        .gasds_claims
        .reject(&admin, claim.id, "  ")
        .await
        .is_err());

    let rejected = services
        .gasds_claims
        .reject(&admin, claim.id, "duplicate claim")
        .await
        .unwrap();
    assert_eq!(rejected.status, GasdsClaimStatus::Rejected);
    assert_eq!(
        rejected.rejection_reason.as_deref(),
        Some("duplicate claim")
    );

    // terminal: cannot approve a rejected claim
    assert!(services
        .gasds_claims
        .approve(&admin, claim.id)
        .await
        .is_err());
}

#[tokio::test]
async fn community_buildings_claim_requires_building_thresholds() {
    // Plan Phase 4.4: per-building address, 10 beneficiaries per collection,
    // 6 occasions, one building per claim.
    let (services, admin) = bootstrap_admin().await;
    let building =
        create_community_building(&services, &admin, "Village Hall", "1 High St", "AA1 1AA").await;
    let meeting =
        setup_community_meeting(&services, &admin, "Sunday", 0, "10:00", building.id, 45).await;

    // Use the last completed tax year so the six dates always fit, including
    // when this test runs in early April.
    let tax_year = TaxYear::new(current_tax_year().start_year() - 1);
    let start = tax_year.start_date() + Duration::days(7);
    add_dated_match(&services, &admin, meeting.id, start).await;
    bank_collection_dates(&services, &admin, meeting.id, start, 6).await;

    let claim = services
        .gasds_claims
        .prepare_claim(
            &admin,
            tax_year.clone(),
            GasdsClaimMethod::CommunityBuildings,
        )
        .await
        .expect("six qualifying collections in one building should claim");
    assert_eq!(claim.status, GasdsClaimStatus::Draft);
    assert_eq!(claim.total_amount.pence(), 3000);

    // Releasing the draft makes its donations available again.
    reject_claim_flow(&services, &admin, claim.id, "superseded by test").await;

    // A second building in the same year forces separate per-building claims.
    let hall2 =
        create_community_building(&services, &admin, "Chapel Room", "2 Low St", "AA1 1AB").await;
    let meeting2 =
        setup_community_meeting(&services, &admin, "Wednesday", 3, "19:00", hall2.id, 30).await;
    bank_collection_dates(&services, &admin, meeting2.id, start, 1).await;
    assert!(
        services
            .gasds_claims
            .prepare_claim_for_building(
                &admin,
                tax_year.clone(),
                GasdsClaimMethod::CommunityBuildings,
                Some(hall2.id),
            )
            .await
            .is_err(),
        "one occasion cannot qualify the second building"
    );
    bank_collection_dates(
        &services,
        &admin,
        meeting2.id,
        start + Duration::weeks(1),
        5,
    )
    .await;

    let err = services
        .gasds_claims
        .prepare_claim(
            &admin,
            tax_year.clone(),
            GasdsClaimMethod::CommunityBuildings,
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("one community-buildings claim per building"),
        "err: {err}"
    );
    for id in [building.id, hall2.id] {
        let scoped = services
            .gasds_claims
            .claim_readiness_for_building(&admin, tax_year.clone(), Some(id))
            .await
            .unwrap();
        assert_eq!(scoped.claimable_amount.pence(), 3000);
        let draft = services
            .gasds_claims
            .prepare_claim_for_building(
                &admin,
                tax_year.clone(),
                GasdsClaimMethod::CommunityBuildings,
                Some(id),
            )
            .await
            .unwrap();
        let approved = drive_claim_to_approval(&services, &admin, draft.id).await;
        assert_eq!(approved.community_building_id, Some(id));
        assert_eq!(approved.claimable_amount.pence(), 3000);
    }
    let nationwide = services
        .gasds_claims
        .claim_readiness(&admin, tax_year)
        .await
        .unwrap();
    assert_eq!(nationwide.matching_limit.pence(), 0);
    assert_eq!(nationwide.gasds_eligible_amount.pence(), 0);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn gift_aid_single_incomplete_and_shortfall_excluded() {
    // Plan Phase 4: Single covers only its linked gift; incomplete
    // declarations are excluded (not just warned); post-deposit shortfalls
    // are excluded; Single linkage is validated at creation.
    let (services, admin) = bootstrap_admin().await;
    let donor1 = create_uk_donor(
        &services,
        &admin,
        "Single",
        "Linked",
        "1 Gift Rd",
        "AA1 1AA",
    )
    .await;
    let donor2 = create_uk_donor(
        &services,
        &admin,
        "Partial",
        "Record",
        "1 Gift Rd",
        "AA1 1AA",
    )
    .await;

    let meeting = create_test_meeting(&services, &admin, "Sunday").await;
    let offering = create_test_offering(&services, &admin, meeting.id).await;
    services
        .offerings
        .set_attendance(&admin, offering.id(), 50)
        .await
        .unwrap();
    // £50 named cheque (donor1) + £20 named cheque (donor2).
    for (donor, pence) in [(donor1.id, 5000), (donor2.id, 2000)] {
        add_named_cheque_donation(&services, &admin, offering.id(), donor, pence).await;
    }
    // £10 loose cash banked in full.
    add_loose_cash_donation(
        &services,
        &admin,
        offering.id(),
        1000,
        Denomination::Note500p,
        2,
        None,
    )
    .await;

    let gift_id = get_donation_id_by_amount(&services, &admin, offering.id(), 5000).await;
    let other_gift_id = get_donation_id_by_amount(&services, &admin, offering.id(), 2000).await;

    // Single without a linked gift is rejected ...
    let no_link = single_declaration_details("Single Linked", "1 Gift Rd", "AA1 1AA", None);
    assert!(matches!(
        services
            .gift_aid
            .create_declaration(&admin, donor1.id, no_link)
            .await,
        Err(AppError::Validation(_))
    ));
    // ... as is a Single linked to another donor's gift.
    let wrong_link =
        single_declaration_details("Single Linked", "1 Gift Rd", "AA1 1AA", Some(other_gift_id));
    assert!(matches!(
        services
            .gift_aid
            .create_declaration(&admin, donor1.id, wrong_link)
            .await,
        Err(AppError::Validation(_))
    ));

    // Complete Single linked to donor1's own gift.
    let single = single_declaration_details("Single Linked", "1 Gift Rd", "AA1 1AA", Some(gift_id));
    services
        .gift_aid
        .create_declaration(&admin, donor1.id, single)
        .await
        .unwrap();

    // Incomplete Multiple for donor2 (name + address, but no charity):
    // a valid record that must stay off claim schedules.
    let partial = offering_application::gift_aid::NewDeclarationDetails {
        declaration_type: offering_domain::entities::gift_aid::DeclarationType::MultipleDonations,
        effective_from: chrono::Utc::now() - chrono::Duration::days(30),
        charity_name: None,
        donor_full_name: Some("Partial Record".into()),
        donor_address: Some(test_address("1 Gift Rd", "AA1 1AA")),
        declaration_method: offering_domain::entities::gift_aid::DeclarationMethod::Written,
        received_at: Some(chrono::Utc::now() - chrono::Duration::days(30)),
        declaration_text_version: None,
        single_donation_id: None,
    };
    services
        .gift_aid
        .create_declaration(&admin, donor2.id, partial)
        .await
        .unwrap();

    lock_and_bank(&services, &admin, offering.id(), "DEP1").await;

    // Post-deposit amendment adds £5 loose cash: deposited £10 < recorded £15,
    // so the £5 shortfall must be excluded from the claim.
    let tag = &offering.id().to_string()[0..8];
    let loose3 = cash_total(Denomination::Note500p, 3);
    let extra = offering_domain::entities::donation::Donation::loose_cash(
        offering.id(),
        cash_total(Denomination::Note500p, 1),
    )
    .unwrap();
    approve_offering_amendment(
        &services,
        &admin,
        offering.id(),
        "Late £5 note found",
        vec![
            offering_domain::entities::amendment::AmendmentChange::AddDonation(extra),
            offering_domain::entities::amendment::AmendmentChange::SetCashDenominations(loose3),
        ],
        &format!("am_counter_{tag}"),
        &format!("am_checker_{tag}"),
    )
    .await;

    let readiness = services
        .gasds_claims
        .claim_readiness(&admin, current_tax_year())
        .await
        .unwrap();
    // Only the Single-linked £50 counts for Gift Aid; donor2's £20 is covered
    // by an incomplete declaration and excluded.
    assert_eq!(readiness.gift_aid_amount.pence(), 5000);
    assert!(readiness
        .warnings
        .iter()
        .any(|w| w.contains("incomplete Gift Aid declaration")));
    // £10 of the £15 loose cash was banked; the £5 shortfall is excluded.
    assert_eq!(readiness.gasds_eligible_amount.pence(), 1000);
    assert_eq!(readiness.unbanked_cash_amount.pence(), 500);
    assert!(readiness.warnings.iter().any(|w| w.contains("unbanked")));
}

#[tokio::test]
async fn prepare_claim_fails_without_banked_gasds_donations() {
    let services = build_services().await;
    let admin = services
        .auth
        .bootstrap("admin", "pw", "Admin")
        .await
        .unwrap();

    let meeting = services
        .meetings
        .create_meeting(&admin, "Sunday", 0, "10:00", None)
        .await
        .unwrap();
    let offering = services
        .offerings
        .create_offering(&admin, meeting.id, None)
        .await
        .unwrap();
    services
        .offerings
        .set_attendance(&admin, offering.id(), 30)
        .await
        .unwrap();
    let mut loose = CashTotal::new();
    loose.set(Denomination::Note500p, 1);
    services
        .offerings
        .add_donation(
            &admin,
            offering.id(),
            AddDonationInput {
                donor_id: None,
                amount_pence: 500,
                donation_type: DonationType::Offering,
                payment_method: PaymentMethod::Cash,
                classification: DonationClassification::LooseCash,
                reference: None,
                cash_denominations: Some(loose.clone()),
                date: None,
            },
        )
        .await
        .unwrap();
    services
        .offerings
        .set_cash_denominations(&admin, offering.id(), loose)
        .await
        .unwrap();
    lock_offering(&services, &admin, offering.id()).await;

    let tax_year = current_tax_year();
    let readiness = services
        .gasds_claims
        .claim_readiness(&admin, tax_year.clone())
        .await
        .unwrap();
    assert_eq!(readiness.unbanked_cash_amount.pence(), 500);
    assert_eq!(readiness.gasds_eligible_amount.pence(), 0);

    assert!(matches!(
        services
            .gasds_claims
            .prepare_claim(&admin, tax_year, GasdsClaimMethod::Nationwide)
            .await,
        Err(AppError::Conflict(_))
    ));
}

#[tokio::test]
async fn concurrent_preparations_reserve_partial_gifts_and_share_the_match() {
    // Independent pools on the same file also exercise cross-process writes.
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("claims.sqlite");
    let path = file.to_str().unwrap();
    let open = || async {
        let pool = offering_infrastructure::db::connect(path).await.unwrap();
        build_services_from_store(Box::leak(Box::new(SqliteStore::from_pool(pool))))
    };
    let services = open().await;
    let other = open().await;
    let admin = services
        .auth
        .bootstrap("admin", "pw", "Admin")
        .await
        .unwrap();
    let meeting = create_test_meeting(&services, &admin, "Sunday").await;
    let donor = banked_with_match(&services, &admin, meeting.id, 100, 2).await;

    let method = GasdsClaimMethod::Nationwide;
    let claims = &services.gasds_claims;
    let (one, two) = tokio::join!(
        claims.prepare_claim(&admin, current_tax_year(), method),
        other
            .gasds_claims
            .prepare_claim(&admin, current_tax_year(), method),
    );
    let first = match (one, two) {
        (Ok(draft), Err(AppError::Conflict(_))) | (Err(AppError::Conflict(_)), Ok(draft)) => draft,
        results => panic!("expected exactly one reservation: {results:?}"),
    };
    assert_eq!(first.claimable_amount.pence(), 1000);
    assert_eq!(first.items.len(), 1);
    assert_eq!(first.items[0].amount.pence(), 1000);
    drive_claim_to_approval(&services, &admin, first.id).await;

    let remaining = claims
        .claim_readiness(&admin, current_tax_year())
        .await
        .unwrap();
    assert_eq!(remaining.gasds_eligible_amount.pence(), 1000);
    assert_eq!(remaining.matching_limit.pence(), 0);
    assert_eq!(remaining.claimable_amount.pence(), 0);
    assert!(claims
        .prepare_claim(&admin, current_tax_year(), method)
        .await
        .is_err());

    // Only the unused half of this gift becomes available with new matching.
    let extra = create_test_offering(&services, &admin, meeting.id).await;
    services
        .offerings
        .set_attendance(&admin, extra.id(), 40)
        .await
        .unwrap();
    add_named_cheque_donation(&services, &admin, extra.id(), donor, 100).await;
    lock_offering(&services, &admin, extra.id()).await;
    let second = claims
        .prepare_claim(&admin, current_tax_year(), method)
        .await
        .unwrap();
    assert_eq!(second.items, first.items);
    drive_claim_to_approval(&services, &admin, second.id).await;
    let next = setup_offering_with_loose_cash(
        &services,
        &admin,
        meeting.id,
        60,
        1000,
        Denomination::Note1000p,
        1,
    )
    .await;
    lock_and_bank(&services, &admin, next.id(), "DEP2").await;
    assert!(claims
        .prepare_claim(&admin, current_tax_year(), method)
        .await
        .is_err());
}

#[tokio::test]
async fn annual_ceiling_is_shared_even_with_matching_to_spare() {
    let (services, admin) = bootstrap_admin().await;
    let meeting = create_test_meeting(&services, &admin, "Sunday").await;
    banked_with_match(&services, &admin, meeting.id, 100_000, 799).await;
    let claims = &services.gasds_claims;
    let method = GasdsClaimMethod::Nationwide;
    let first = claims
        .prepare_claim(&admin, current_tax_year(), method)
        .await
        .unwrap();
    assert_eq!(first.claimable_amount.pence(), 799_000);
    let next = setup_offering_with_loose_cash(
        &services,
        &admin,
        meeting.id,
        60,
        2000,
        Denomination::Note1000p,
        2,
    )
    .await;
    lock_and_bank(&services, &admin, next.id(), "DEP2").await;
    let second = claims
        .prepare_claim(&admin, current_tax_year(), method)
        .await
        .unwrap();
    assert_eq!(second.claimable_amount.pence(), 1000);
    assert!(claims
        .prepare_claim(&admin, current_tax_year(), method)
        .await
        .is_err());
    claims
        .reject(&admin, first.id, "recalculate")
        .await
        .unwrap();
    let remaining = claims
        .claim_readiness(&admin, current_tax_year())
        .await
        .unwrap();
    assert_eq!(remaining.matching_limit.pence(), 799_000);
    assert_eq!(remaining.gasds_eligible_amount.pence(), 800_000);
}

#[tokio::test]
async fn explicit_actuals_replace_expected_cash_and_allow_stale_draft_rejection() {
    let (services, admin) = bootstrap_admin().await;
    let meeting = create_test_meeting(&services, &admin, "Sunday").await;
    banked_with_match(&services, &admin, meeting.id, 100, 2).await;
    let claims = &services.gasds_claims;
    let draft = claims
        .prepare_claim(&admin, current_tax_year(), GasdsClaimMethod::Nationwide)
        .await
        .unwrap();
    let deposit = services
        .banking
        .list_deposits(&admin)
        .await
        .unwrap()
        .remove(0);
    services
        .banking
        .record_actuals(&admin, deposit.id, 0, 100, 0)
        .await
        .unwrap();
    let zero = claims
        .claim_readiness(&admin, current_tax_year())
        .await
        .unwrap();
    assert_eq!(zero.gasds_eligible_amount.pence(), 0);
    assert_eq!(zero.unbanked_cash_amount.pence(), 2000);
    assert_eq!(zero.claimable_amount.pence(), 0);
    assert!(matches!(
        claims.prepare(&admin, draft.id).await,
        Err(AppError::Conflict(_))
    ));
    claims
        .reject(&admin, draft.id, "missing bank receipts")
        .await
        .unwrap();

    services
        .banking
        .record_actuals(&admin, deposit.id, 750, 100, 0)
        .await
        .unwrap();
    let part = claims
        .claim_readiness(&admin, current_tax_year())
        .await
        .unwrap();
    assert_eq!(part.gasds_eligible_amount.pence(), 750);
    assert_eq!(part.unbanked_cash_amount.pence(), 1250);
    assert_eq!(part.claimable_amount.pence(), 750);
}

#[tokio::test]
async fn mixed_deposit_shortfall_is_held_until_resolved() {
    let (services, admin) = bootstrap_admin().await;
    let meeting = create_test_meeting(&services, &admin, "Sunday").await;
    let date = Utc::now().date_naive();
    let first = create_dated_loose_offering(&services, &admin, meeting.id, 20, date).await;
    let second = create_dated_loose_offering(&services, &admin, meeting.id, 20, date).await;
    let deposit = services
        .banking
        .create_deposit(&admin, vec![first.id(), second.id()], Utc::now(), None)
        .await
        .unwrap();
    services
        .banking
        .record_actuals(&admin, deposit.id, 500, 0, 0)
        .await
        .unwrap();
    let claims = &services.gasds_claims;
    let held = claims
        .claim_readiness(&admin, current_tax_year())
        .await
        .unwrap();
    assert_eq!(held.gasds_eligible_amount.pence(), 0);
    assert!(held
        .warnings
        .iter()
        .any(|w| w.contains("unresolved cash shortfall")));
    services
        .banking
        .record_actuals(&admin, deposit.id, 1000, 0, 0)
        .await
        .unwrap();
    let resolved = claims
        .claim_readiness(&admin, current_tax_year())
        .await
        .unwrap();
    assert_eq!(resolved.gasds_eligible_amount.pence(), 1000);
}

#[tokio::test]
async fn evidence_is_checked_again_at_review_and_approval() {
    let (services, admin) = bootstrap_admin().await;
    let meeting = create_test_meeting(&services, &admin, "Sunday").await;
    banked_with_match(&services, &admin, meeting.id, 100, 1).await;
    let claims = &services.gasds_claims;
    let draft = claims
        .prepare_claim(&admin, current_tax_year(), GasdsClaimMethod::Nationwide)
        .await
        .unwrap();
    claims.prepare(&admin, draft.id).await.unwrap();
    let deposit = services
        .banking
        .list_deposits(&admin)
        .await
        .unwrap()
        .remove(0);
    services
        .banking
        .delete_deposit(&admin, deposit.id)
        .await
        .unwrap();
    assert!(matches!(
        claims.submit_for_review(&admin, draft.id).await,
        Err(AppError::Conflict(_))
    ));
    let replacement = services
        .banking
        .create_deposit(&admin, vec![deposit.items[0].offering_id], Utc::now(), None)
        .await
        .unwrap();
    claims.submit_for_review(&admin, draft.id).await.unwrap();
    let approver = services
        .auth
        .create_user(
            &admin,
            "approver",
            "pw",
            "Claim Approver",
            None,
            RoleSet::new(vec![Role::GiftAid]),
        )
        .await
        .unwrap();
    services
        .banking
        .delete_deposit(&admin, replacement.id)
        .await
        .unwrap();
    assert!(matches!(
        claims.approve(&approver, draft.id).await,
        Err(AppError::Conflict(_))
    ));
    assert_eq!(
        claims.get_claim(&admin, draft.id).await.unwrap().status,
        GasdsClaimStatus::InReview
    );
    claims
        .reject(&admin, draft.id, "deposit removed")
        .await
        .unwrap();
}

#[tokio::test]
async fn unsigned_or_invalid_offerings_cannot_support_a_claim() {
    let (services, admin) = bootstrap_admin().await;
    let meeting = create_test_meeting(&services, &admin, "Sunday").await;
    let donor = matching_donor(&services, &admin).await;
    let offering = create_test_offering(&services, &admin, meeting.id).await;
    add_named_cheque_donation(&services, &admin, offering.id(), donor, 100).await;
    services
        .offerings
        .add_donation(
            &admin,
            offering.id(),
            AddDonationInput {
                amount_pence: 1000,
                payment_method: PaymentMethod::Contactless,
                classification: DonationClassification::Anonymous,
                donation_type: DonationType::Offering,
                donor_id: None,
                reference: None,
                cash_denominations: None,
                date: None,
            },
        )
        .await
        .unwrap();
    let claims = &services.gasds_claims;
    let method = GasdsClaimMethod::Nationwide;
    assert!(claims
        .prepare_claim(&admin, current_tax_year(), method)
        .await
        .is_err());
    services
        .offerings
        .set_attendance(&admin, offering.id(), 30)
        .await
        .unwrap();
    assert!(claims
        .prepare_claim(&admin, current_tax_year(), method)
        .await
        .is_err());
    lock_offering(&services, &admin, offering.id()).await;
    let draft = claims
        .prepare_claim(&admin, current_tax_year(), method)
        .await
        .unwrap();
    assert_eq!(draft.claimable_amount.pence(), 1000);
    approve_offering_amendment(
        &services,
        &admin,
        offering.id(),
        "recount needs follow-up",
        vec![
            offering_domain::entities::amendment::AmendmentChange::SetCashDenominations(
                cash_total(Denomination::Note500p, 1),
            ),
        ],
        "am_counter",
        "am_checker",
    )
    .await;
    assert!(matches!(
        claims.prepare(&admin, draft.id).await,
        Err(AppError::Conflict(_))
    ));
}

#[tokio::test]
async fn a_prepared_claim_cannot_progress_after_its_matching_basis_is_lost() {
    let (services, admin) = bootstrap_admin().await;
    let meeting = create_test_meeting(&services, &admin, "Sunday").await;
    let donor = banked_with_match(&services, &admin, meeting.id, 100, 1).await;
    let claims = &services.gasds_claims;
    let draft = claims
        .prepare_claim(&admin, current_tax_year(), GasdsClaimMethod::Nationwide)
        .await
        .unwrap();
    claims.prepare(&admin, draft.id).await.unwrap();
    services
        .donors
        .update_donor(
            &admin,
            donor,
            CreateDonorInput {
                first_name: "Gift".into(),
                last_name: "Aid".into(),
                preferred_name: None,
                donor_type: offering_domain::entities::donor::DonorType::NonUk,
                address_line1: Some("1 Gift Rd".into()),
                address_line2: None,
                address_line3: None,
                postcode: Some("AA1 1AA".into()),
                email: None,
                phone: None,
                lawful_basis: None,
                privacy_notice_version: None,
            },
        )
        .await
        .unwrap();
    let readiness = claims
        .claim_readiness(&admin, current_tax_year())
        .await
        .unwrap();
    assert_eq!(readiness.gift_aid_amount.pence(), 0);
    assert!(matches!(
        claims.submit_for_review(&admin, draft.id).await,
        Err(AppError::Conflict(_))
    ));
    let rejected = claims
        .reject(&admin, draft.id, "no matching Gift Aid")
        .await
        .unwrap();
    assert_eq!(rejected.status, GasdsClaimStatus::Rejected);
    let released = claims
        .claim_readiness(&admin, current_tax_year())
        .await
        .unwrap();
    assert_eq!(released.gasds_eligible_amount.pence(), 1000);
    assert_eq!(released.claimable_amount.pence(), 0);
}

#[tokio::test]
async fn offering_preview_uses_collection_days_and_older_declarations_without_claim_totals() {
    let (services, admin) = bootstrap_admin().await;
    let donor = create_uk_donor(&services, &admin, "Gift", "Aid", "1 Gift Rd", "AA1 1AA").await;
    let mut details = multiple_declaration_details("Gift Aid", "1 Gift Rd", "AA1 1AA", 800);
    details.effective_from = NaiveDate::from_ymd_opt(2018, 1, 1)
        .unwrap()
        .and_hms_opt(12, 0, 0)
        .unwrap()
        .and_utc();
    details.received_at = Some(details.effective_from);
    services
        .gift_aid
        .create_declaration(&admin, donor.id, details)
        .await
        .unwrap();

    // The same £25 gift is over the limit on 5 April and eligible the next
    // day. A named gift covered by a declaration is excluded on either day.
    let meeting = create_test_meeting(&services, &admin, "Sunday").await;
    let offering = create_test_offering(&services, &admin, meeting.id).await;
    let before = NaiveDate::from_ymd_opt(2019, 4, 5).unwrap();
    let after = NaiveDate::from_ymd_opt(2019, 4, 6).unwrap();
    for (date, donor_id) in [(before, None), (after, None), (after, Some(donor.id))] {
        services
            .offerings
            .add_donation(
                &admin,
                offering.id(),
                AddDonationInput {
                    donor_id,
                    amount_pence: 2500,
                    donation_type: DonationType::Offering,
                    payment_method: PaymentMethod::Cash,
                    classification: if donor_id.is_some() {
                        DonationClassification::Named
                    } else {
                        DonationClassification::Anonymous
                    },
                    reference: None,
                    cash_denominations: Some(cash_total(Denomination::Note500p, 5)),
                    date: Some(date),
                },
            )
            .await
            .unwrap();
    }
    let preview = services
        .offerings
        .gasds_for_offering(&admin, offering.id())
        .await
        .unwrap();
    assert_eq!(preview.eligible_amount.pence(), 2500);
    assert_eq!(preview.excluded_amount.pence(), 5000);
    assert!(preview.evaluations.iter().any(|e| e.date == before
        && e.exclusion_reason
            .as_deref()
            .is_some_and(|s| s.contains("£20"))));
    assert!(preview
        .evaluations
        .iter()
        .any(|e| e.date == after && e.eligible));
    assert!(preview
        .evaluations
        .iter()
        .any(|e| e.classification == DonationClassification::Named && !e.eligible));
    assert!(preview.note.contains("Claims readiness"));
    let json = serde_json::to_value(preview).unwrap();
    for field in [
        "maximum_allowed",
        "annual_limit",
        "gift_aid_claimed",
        "claimable_amount",
    ] {
        assert!(json.get(field).is_none());
    }
}

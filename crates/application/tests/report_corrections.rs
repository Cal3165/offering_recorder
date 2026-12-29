mod common;
use chrono::{Local, NaiveDate, TimeZone, Utc};
use common::*;
use offering_domain::entities::amendment::AmendmentChange;
use offering_domain::{AuditAction, Donation, DonorType, Money, User};
use uuid::Uuid;

fn april(day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(2025, 4, day).unwrap()
}

async fn add_gift(
    services: &Services<'static>,
    admin: &User,
    offering_id: Uuid,
    donor_id: Uuid,
    date: NaiveDate,
) -> Uuid {
    let saved = services
        .offerings
        .add_donation(
            admin,
            offering_id,
            AddDonationInput {
                donor_id: Some(donor_id),
                amount_pence: 100,
                donation_type: DonationType::Tithe,
                payment_method: PaymentMethod::Cheque,
                classification: DonationClassification::Named,
                reference: Some("A-only-reference".into()),
                cash_denominations: None,
                date: Some(date),
            },
        )
        .await
        .unwrap();
    saved.donations().last().unwrap().id
}

async fn assert_financial_reports(services: &Services<'static>, admin: &User, donor: Uuid) {
    let reports = &services.reports;
    let entries = reports
        .bookkeeping_report(admin, april(5), april(6), None)
        .await
        .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!((entries[0].count, entries[0].total.pence()), (1, 500));
    let totals = reports
        .donor_report(admin, april(5), april(6))
        .await
        .unwrap();
    assert_eq!(totals.len(), 1);
    assert_eq!(totals[0].donor_id, donor);
    assert_eq!(totals[0].total_donations.pence(), 500);
    let schedule = reports
        .gift_aid_report(admin, TaxYear::new(2025))
        .await
        .unwrap();
    assert_eq!(schedule.len(), 1);
    assert_eq!(
        (schedule[0].donor_id, schedule[0].amount.pence()),
        (donor, 500)
    );
    assert!(reports
        .gift_aid_report(admin, TaxYear::new(2024))
        .await
        .unwrap()
        .is_empty());
    let readiness = reports
        .gift_aid_readiness(admin, TaxYear::new(2025))
        .await
        .unwrap();
    assert_eq!(readiness.total_amount.pence(), 500);
    let iif = reports.iif_export(admin, april(5), april(6)).await.unwrap();
    assert!(iif.contains("04/06/2025\tUndeposited Funds\tBob Green\t5.00"));
    assert!(!iif.contains("Alice Brown"));
    assert_eq!(iif.lines().filter(|l| *l == "ENDTRNS").count(), 1);
}

#[tokio::test]
async fn mixed_amendment_follows_each_donor_without_exporting_the_other() {
    let (services, admin) = bootstrap_admin().await;
    let alice = create_uk_donor(&services, &admin, "Alice", "Brown", "1 Road", "AA1 1AA").await;
    let bob = create_uk_donor(&services, &admin, "Bob", "Green", "2 Road", "AA1 1AA").await;
    for donor in [&alice, &bob] {
        let mut details =
            multiple_declaration_details(&donor.display_name(), "1 Road", "AA1 1AA", 60);
        details.effective_from = april(1).and_time(chrono::NaiveTime::MIN).and_utc();
        details.received_at = Some(details.effective_from);
        services
            .gift_aid
            .create_declaration(&admin, donor.id, details)
            .await
            .unwrap();
    }
    let meeting = create_test_meeting(&services, &admin, "Sunday").await;
    let offering = create_test_offering(&services, &admin, meeting.id).await;
    let id = offering.id();
    services
        .offerings
        .set_attendance(&admin, id, 40)
        .await
        .unwrap();
    let original = add_gift(&services, &admin, id, alice.id, april(5)).await;
    lock_offering(&services, &admin, id).await;
    let added = Donation::named(
        id,
        bob.id,
        Money::from_pence(500).unwrap(),
        DonationType::Tithe,
        PaymentMethod::Cheque,
        Some("B-only-reference".into()),
        None,
    )
    .unwrap()
    .with_date(april(6));
    let added_id = added.id;
    approve_offering_amendment(
        &services,
        &admin,
        id,
        "private reason about Alice Brown and Bob Green",
        vec![
            AmendmentChange::RemoveDonation(original),
            AmendmentChange::AddDonation(added),
            AmendmentChange::SetDescription(Some("private description".into())),
        ],
        "fix_counter",
        "fix_checker",
    )
    .await;
    assert_financial_reports(&services, &admin, bob.id).await;

    approve_offering_amendment(
        &services,
        &admin,
        id,
        "withdraw Bob Green's gift",
        vec![AmendmentChange::RemoveDonation(added_id)],
        "del_counter",
        "del_checker",
    )
    .await;
    assert!(services
        .reports
        .bookkeeping_report(&admin, april(5), april(6), None)
        .await
        .unwrap()
        .is_empty());
    assert_subject_history(&services, &admin, alice.id, bob.id, original, added_id).await;
}

async fn assert_subject_history(
    services: &Services<'static>,
    admin: &User,
    alice: Uuid,
    bob: Uuid,
    original: Uuid,
    added_id: Uuid,
) {
    let first = services.reports.gdpr_report(admin, alice).await.unwrap();
    let second = services.reports.gdpr_report(admin, bob).await.unwrap();
    assert_eq!(first.amendments.len(), 1);
    assert_eq!(second.amendments.len(), 2);
    assert_eq!(first.donations[0].donation.id, original);
    assert_eq!(second.donations[0].donation.id, added_id);
    for (report, own_reference, other_reference, other_donor, other_gift) in [
        (first, "A-only-reference", "B-only-reference", bob, added_id),
        (
            second,
            "B-only-reference",
            "A-only-reference",
            alice,
            original,
        ),
    ] {
        let output = serde_json::to_string(&report).unwrap();
        assert!(output.contains(own_reference));
        assert!(!output.contains(other_reference));
        assert!(!output.contains(&other_donor.to_string()));
        assert!(!output.contains(&other_gift.to_string()));
        assert!(!output.contains("private"));
        assert!(report.amendments.iter().all(|a| a.changes().len() == 1));
        assert!(report
            .audit_events
            .iter()
            .any(|e| e.action == AuditAction::OfferingAmended));
        assert!(report
            .audit_events
            .iter()
            .all(|e| e.reason.is_none() && e.new_state.is_none() && e.old_state.is_none()));
    }
}

#[tokio::test]
async fn gasds_groups_amended_gifts_by_collection_day_across_tax_years() {
    let (services, admin) = bootstrap_admin().await;
    let meeting = create_test_meeting(&services, &admin, "April").await;
    let offering = create_dated_loose_offering(&services, &admin, meeting.id, 40, april(5)).await;
    let card = Donation::anonymous(
        offering.id(),
        Money::from_pence(700).unwrap(),
        DonationType::Offering,
        PaymentMethod::Contactless,
        None,
        None,
    )
    .unwrap()
    .with_date(april(6));
    approve_offering_amendment(
        &services,
        &admin,
        offering.id(),
        "late card entry",
        vec![
            AmendmentChange::AddDonation(card),
            AmendmentChange::SetAttendance(55),
        ],
        "card_counter",
        "card_checker",
    )
    .await;
    for (day, expected) in [(april(5), 500), (april(6), 700)] {
        let entries = services
            .reports
            .gasds_report(&admin, day, day)
            .await
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].attendance, Some(55));
        assert_eq!(entries[0].eligible_before_matching.pence(), expected);
        assert_eq!(entries[0].eligible_amount.pence(), expected);
    }
    let entered = offering.created_at().date_naive();
    assert!(services
        .reports
        .gasds_report(&admin, entered, entered)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn local_end_day_uses_the_declaration_snapshot_and_current_taxpayer_status() {
    let (services, admin) = bootstrap_admin().await;
    let donor = create_uk_donor(&services, &admin, "Current", "Profile", "2 Road", "AA1 1AA").await;
    let mut details = multiple_declaration_details("Declared Name", "1 Old Road", "AA1 1AA", 60);
    details.effective_from = april(1).and_time(chrono::NaiveTime::MIN).and_utc();
    details.received_at = Some(details.effective_from);
    let declaration = services
        .gift_aid
        .create_declaration(&admin, donor.id, details)
        .await
        .unwrap();
    // In London this is still 5 April in UTC. The entire local 6th is covered.
    let end = Local
        .with_ymd_and_hms(2025, 4, 6, 0, 30, 0)
        .unwrap()
        .with_timezone(&Utc);
    services
        .gift_aid
        .end_declaration(&admin, declaration.id, end, None)
        .await
        .unwrap();

    let meeting = create_test_meeting(&services, &admin, "Spring").await;
    let offering = create_test_offering(&services, &admin, meeting.id).await;
    services
        .offerings
        .set_attendance(&admin, offering.id(), 35)
        .await
        .unwrap();
    for day in [april(6), april(7)] {
        add_gift(&services, &admin, offering.id(), donor.id, day).await;
    }
    lock_offering(&services, &admin, offering.id()).await;
    let year = TaxYear::new(2025);
    let schedule = services
        .reports
        .gift_aid_report(&admin, year.clone())
        .await
        .unwrap();
    assert_eq!(schedule.len(), 1);
    assert_eq!(schedule[0].donation_date, april(6));
    assert_eq!(schedule[0].donor_name, "Declared Name");
    assert_eq!(
        schedule[0].donor_address.as_ref().unwrap().line1,
        "1 Old Road"
    );
    let matching = services
        .gasds_claims
        .claim_readiness(&admin, year.clone())
        .await
        .unwrap();
    assert_eq!(matching.gift_aid_amount.pence(), 100);

    services
        .donors
        .update_donor(
            &admin,
            donor.id,
            CreateDonorInput {
                first_name: donor.first_name,
                last_name: donor.last_name,
                preferred_name: None,
                donor_type: DonorType::NonUk,
                address_line1: Some("2 Road".into()),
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
    let totals = services
        .reports
        .donor_report(&admin, april(6), april(7))
        .await
        .unwrap();
    assert!(!totals[0].gift_aid_eligible);
    let readiness = services
        .reports
        .gift_aid_readiness(&admin, year.clone())
        .await
        .unwrap();
    let matching = services
        .gasds_claims
        .claim_readiness(&admin, year)
        .await
        .unwrap();
    assert_eq!(readiness.total_amount.pence(), 0);
    assert_eq!(matching.gift_aid_amount, readiness.total_amount);
}

#[tokio::test]
async fn subject_export_requires_both_donor_management_and_claim_reports() {
    let (services, admin) = bootstrap_admin().await;
    let donor = create_uk_donor(&services, &admin, "Kim", "Jones", "4 Lane", "AA1 1AA").await;
    let operator =
        User::create("gift", "Gift Aid", None, RoleSet::new(vec![Role::GiftAid])).unwrap();
    let scoped = services
        .donors
        .get_donor(&operator, donor.id)
        .await
        .unwrap()
        .unwrap();
    assert!(scoped.lawful_basis.is_none());
    assert!(donor.lawful_basis.is_some());
    let bookkeeper =
        User::create("books", "Books", None, RoleSet::new(vec![Role::Bookkeeper])).unwrap();
    let counter =
        User::create("count", "Counter", None, RoleSet::new(vec![Role::Counter])).unwrap();
    for actor in [operator, bookkeeper, counter] {
        assert!(matches!(
            services.reports.gdpr_report(&actor, donor.id).await,
            Err(AppError::Unauthorized(_))
        ));
    }
    assert!(!services
        .audit
        .list(&admin)
        .await
        .unwrap()
        .iter()
        .any(|e| e.action == AuditAction::ReportGenerated && e.entity_id == Some(donor.id)));
    let report = services
        .reports
        .gdpr_report(&admin, donor.id)
        .await
        .unwrap();
    assert_eq!(report.donor.lawful_basis, donor.lawful_basis);
}

#[tokio::test]
async fn transferring_the_same_gift_id_does_not_transfer_prior_audit_events() {
    let (services, admin) = bootstrap_admin().await;
    let alice = create_uk_donor(&services, &admin, "Alice", "Brown", "1 Road", "AA1 1AA").await;
    let bob = create_uk_donor(&services, &admin, "Bob", "Green", "2 Road", "AA1 1AA").await;
    let meeting = create_test_meeting(&services, &admin, "Transfer").await;
    let offering = create_test_offering(&services, &admin, meeting.id).await;
    let id = offering.id();
    services
        .offerings
        .set_attendance(&admin, id, 21)
        .await
        .unwrap();
    let transferred = add_gift(&services, &admin, id, alice.id, april(5)).await;
    // Alice continues to contribute to this collection even after the transfer.
    let retained = add_gift(&services, &admin, id, alice.id, april(6)).await;
    lock_offering(&services, &admin, id).await;
    services
        .audit
        .record(
            &admin,
            AuditAction::DonationChanged,
            "Donation",
            Some(transferred),
            Some(serde_json::json!({"other": bob.id})),
            Some(serde_json::json!({"other": bob.id})),
            Some("mixed audit note".into()),
        )
        .await
        .unwrap();
    let mut corrected = Donation::named(
        id,
        bob.id,
        Money::from_pence(100).unwrap(),
        DonationType::Tithe,
        PaymentMethod::Cheque,
        Some("B-only-reference".into()),
        None,
    )
    .unwrap()
    .with_date(april(5));
    corrected.id = transferred;
    approve_offering_amendment(
        &services,
        &admin,
        id,
        "transfer Alice Brown to Bob Green",
        vec![
            AmendmentChange::RemoveDonation(transferred),
            AmendmentChange::AddDonation(corrected),
        ],
        "transfer_counter",
        "transfer_checker",
    )
    .await;
    approve_offering_amendment(
        &services,
        &admin,
        id,
        "withdraw Bob's gift and fix attendance",
        vec![
            AmendmentChange::RemoveDonation(transferred),
            AmendmentChange::SetAttendance(22),
        ],
        "withdraw_counter",
        "withdraw_checker",
    )
    .await;
    let first = services
        .reports
        .gdpr_report(&admin, alice.id)
        .await
        .unwrap();
    let second = services.reports.gdpr_report(&admin, bob.id).await.unwrap();
    assert_eq!(first.donations.len(), 2);
    assert_eq!(second.donations.len(), 1);
    assert_eq!(first.amendments.len(), 1);
    assert_eq!(second.amendments.len(), 2);
    assert_eq!(first.amendments[0].id(), second.amendments[0].id());
    assert_eq!(
        first.amendments[0].changes(),
        &[AmendmentChange::RemoveDonation(transferred)]
    );
    let original_event = first
        .audit_events
        .iter()
        .find(|e| e.action == AuditAction::DonationChanged && e.entity_id == Some(transferred))
        .unwrap();
    assert!(original_event.reason.is_none());
    assert!(original_event.old_state.is_none() && original_event.new_state.is_none());
    assert!(second.audit_events.iter().all(|e| e.entity != "Donation"));
    let alice_export = serde_json::to_string(&first).unwrap();
    let bob_export = serde_json::to_string(&second).unwrap();
    assert!(!alice_export.contains(&second.amendments[1].id().to_string()));
    assert!(!alice_export.contains("B-only-reference"));
    assert!(!alice_export.contains(&bob.id.to_string()));
    assert!(!bob_export.contains(&retained.to_string()));
    assert!(!bob_export.contains("A-only-reference"));
    assert!(!bob_export.contains(&alice.id.to_string()));
    assert!(bob_export.contains("B-only-reference"));
}

#[tokio::test]
async fn retention_includes_approved_additions_even_after_their_removal() {
    use offering_persistence::{DonationRepository, DonorRepository, RepoError};

    let store = Box::leak(Box::new(SqliteStore::from_pool(
        connect_in_memory().await.unwrap(),
    )));
    let services = build_services_from_store(store);
    let admin = services
        .auth
        .bootstrap("admin", "pw", "Admin")
        .await
        .unwrap();
    let original = create_uk_donor(&services, &admin, "Older", "Gift", "1 Road", "AA1 1AA").await;
    let donor = create_uk_donor(&services, &admin, "Recent", "Gift", "2 Road", "AA1 1AA").await;
    let meeting = create_test_meeting(&services, &admin, "Retention").await;
    let offering = create_test_offering(&services, &admin, meeting.id).await;
    let id = offering.id();
    services
        .offerings
        .set_attendance(&admin, id, 10)
        .await
        .unwrap();
    let old_date = NaiveDate::from_ymd_opt(2010, 6, 1).unwrap();
    let old = add_gift(&services, &admin, id, original.id, old_date).await;
    lock_offering(&services, &admin, id).await;
    let addition = Donation::named(
        id,
        donor.id,
        Money::from_pence(200).unwrap(),
        DonationType::Tithe,
        PaymentMethod::Cheque,
        None,
        None,
    )
    .unwrap();
    let added = addition.id;
    let mut proposal = addition.clone();
    proposal.donor_id = Some(original.id);
    proposal.id = Uuid::new_v4();
    services
        .amendments
        .create_amendment(
            &admin,
            id,
            "still a proposal",
            vec![AmendmentChange::AddDonation(proposal)],
        )
        .await
        .unwrap();
    let before = store
        .donations
        .retention_history(Some(donor.id))
        .await
        .unwrap();
    assert!(before.donations.is_empty());
    approve_offering_amendment(
        &services,
        &admin,
        id,
        "correct the gifts",
        vec![
            AmendmentChange::RemoveDonation(old),
            AmendmentChange::AddDonation(addition),
        ],
        "retain_counter",
        "retain_checker",
    )
    .await;

    // Force an approval between the check and the write. The donor row
    // itself did not change, but the evidence did.
    let mut stale = donor.clone();
    stale.first_name = "Redacted".into();
    stale.deactivate();
    assert!(matches!(
        store
            .donors
            .redact(stale, donor.updated_at, before.evidence_revision)
            .await,
        Err(RepoError::Conflict(_))
    ));
    assert_retention_blocks_recent_gift(&services, &admin, donor.id, old).await;
    approve_offering_amendment(
        &services,
        &admin,
        id,
        "remove the added gift",
        vec![AmendmentChange::RemoveDonation(added)],
        "remove_counter",
        "remove_checker",
    )
    .await;
    assert_retention_blocks_recent_gift(&services, &admin, donor.id, old).await;
    // Only an expired original and an unapproved proposal belong to this donor.
    services
        .donors
        .redact_donor_pii(&admin, original.id, "past deadline")
        .await
        .unwrap();
}

async fn assert_retention_blocks_recent_gift(
    services: &Services<'static>,
    admin: &User,
    donor_id: Uuid,
    original_gift: Uuid,
) {
    let report = services.retention.report(admin).await.unwrap();
    assert_eq!(report.donations.total, 2);
    assert_eq!(report.donations.within, 1);
    assert_eq!(report.donations.expired, 1);
    assert!(report.expired.iter().any(|r| r.record_id == original_gift));
    let err = services
        .donors
        .redact_donor_pii(admin, donor_id, "subject request")
        .await
        .unwrap_err();
    assert!(matches!(err, AppError::Conflict(_)));
    assert!(err.to_string().contains("retention window"));
    let donor = services
        .donors
        .get_donor(admin, donor_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(donor.first_name, "Recent");
}

#[tokio::test]
async fn declaration_without_receipt_uses_end_day_for_report_and_redaction() {
    let (services, admin) = bootstrap_admin().await;
    let old = NaiveDate::from_ymd_opt(2010, 6, 1).unwrap();
    for (name, end, expired) in [
        (
            "Early",
            old.and_time(chrono::NaiveTime::MIN).and_utc(),
            true,
        ),
        ("Late", Utc::now(), false),
    ] {
        let donor =
            create_uk_donor(&services, &admin, name, "Receipt", "3 Street", "AA1 1AA").await;
        let mut details =
            multiple_declaration_details(&donor.display_name(), "3 Street", "AA1 1AA", 30);
        details.received_at = None;
        details.effective_from = old
            .pred_opt()
            .unwrap()
            .and_time(chrono::NaiveTime::MIN)
            .and_utc();
        let declaration = services
            .gift_aid
            .create_declaration(&admin, donor.id, details)
            .await
            .unwrap();
        let active = services.retention.report(&admin).await.unwrap();
        assert_eq!(active.gift_aid_declarations.within, 1);
        services
            .gift_aid
            .end_declaration(&admin, declaration.id, end, None)
            .await
            .unwrap();
        let report = services.retention.report(&admin).await.unwrap();
        let item = report
            .expired
            .iter()
            .find(|r| r.record_id == declaration.id);
        let redaction = services
            .donors
            .redact_donor_pii(&admin, donor.id, "subject request")
            .await;
        if expired {
            let record = item.unwrap();
            assert_eq!(record.record_date, old);
            assert_eq!(
                record.deadline,
                NaiveDate::from_ymd_opt(2018, 4, 5).unwrap()
            );
            redaction.unwrap();
        } else {
            assert!(item.is_none());
            assert_eq!(report.gift_aid_declarations.within, 1);
            assert!(matches!(redaction, Err(AppError::Conflict(_))));
        }
    }
}

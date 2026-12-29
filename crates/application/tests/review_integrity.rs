mod common;

use chrono::Utc;
use common::*;
use offering_domain::entities::amendment::AmendmentChange;

#[tokio::test]
async fn pending_cash_correction() {
    let (services, admin) = bootstrap_admin().await;
    let meeting = create_test_meeting(&services, &admin, "Sunday").await;
    let offering = setup_offering_with_loose_cash(
        &services,
        &admin,
        meeting.id,
        60,
        2000,
        Denomination::Note1000p,
        2,
    )
    .await;
    lock_offering(&services, &admin, offering.id()).await;
    approve_offering_amendment(
        &services,
        &admin,
        offering.id(),
        "recount",
        vec![AmendmentChange::SetCashDenominations(cash_total(
            Denomination::Note500p,
            3,
        ))],
        "counter",
        "checker",
    )
    .await;
    let issues = services
        .amendments
        .validate_offering(&admin, offering.id())
        .await
        .unwrap();
    let candidate = services
        .banking
        .available_offerings_for_deposit(&admin)
        .await
        .unwrap();
    let result = services
        .banking
        .create_deposit(&admin, vec![offering.id()], Utc::now(), None)
        .await;
    assert!(candidate.is_empty());
    assert!(issues.iter().any(|issue| issue.blocking));
    assert!(matches!(result, Err(AppError::Validation(_))));
    assert!(services
        .banking
        .list_deposits(&admin)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn out_of_order_approvals() {
    let (services, admin) = bootstrap_admin().await;
    let meeting = create_test_meeting(&services, &admin, "Sunday").await;
    let offering = setup_offering_with_loose_cash(
        &services,
        &admin,
        meeting.id,
        60,
        2000,
        Denomination::Note1000p,
        2,
    )
    .await;
    lock_offering(&services, &admin, offering.id()).await;
    let (counter, checker) =
        create_counter_and_checker(&services, &admin, "counter", "checker").await;
    let mut ids = Vec::new();
    for attendance in [10, 20] {
        let proposal = services
            .amendments
            .create_amendment(
                &admin,
                offering.id(),
                "correct attendance",
                vec![AmendmentChange::SetAttendance(attendance)],
            )
            .await
            .unwrap();
        services
            .amendments
            .sign_amendment_counter(&counter, proposal.id(), None)
            .await
            .unwrap();
        services
            .amendments
            .sign_amendment_checker(&checker, proposal.id(), None)
            .await
            .unwrap();
        ids.push(proposal.id());
    }
    services
        .amendments
        .approve_amendment(&admin, ids[1])
        .await
        .unwrap();
    services
        .amendments
        .approve_amendment(&admin, ids[0])
        .await
        .unwrap();
    let current = services
        .offerings
        .get_offering(&admin, offering.id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.attendance(), Some(10));
}

#[tokio::test]
async fn account_audit() {
    let (s, a) = bootstrap_admin().await;
    let u = s
        .auth
        .create_user(
            &a,
            "user",
            "fixture password",
            "User",
            None,
            RoleSet::new(vec![Role::Counter]),
        )
        .await
        .unwrap();
    s.auth.set_active(&a, u.id, false).await.unwrap();
    let e = s
        .audit
        .list(&a)
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.entity_id == Some(u.id) && e.old_state.is_some())
        .unwrap();
    assert_eq!(e.entity, "User");
    assert_eq!(
        e.action,
        offering_domain::entities::audit_event::AuditAction::UserChanged
    );
    let before = e.old_state.unwrap()["is_active"].as_bool().unwrap();
    let after = e.new_state.unwrap()["is_active"].as_bool().unwrap();
    assert_eq!((before, after), (true, false));
}

#[tokio::test]
async fn restore_preserves_backup_selection() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.sqlite");
    let store = Box::leak(Box::new(
        SqliteStore::open(path.to_str().unwrap()).await.unwrap(),
    ));
    let s = build_services_from_store(store);
    let a = s
        .auth
        .bootstrap("admin", "fixture password", "Admin")
        .await
        .unwrap();
    let folder = dir.path().join("backups");
    let first = s.backups.create_backup(&a, &folder, "").await.unwrap();
    let second = s.backups.create_backup(&a, &folder, "").await.unwrap();
    let n = s.backups.list_backups(&a).await.unwrap().len();
    s.backups
        .restore_backup(
            &a,
            &path,
            std::path::Path::new(&first.backup_path),
            &dir.path().join("pre_restore"),
            "",
        )
        .await
        .unwrap();
    let n2 = s.backups.list_backups(&a).await.unwrap().len();
    assert!(std::path::Path::new(&second.backup_path).exists());
    assert_eq!(n, 2);
    assert_eq!(n2, 2);
    let choices = s.backups.restore_choices(&a).await.unwrap();
    assert_eq!(choices.len(), 3);
    let safety = choices.iter().find(|row| row.is_automatic).unwrap();
    let safe_path = offering_infrastructure::backup::resolve_restore_path(
        dir.path(),
        std::path::Path::new(&safety.backup_path),
    )
    .unwrap();
    assert!(offering_infrastructure::backup::resolve_restore_path(dir.path(), &path).is_err());
    s.backups
        .restore_backup(&a, &path, &safe_path, &dir.path().join("pre_restore"), "")
        .await
        .unwrap();
    assert_eq!(s.backups.list_backups(&a).await.unwrap().len(), 2);
    let fresh = SqliteStore::open(dir.path().join("fresh.sqlite").to_str().unwrap())
        .await
        .unwrap();
    let fresh_services = build_services_from_store(Box::leak(Box::new(fresh)));
    let new_admin = fresh_services
        .auth
        .bootstrap("fresh", "fixture password", "Admin")
        .await
        .unwrap();
    assert_eq!(
        fresh_services
            .backups
            .list_backups(&new_admin)
            .await
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn csv_distinct_donors() {
    let (s, a) = bootstrap_admin().await;
    let csv = "first_name,last_name,address,postcode,email\nAlice,Smith,1 Road,AA1 1AA,alice@example.org\nBob,Smith,2 Street,BB1 1BB,\n";
    let r = s.migration.import_donors_csv(&a, csv, None).await.unwrap();
    assert_eq!(r.created, 2);
    let same_email = "first_name,last_name,email\nChris,Jones,ALICE@example.org\n";
    let result = s
        .migration
        .import_donors_csv(&a, same_email, None)
        .await
        .unwrap();
    assert_eq!((result.created, result.needs_review), (0, 1));
    let retry =
        "first_name,last_name,address,postcode\nAlice,Smith,3 Street,BB1 1BB\nNew,Donor,,\n";
    let result = s
        .migration
        .import_donors_csv(&a, retry, None)
        .await
        .unwrap();
    assert_eq!(
        (result.created, result.needs_review, result.duplicates),
        (1, 1, 0)
    );
    let result = s
        .migration
        .import_csv_rows(&a, retry, None, Some(2))
        .await
        .unwrap();
    assert_eq!((result.created, result.rows.len()), (1, 1));
    let again = s
        .migration
        .import_csv_rows(&a, retry, None, Some(2))
        .await
        .unwrap();
    assert_eq!((again.created, again.duplicates), (0, 1));
}

#[tokio::test]
async fn declaration_retention_agrees() {
    let (s, a) = bootstrap_admin().await;
    let d = create_uk_donor(&s, &a, "Gift", "Aid", "1 Gift Rd", "AA1 1AA").await;
    let dec = s
        .gift_aid
        .create_declaration(
            &a,
            d.id,
            multiple_declaration_details("Gift Aid", "1 Gift Rd", "AA1 1AA", 3200),
        )
        .await
        .unwrap();
    s.gift_aid
        .end_declaration(&a, dec.id, Utc::now(), Some("ended"))
        .await
        .unwrap();
    let r = s.retention.report(&a).await.unwrap();
    assert_eq!(r.gift_aid_declarations.within, 1);
    let redacted = s.donors.redact_donor_pii(&a, d.id, "test").await.is_ok();
    assert!(!redacted);
}

#[tokio::test]
async fn checker_can_read_meeting_labels_without_managing_meetings() {
    let (s, admin) = bootstrap_admin().await;
    let checker = s
        .auth
        .create_user(
            &admin,
            "check",
            "pw",
            "Checker",
            None,
            RoleSet::new(vec![Role::Checker]),
        )
        .await
        .unwrap();
    s.meetings
        .create_meeting(&admin, "Sunday", 0, "10:00", Some(80))
        .await
        .unwrap();
    assert_eq!(
        s.meetings.list_meetings(&checker).await.unwrap()[0].estimated_attendance,
        None
    );
    assert_eq!(
        s.meetings
            .list_active_meetings(&checker)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(s
        .meetings
        .create_meeting(&checker, "Other", 0, "10:00", None)
        .await
        .is_err());
}

#[tokio::test]
async fn imported_donor_status_and_declarations_use_separate_permissions() {
    use offering_domain::entities::donor::DonorType;
    let (s, admin) = bootstrap_admin().await;
    let gift = s
        .auth
        .create_user(
            &admin,
            "gift",
            "pw",
            "Gift",
            None,
            RoleSet::new(vec![Role::GiftAid]),
        )
        .await
        .unwrap();
    let csv = "first_name,last_name,address,postcode,email\nAlice,Smith,1 Road,AA1 1AA,contact@example.org\n";
    s.migration
        .import_donors_csv(
            &admin,
            csv,
            Some(offering_domain::entities::donor::LawfulBasis::Consent),
        )
        .await
        .unwrap();
    let d = s.donors.list_active_donors(&gift).await.unwrap().remove(0);
    assert!(d.email.is_none() && d.lawful_basis.is_none());
    assert_eq!(d.donor_type, DonorType::Unknown);
    assert!(s
        .donors
        .search_donors(&gift, "contact@example.org", true)
        .await
        .unwrap()
        .is_empty());
    let input = CreateDonorInput {
        first_name: "Alice".into(),
        last_name: "Smith".into(),
        preferred_name: None,
        donor_type: DonorType::Uk,
        address_line1: Some("1 Road".into()),
        address_line2: None,
        address_line3: None,
        postcode: Some("AA1 1AA".into()),
        email: Some("contact@example.org".into()),
        phone: None,
        lawful_basis: None,
        privacy_notice_version: None,
    };
    assert!(s
        .donors
        .update_donor(&gift, d.id, input.clone())
        .await
        .is_err());
    s.donors.update_donor(&admin, d.id, input).await.unwrap();
    assert_eq!(
        s.donors
            .get_donor(&gift, d.id)
            .await
            .unwrap()
            .unwrap()
            .donor_type,
        DonorType::Uk
    );
    let dec = s
        .gift_aid
        .create_declaration(
            &gift,
            d.id,
            multiple_declaration_details("Alice Smith", "1 Road", "AA1 1AA", 60),
        )
        .await
        .unwrap();
    assert_eq!(dec.donor_id, d.id);
    assert!(
        s.gift_aid
            .donor_eligibility_summary(&gift, d.id)
            .await
            .unwrap()
            .has_active_declaration
    );
}

#[tokio::test]
async fn deleting_a_declaration_amendment_audits_the_deleted_record() {
    use offering_domain::entities::{
        audit_event::AuditAction, declaration_amendment::DeclarationChange,
    };
    let (s, gift) = bootstrap_admin().await;
    let donor = create_uk_donor(&s, &gift, "Alice", "Smith", "1 Road", "AA1 1AA").await;
    let dec = s
        .gift_aid
        .create_declaration(
            &gift,
            donor.id,
            multiple_declaration_details("Alice Smith", "1 Road", "AA1 1AA", 60),
        )
        .await
        .unwrap();
    let amendment = s
        .gift_aid
        .create_declaration_amendment(
            &gift,
            dec.id,
            "end",
            DeclarationChange::EndDeclaration {
                at: Utc::now(),
                reason: None,
            },
        )
        .await
        .unwrap();
    s.gift_aid
        .delete_declaration_amendment(&gift, amendment.id)
        .await
        .unwrap();
    let events = s.audit.list(&gift).await.unwrap();
    let e = events
        .iter()
        .find(|e| {
            e.entity_id == Some(amendment.id)
                && e.action == AuditAction::DeclarationAmendmentDeleted
        })
        .unwrap();
    assert_eq!(e.entity, "DeclarationAmendment");
    assert!(e.old_state.is_some() && e.new_state.is_none());
}

#[tokio::test]
async fn stale_deletes_after_reconciliation_or_approval_preserve_evidence() {
    use offering_persistence::{AmendmentRepository, BankDepositRepository, RepoError};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.sqlite");
    let store = Box::leak(Box::new(
        SqliteStore::open(path.to_str().unwrap()).await.unwrap(),
    ));
    let other = SqliteStore::open(path.to_str().unwrap()).await.unwrap();
    let s = build_services_from_store(store);
    let admin = s.auth.bootstrap("admin", "pw", "Admin").await.unwrap();
    let meeting = create_test_meeting(&s, &admin, "Sunday").await;
    let offering = setup_offering_with_loose_cash(
        &s,
        &admin,
        meeting.id,
        20,
        1000,
        Denomination::Note1000p,
        1,
    )
    .await;
    lock_and_bank(&s, &admin, offering.id(), "bank").await;
    let pending = other.bank_deposits.list().await.unwrap().remove(0);
    let reconciled = s
        .banking
        .record_actuals(&admin, pending.id, 0, 0, 0)
        .await
        .unwrap();
    for token in [pending.updated_at, reconciled.updated_at] {
        assert!(matches!(
            other.bank_deposits.delete(pending.id, token).await,
            Err(RepoError::Conflict(_))
        ));
    }
    assert!(
        other
            .bank_deposits
            .get(pending.id)
            .await
            .unwrap()
            .unwrap()
            .actuals_recorded
    );
    let amend = s
        .amendments
        .create_amendment(
            &admin,
            offering.id(),
            "change",
            vec![AmendmentChange::SetAttendance(99)],
        )
        .await
        .unwrap();
    let (counter, checker) = create_counter_and_checker(&s, &admin, "count", "check").await;
    s.amendments
        .sign_amendment_counter(&counter, amend.id(), None)
        .await
        .unwrap();
    assert!(matches!(
        other
            .amendments
            .delete(amend.id(), amend.updated_at())
            .await,
        Err(RepoError::Conflict(_))
    ));
    s.amendments
        .sign_amendment_checker(&checker, amend.id(), None)
        .await
        .unwrap();
    let approved = s
        .amendments
        .approve_amendment(&admin, amend.id())
        .await
        .unwrap();
    assert!(matches!(
        other
            .amendments
            .delete(amend.id(), approved.updated_at())
            .await,
        Err(RepoError::Conflict(_))
    ));
}

#[tokio::test]
async fn stale_declaration_delete_preserves_an_approval_by_another_connection() {
    use offering_domain::entities::declaration_amendment::DeclarationChange;
    use offering_persistence::{DeclarationAmendmentRepository, RepoError};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.sqlite");
    let store = Box::leak(Box::new(
        SqliteStore::open(path.to_str().unwrap()).await.unwrap(),
    ));
    let other = SqliteStore::open(path.to_str().unwrap()).await.unwrap();
    let s = build_services_from_store(store);
    let admin = s.auth.bootstrap("admin", "pw", "Admin").await.unwrap();
    let donor = create_uk_donor(&s, &admin, "John", "Smith", "1 Road", "AA1 1AA").await;
    let dec = s
        .gift_aid
        .create_declaration(
            &admin,
            donor.id,
            multiple_declaration_details("John Smith", "1 Road", "AA1 1AA", 60),
        )
        .await
        .unwrap();
    let da = s
        .gift_aid
        .create_declaration_amendment(
            &admin,
            dec.id,
            "end",
            DeclarationChange::EndDeclaration {
                at: Utc::now(),
                reason: None,
            },
        )
        .await
        .unwrap();
    approve_declaration_amendment_flow(&s, &admin, da.id, "count2", "check2").await;
    let approved = other
        .declaration_amendments
        .get(da.id)
        .await
        .unwrap()
        .unwrap();
    for token in [da.updated_at, approved.updated_at] {
        assert!(matches!(
            other.declaration_amendments.delete(da.id, token).await,
            Err(RepoError::Conflict(_))
        ));
    }
}

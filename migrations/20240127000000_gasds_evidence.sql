-- Preserve the building chosen at draft time. Legacy community claims
-- have no stored selection. They count against every building's ceiling
-- until rejected, and pending ones must be reviewed and redrafted.
ALTER TABLE gasds_claims ADD COLUMN community_building_id TEXT REFERENCES community_buildings(id);

-- Claim evaluation reads several repositories. Compare this revision in
-- the same INSERT/UPDATE that reserves the money. SQLite serializes writers,
-- so a changed allocation or source invalidates the whole calculation,
-- including writes by another process. Audit events do not affect eligibility.
CREATE TABLE gasds_evidence (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    revision INTEGER NOT NULL
);
INSERT INTO gasds_evidence (singleton, revision) VALUES (1, 0);

CREATE TRIGGER gasds_evidence_gasds_claims_insert AFTER INSERT ON gasds_claims
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;
CREATE TRIGGER gasds_evidence_gasds_claims_update AFTER UPDATE ON gasds_claims
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;
CREATE TRIGGER gasds_evidence_gasds_claims_delete AFTER DELETE ON gasds_claims
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;

CREATE TRIGGER gasds_evidence_bank_deposits_insert AFTER INSERT ON bank_deposits
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;
CREATE TRIGGER gasds_evidence_bank_deposits_update AFTER UPDATE ON bank_deposits
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;
CREATE TRIGGER gasds_evidence_bank_deposits_delete AFTER DELETE ON bank_deposits
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;

CREATE TRIGGER gasds_evidence_bank_deposit_items_insert AFTER INSERT ON bank_deposit_items
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;
CREATE TRIGGER gasds_evidence_bank_deposit_items_update AFTER UPDATE ON bank_deposit_items
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;
CREATE TRIGGER gasds_evidence_bank_deposit_items_delete AFTER DELETE ON bank_deposit_items
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;

CREATE TRIGGER gasds_evidence_offerings_insert AFTER INSERT ON offerings
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;
CREATE TRIGGER gasds_evidence_offerings_update AFTER UPDATE ON offerings
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;
CREATE TRIGGER gasds_evidence_offerings_delete AFTER DELETE ON offerings
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;

CREATE TRIGGER gasds_evidence_donations_insert AFTER INSERT ON donations
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;
CREATE TRIGGER gasds_evidence_donations_update AFTER UPDATE ON donations
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;
CREATE TRIGGER gasds_evidence_donations_delete AFTER DELETE ON donations
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;

CREATE TRIGGER gasds_evidence_offering_cash_denominations_insert AFTER INSERT ON offering_cash_denominations
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;
CREATE TRIGGER gasds_evidence_offering_cash_denominations_update AFTER UPDATE ON offering_cash_denominations
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;
CREATE TRIGGER gasds_evidence_offering_cash_denominations_delete AFTER DELETE ON offering_cash_denominations
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;

CREATE TRIGGER gasds_evidence_donation_cash_denominations_insert AFTER INSERT ON donation_cash_denominations
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;
CREATE TRIGGER gasds_evidence_donation_cash_denominations_update AFTER UPDATE ON donation_cash_denominations
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;
CREATE TRIGGER gasds_evidence_donation_cash_denominations_delete AFTER DELETE ON donation_cash_denominations
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;

CREATE TRIGGER gasds_evidence_amendments_insert AFTER INSERT ON amendments
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;
CREATE TRIGGER gasds_evidence_amendments_update AFTER UPDATE ON amendments
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;
CREATE TRIGGER gasds_evidence_amendments_delete AFTER DELETE ON amendments
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;

CREATE TRIGGER gasds_evidence_donors_insert AFTER INSERT ON donors
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;
CREATE TRIGGER gasds_evidence_donors_update AFTER UPDATE ON donors
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;
CREATE TRIGGER gasds_evidence_donors_delete AFTER DELETE ON donors
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;

CREATE TRIGGER gasds_evidence_gift_aid_declarations_insert AFTER INSERT ON gift_aid_declarations
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;
CREATE TRIGGER gasds_evidence_gift_aid_declarations_update AFTER UPDATE ON gift_aid_declarations
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;
CREATE TRIGGER gasds_evidence_gift_aid_declarations_delete AFTER DELETE ON gift_aid_declarations
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;

CREATE TRIGGER gasds_evidence_meetings_insert AFTER INSERT ON meetings
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;
CREATE TRIGGER gasds_evidence_meetings_update AFTER UPDATE ON meetings
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;
CREATE TRIGGER gasds_evidence_meetings_delete AFTER DELETE ON meetings
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;

CREATE TRIGGER gasds_evidence_community_buildings_insert AFTER INSERT ON community_buildings
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;
CREATE TRIGGER gasds_evidence_community_buildings_update AFTER UPDATE ON community_buildings
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;
CREATE TRIGGER gasds_evidence_community_buildings_delete AFTER DELETE ON community_buildings
BEGIN UPDATE gasds_evidence SET revision = revision + 1; END;

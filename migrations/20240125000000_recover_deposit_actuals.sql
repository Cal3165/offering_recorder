-- Preserve banking evidence from before actuals_recorded was introduced.
-- The only BankDepositUpdated action is recording actuals, including £0.
UPDATE bank_deposits
SET actuals_recorded = 1
WHERE actuals_recorded = 0 AND (
    actual_cash_pence <> 0 OR actual_cheques_pence <> 0 OR actual_other_pence <> 0
    OR EXISTS (
        SELECT 1 FROM audit_events a
        WHERE a.entity = 'BankDeposit' AND a.entity_id = bank_deposits.id
          AND a.action = '"BankDepositUpdated"'
    )
);

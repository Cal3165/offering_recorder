-- Before approval timestamps existed, creation order was the only recorded
-- replay order. Keep that prefix, then replay dated approvals in order.
ALTER TABLE amendments ADD COLUMN approval_seq INTEGER;

WITH ordered AS (
    SELECT id, row_number() OVER (
        PARTITION BY offering_id
        ORDER BY approved_at IS NOT NULL, approved_at, created_at, rowid
    ) AS seq
    FROM amendments
    WHERE status = '"Approved"'
)
UPDATE amendments
SET approval_seq = (SELECT seq FROM ordered WHERE ordered.id = amendments.id)
WHERE status = '"Approved"';

CREATE UNIQUE INDEX idx_amendments_approval_seq
    ON amendments(offering_id, approval_seq) WHERE approval_seq IS NOT NULL;

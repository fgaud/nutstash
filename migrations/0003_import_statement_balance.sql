-- Record per-statement metadata on import rows so balance computation can
-- anchor on a known point in time (a statement's Previous Balance)
-- instead of summing every imported transaction. All fields are nullable:
-- CSV imports leave them NULL and fall back to sum-all.

ALTER TABLE imports ADD COLUMN previous_balance TEXT;
ALTER TABLE imports ADD COLUMN new_balance      TEXT;
ALTER TABLE imports ADD COLUMN period_start     TEXT;
ALTER TABLE imports ADD COLUMN period_end       TEXT;

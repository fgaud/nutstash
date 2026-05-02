-- Per-account opt-in for holding rows in currencies other than
-- accounts.currency. Default 0 preserves the single-currency invariant
-- that every Rogers/CIBC/Wealthsimple importer relies on. Wise is the
-- first (and currently only) importer that needs it.

ALTER TABLE accounts ADD COLUMN multi_currency INTEGER NOT NULL DEFAULT 0
    CHECK (multi_currency IN (0, 1));

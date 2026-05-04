-- Add EQ Bank (Equitable Bank's online cash account) to the closed list of
-- supported institutions. SQLite can't alter a CHECK constraint in place, so
-- rebuild the accounts table the same way 0008 did.

CREATE TABLE accounts_new (
    id             INTEGER PRIMARY KEY,
    name           TEXT NOT NULL,
    institution    TEXT NOT NULL CHECK (institution IN ('Rogers','CIBC','Wealthsimple','Wise','EQBank')),
    kind           TEXT NOT NULL CHECK (kind IN ('Cash','CreditCard','Brokerage')),
    currency       TEXT NOT NULL CHECK (currency IN ('CAD','USD','EUR')),
    multi_currency INTEGER NOT NULL DEFAULT 0 CHECK (multi_currency IN (0, 1)),
    opened_at      TEXT CHECK (opened_at IS NULL OR strftime('%Y-%m-%dT%H:%M:%fZ', opened_at) IS NOT NULL),
    closed_at      TEXT CHECK (closed_at IS NULL OR strftime('%Y-%m-%dT%H:%M:%fZ', closed_at) IS NOT NULL)
);

INSERT INTO accounts_new (id, name, institution, kind, currency, multi_currency, opened_at, closed_at)
SELECT id, name, institution, kind, currency, multi_currency, opened_at, closed_at
FROM accounts;

DROP TABLE accounts;
ALTER TABLE accounts_new RENAME TO accounts;

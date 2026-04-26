-- Merge the three cash-equivalent account kinds (checking, savings, cash)
-- into a single `Cash` kind, and switch the stored identifiers to PascalCase
-- so they match the Rust enum variants. SQLite can't ALTER a CHECK constraint
-- in place, so rebuild the table. Do the value mapping in the copy step so we
-- never try to store a new-vocabulary value under the old CHECK (or vice versa).

CREATE TABLE accounts_new (
    id          INTEGER PRIMARY KEY,
    name        TEXT NOT NULL,
    institution TEXT NOT NULL,
    kind        TEXT NOT NULL CHECK (kind IN ('Cash','CreditCard','Brokerage')),
    currency    TEXT NOT NULL CHECK (currency IN ('CAD','USD','EUR')),
    opened_at   TEXT CHECK (opened_at IS NULL OR strftime('%Y-%m-%dT%H:%M:%fZ', opened_at) IS NOT NULL),
    closed_at   TEXT CHECK (closed_at IS NULL OR strftime('%Y-%m-%dT%H:%M:%fZ', closed_at) IS NOT NULL)
);

INSERT INTO accounts_new (id, name, institution, kind, currency, opened_at, closed_at)
SELECT
    id, name, institution,
    CASE kind
        WHEN 'checking'    THEN 'Cash'
        WHEN 'savings'     THEN 'Cash'
        WHEN 'cash'        THEN 'Cash'
        WHEN 'credit_card' THEN 'CreditCard'
        WHEN 'brokerage'   THEN 'Brokerage'
        ELSE kind
    END AS kind,
    currency, opened_at, closed_at
FROM accounts;

DROP TABLE accounts;
ALTER TABLE accounts_new RENAME TO accounts;

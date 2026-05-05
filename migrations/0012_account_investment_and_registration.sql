-- Rename the `Brokerage` account kind to `Investment` (to match the
-- vocabulary institutions actually use — Wealthsimple and Questrade both
-- call these "investment accounts"), and add a `registration` tag so the
-- app can distinguish RRSP / TFSA / RESP / non-registered holdings
-- without parsing the free-form account name. `CreditCard` accounts
-- never carry a registration; the CHECK enforces that pairing.
--
-- SQLite can't ALTER a CHECK in place, so rebuild accounts (same pattern
-- as 0002 / 0008 / 0009). The copy step remaps `'Brokerage'` →
-- `'Investment'` and backfills registration: existing non-credit-card
-- rows land on `'NonRegistered'` so the user can reclassify RRSP /
-- TFSA / RESP by hand through /accounts/:id/edit afterward.

CREATE TABLE accounts_new (
    id             INTEGER PRIMARY KEY,
    name           TEXT NOT NULL,
    institution    TEXT NOT NULL CHECK (institution IN
                       ('Rogers','CIBC','Wealthsimple','Wise','EQBank')),
    kind           TEXT NOT NULL CHECK (kind IN
                       ('Cash','CreditCard','Investment')),
    currency       TEXT NOT NULL CHECK (currency IN ('CAD','USD','EUR')),
    multi_currency INTEGER NOT NULL DEFAULT 0 CHECK (multi_currency IN (0, 1)),
    registration   TEXT CHECK (
        (kind = 'CreditCard' AND registration IS NULL)
        OR (kind IN ('Cash','Investment') AND registration IN
            ('RRSP','TFSA','RESP','NonRegistered'))
    ),
    opened_at      TEXT CHECK (opened_at IS NULL OR strftime('%Y-%m-%dT%H:%M:%fZ', opened_at) IS NOT NULL),
    closed_at      TEXT CHECK (closed_at IS NULL OR strftime('%Y-%m-%dT%H:%M:%fZ', closed_at) IS NOT NULL)
);

INSERT INTO accounts_new
    (id, name, institution, kind, currency, multi_currency,
     registration, opened_at, closed_at)
SELECT
    id,
    name,
    institution,
    CASE kind WHEN 'Brokerage' THEN 'Investment' ELSE kind END AS kind,
    currency,
    multi_currency,
    CASE
        WHEN kind = 'CreditCard' THEN NULL
        ELSE 'NonRegistered'
    END AS registration,
    opened_at,
    closed_at
FROM accounts;

DROP TABLE accounts;
ALTER TABLE accounts_new RENAME TO accounts;

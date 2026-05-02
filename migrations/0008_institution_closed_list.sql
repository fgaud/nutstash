-- Constrain `accounts.institution` to the closed list the app knows how to
-- import from. The app's `Institution` enum is the source of truth;
-- persisting a free-form string let historical rows drift (`Rogers Bank` vs
-- `Rogers`), and there's no UI path to create an account whose institution
-- isn't in the enum. SQLite can't ALTER a CHECK in place, so rebuild.
--
-- Any pre-existing row with an out-of-set institution is normalized in the
-- copy step (the only known legacy form is `Rogers Bank`). The rebuild also
-- backfills `multi_currency` from the institution profile so the two stay
-- consistent even if a caller ever bypassed the app and flipped the flag
-- directly.

CREATE TABLE accounts_new (
    id             INTEGER PRIMARY KEY,
    name           TEXT NOT NULL,
    institution    TEXT NOT NULL CHECK (institution IN ('Rogers','CIBC','Wealthsimple','Wise')),
    kind           TEXT NOT NULL CHECK (kind IN ('Cash','CreditCard','Brokerage')),
    currency       TEXT NOT NULL CHECK (currency IN ('CAD','USD','EUR')),
    multi_currency INTEGER NOT NULL DEFAULT 0 CHECK (multi_currency IN (0, 1)),
    opened_at      TEXT CHECK (opened_at IS NULL OR strftime('%Y-%m-%dT%H:%M:%fZ', opened_at) IS NOT NULL),
    closed_at      TEXT CHECK (closed_at IS NULL OR strftime('%Y-%m-%dT%H:%M:%fZ', closed_at) IS NOT NULL)
);

INSERT INTO accounts_new (id, name, institution, kind, currency, multi_currency, opened_at, closed_at)
SELECT
    id,
    name,
    CASE institution
        WHEN 'Rogers Bank' THEN 'Rogers'
        ELSE institution
    END AS institution,
    kind,
    currency,
    CASE
        WHEN institution = 'Wise' THEN 1
        ELSE 0
    END AS multi_currency,
    opened_at,
    closed_at
FROM accounts;

DROP TABLE accounts;
ALTER TABLE accounts_new RENAME TO accounts;

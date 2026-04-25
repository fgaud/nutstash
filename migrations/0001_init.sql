-- Initial schema for nutstash. Amounts stored as NUMERIC (decimal text).
-- Every monetary value carries an explicit currency on the same row.

CREATE TABLE accounts (
    id          INTEGER PRIMARY KEY,
    name        TEXT NOT NULL,
    institution TEXT NOT NULL,
    kind        TEXT NOT NULL CHECK (kind IN ('checking','savings','credit_card','brokerage','cash')),
    currency    TEXT NOT NULL CHECK (currency IN ('CAD','USD','EUR')),
    opened_at   TEXT,
    closed_at   TEXT
);

CREATE TABLE categories (
    id        INTEGER PRIMARY KEY,
    parent_id INTEGER REFERENCES categories(id) ON DELETE SET NULL,
    name      TEXT NOT NULL,
    kind      TEXT NOT NULL CHECK (kind IN ('income','expense','transfer','investment')),
    UNIQUE (parent_id, name)
);

CREATE TABLE imports (
    id           INTEGER PRIMARY KEY,
    source_kind  TEXT NOT NULL,
    file_path    TEXT,
    imported_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    row_count    INTEGER NOT NULL DEFAULT 0,
    status       TEXT NOT NULL DEFAULT 'pending'
);

CREATE TABLE transactions (
    id                INTEGER PRIMARY KEY,
    account_id        INTEGER NOT NULL REFERENCES accounts(id) ON DELETE RESTRICT,
    posted_at         TEXT NOT NULL,
    amount            NUMERIC NOT NULL,
    currency          TEXT NOT NULL CHECK (length(currency) = 3),
    description_raw   TEXT NOT NULL,
    merchant          TEXT,
    category_id       INTEGER REFERENCES categories(id) ON DELETE SET NULL,
    memo              TEXT,
    import_id         INTEGER REFERENCES imports(id) ON DELETE SET NULL,
    source_row_hash   TEXT,
    created_at        TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
);

CREATE INDEX idx_transactions_account_posted ON transactions(account_id, posted_at);
CREATE INDEX idx_transactions_category       ON transactions(category_id);
CREATE UNIQUE INDEX idx_transactions_dedup   ON transactions(account_id, source_row_hash)
    WHERE source_row_hash IS NOT NULL;

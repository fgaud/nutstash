-- Add `interest_and_dividends` as a distinct category kind so interest
-- received (EQ Bank HISA, chequing interest) and brokerage dividends can be
-- tracked separately from `income` (salary, transfers in). Without this
-- split, `/income` would double-count interest as earned income.
--
-- SQLite can't ALTER a CHECK in place, so rebuild the categories table.
-- We also seed a single "Interest" category at the root: the EQ Bank
-- importer tags every "Interest received" row to it so the new kind has
-- at least one user right away.

CREATE TABLE categories_new (
    id        INTEGER PRIMARY KEY,
    parent_id INTEGER REFERENCES categories_new(id) ON DELETE SET NULL,
    name      TEXT NOT NULL,
    kind      TEXT NOT NULL CHECK (kind IN ('income','expense','transfer','investment','interest_and_dividends')),
    UNIQUE (parent_id, name)
);

INSERT INTO categories_new (id, parent_id, name, kind)
SELECT id, parent_id, name, kind FROM categories;

DROP TABLE categories;
ALTER TABLE categories_new RENAME TO categories;

-- Recreate the FK from transactions.category_id. SQLite ties FK targets to
-- the physical table that existed at INSERT time, so rebuilding `categories`
-- under a different internal rowid would orphan the reference. Copying the
-- id column preserves the linkage, but we rebuild the index too so the
-- catalog stays consistent.
DROP INDEX IF EXISTS idx_transactions_category;
CREATE INDEX idx_transactions_category ON transactions(category_id);

-- Seed the "Interest" root category. The EQ Bank importer resolves it by
-- `kind = 'interest_and_dividends'` (not by name), so the user is free to
-- rename this row through the UI without breaking auto-tagging.
INSERT INTO categories (parent_id, name, kind)
VALUES (NULL, 'Interest', 'interest_and_dividends');

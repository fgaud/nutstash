-- Add `rewards_and_grants` as a distinct category kind so RESP/education
-- grants, account-opening giveaways, and fee refunds surface as a windfall
-- bucket separate from earned income and from investment yield. The
-- Wealthsimple statement importer tags `GRANT`, `GIVEAWAY`, and `REFUND`
-- rows to this kind; `/income` skips it so these don't inflate earned-
-- income totals.
--
-- SQLite can't ALTER a CHECK in place, so we rebuild the categories table
-- the same way migration 0010 did and seed one root category.

CREATE TABLE categories_new (
    id        INTEGER PRIMARY KEY,
    parent_id INTEGER REFERENCES categories_new(id) ON DELETE SET NULL,
    name      TEXT NOT NULL,
    kind      TEXT NOT NULL CHECK (kind IN (
        'income','expense','transfer','investment',
        'interest_and_dividends','rewards_and_grants'
    )),
    UNIQUE (parent_id, name)
);

INSERT INTO categories_new (id, parent_id, name, kind)
SELECT id, parent_id, name, kind FROM categories;

DROP TABLE categories;
ALTER TABLE categories_new RENAME TO categories;

DROP INDEX IF EXISTS idx_transactions_category;
CREATE INDEX idx_transactions_category ON transactions(category_id);

INSERT INTO categories (parent_id, name, kind)
VALUES (NULL, 'Rewards & grants', 'rewards_and_grants');

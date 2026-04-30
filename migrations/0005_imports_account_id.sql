-- Make the "already imported" check per-account: uploading the same CSV
-- to two different accounts is a legitimate workflow (e.g. joint cards
-- split by cardholder) and should not be rejected.
--
-- Three-step dance because SQLite can't add a NOT NULL FK column directly:
--   1. Add nullable account_id
--   2. Backfill from the first linked transaction. Imports with zero rows
--      (or rolled-back/pending ones) have no such link and stay NULL —
--      harmless because the unique index below is partial and NULLs are
--      treated as distinct in SQLite UNIQUE indexes.
--   3. Swap the global (file_sha256) unique index for a (account_id,
--      file_sha256) one
--
-- NOT NULL is enforced in Rust at insert time rather than in the schema
-- — rewriting the table purely to tighten the constraint is not worth
-- the migration surface area.

ALTER TABLE imports
    ADD COLUMN account_id INTEGER REFERENCES accounts(id) ON DELETE CASCADE;

UPDATE imports
   SET account_id = (
       SELECT account_id
         FROM transactions
        WHERE import_id = imports.id
        LIMIT 1
   )
 WHERE account_id IS NULL;

DROP INDEX IF EXISTS idx_imports_file_sha256;

CREATE UNIQUE INDEX idx_imports_account_file_sha256
    ON imports(account_id, file_sha256)
    WHERE file_sha256 IS NOT NULL AND status = 'completed';

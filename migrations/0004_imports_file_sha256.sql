-- Record the SHA-256 of the uploaded file bytes on each import row so
-- re-uploading an identical file can be rejected with a clear message
-- instead of silently inserting zero rows. Nullable for rows created
-- before this migration.

ALTER TABLE imports ADD COLUMN file_sha256 TEXT;

-- Unique across the whole table (not per-account): the same bytes represent
-- the same file no matter which account it was filed under. Restricted to
-- completed rows so a rolled-back or failed import doesn't block a retry.
CREATE UNIQUE INDEX idx_imports_file_sha256
    ON imports(file_sha256)
    WHERE file_sha256 IS NOT NULL AND status = 'completed';

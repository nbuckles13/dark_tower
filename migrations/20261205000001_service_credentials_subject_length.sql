-- A service account subject can be longer than the VARCHAR(255) the column was
-- created with: `system:serviceaccount:` (22) + a namespace (up to 63) + `:` +
-- a service account name (up to 253) is up to 339 characters, and the
-- `subject_is_a_named_service_account` CHECK admits such names. A valid long
-- subject must be refused by that CHECK's rules, never by a length limit that
-- surfaces as a generic database error.
--
-- VARCHAR(n) -> TEXT is a catalog-only change (no table rewrite, the unique
-- index is kept as is). lock_timeout makes a long-held conflicting lock fail
-- the migration loudly instead of queueing every other session behind it.

SET LOCAL lock_timeout = '5s';

ALTER TABLE service_credentials
    ALTER COLUMN subject TYPE TEXT;

-- DOWN migration (manual rollback):
-- SET LOCAL lock_timeout = '5s';
-- ALTER TABLE service_credentials ALTER COLUMN subject TYPE VARCHAR(255);
-- (fails if any stored subject is longer than 255 characters)

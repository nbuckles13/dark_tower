-- A service credential authenticates EITHER with a client secret OR as a
-- Kubernetes service account (ADR-0041 §3), never both.
--
-- `subject` is the service account a deployed service runs as
-- (`system:serviceaccount:<namespace>:<name>`). The service presents its pod's
-- projected service account token to AC as a client assertion; AC has the
-- cluster's TokenReview API validate it and issues a service token to the
-- credential whose `subject` the reviewed token names
-- (crates/ac-service/src/services/token_service.rs). Such a credential has no
-- secret: `client_secret_hash` becomes nullable and is NULL for it. Credentials
-- that are not pods (the bootstrap admin, clients created through the admin
-- API) keep a hash and have no subject.
--
-- The rules are properties of the schema, not of the code that writes rows:
--   - exactly one of (subject, client_secret_hash) is set;
--   - a subject is a service account name, and never a namespace's `default`
--     account (every pod that names no account runs as it, so it identifies
--     nothing);
--   - a subject names at most one credential.
--
-- ADD COLUMN (nullable, no default) and DROP NOT NULL are catalog-only. Every
-- existing row has a hash and no subject, so the CHECKs' validating scan
-- cannot fail. lock_timeout makes a long-held conflicting lock fail the
-- migration loudly instead of queueing every other session behind it (rerun
-- the db-migrate Job).

SET LOCAL lock_timeout = '5s';

ALTER TABLE service_credentials
    ALTER COLUMN client_secret_hash DROP NOT NULL,
    ADD COLUMN subject VARCHAR(255),
    ADD CONSTRAINT secret_xor_subject CHECK (
        (client_secret_hash IS NULL) <> (subject IS NULL)
    ),
    ADD CONSTRAINT subject_is_a_named_service_account CHECK (
        subject IS NULL
        OR (
            subject ~ '^system:serviceaccount:[a-z0-9]([-a-z0-9]*[a-z0-9])?:[a-z0-9]([-a-z0-9.]*[a-z0-9])?$'
            AND subject !~ ':default$'
        )
    );

CREATE UNIQUE INDEX idx_service_credentials_subject
    ON service_credentials (subject)
    WHERE subject IS NOT NULL;

-- DOWN migration (manual rollback):
-- SET LOCAL lock_timeout = '5s';
-- DROP INDEX idx_service_credentials_subject;
-- -- Subject credentials have no hash: delete or re-key them first, or SET NOT
-- -- NULL fails.
-- ALTER TABLE service_credentials
--     DROP CONSTRAINT subject_is_a_named_service_account,
--     DROP CONSTRAINT secret_xor_subject,
--     DROP COLUMN subject,
--     ALTER COLUMN client_secret_hash SET NOT NULL;

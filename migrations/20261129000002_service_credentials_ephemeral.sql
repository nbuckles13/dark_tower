-- Mark a service credential as EPHEMERAL: created for a bounded job (a test
-- run, a deploy-time check) rather than for a deployed service.
--
-- `POST /api/v1/admin/clients` takes an optional `ephemeral` flag and stores it
-- here; `POST /api/v1/admin/clients/revoke-ephemeral` deactivates every active
-- ephemeral credential and nothing else
-- (crates/ac-service/src/services/registration_service.rs,
-- `deactivate_ephemeral_services`). The flag is set at creation and never
-- changed, so a credential a service runs on (default false) can never be
-- swept.
--
-- The bootstrap admin credential ('auth-admin', `ensure_bootstrap_admin`) is
-- never ephemeral: the CHECK makes that a property of the schema, not of the
-- code that happens to create the row.
--
-- ADD COLUMN with a constant DEFAULT is a catalog-only change (no table
-- rewrite), and every existing row reads false, so the CHECK's validating scan
-- cannot fail. lock_timeout makes a long-held conflicting lock fail the
-- migration loudly instead of queueing every other session behind it (rerun
-- the db-migrate Job).

SET LOCAL lock_timeout = '5s';

ALTER TABLE service_credentials
    ADD COLUMN ephemeral BOOLEAN NOT NULL DEFAULT false,
    ADD CONSTRAINT auth_admin_never_ephemeral CHECK (
        NOT (ephemeral AND service_type = 'auth-admin')
    );

-- DOWN migration (manual rollback):
-- SET LOCAL lock_timeout = '5s';
-- ALTER TABLE service_credentials
--     DROP CONSTRAINT auth_admin_never_ephemeral,
--     DROP COLUMN ephemeral;
--
-- Dropping the column forgets which credentials were ephemeral; revoke them
-- first (POST /api/v1/admin/clients/revoke-ephemeral) or they stay active with
-- nothing left to tell them from service credentials. App-only rollback needs
-- no schema change: the previous binary neither reads nor writes the column.

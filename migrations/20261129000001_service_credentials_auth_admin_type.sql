-- Allow a fourth service_credentials.service_type: 'auth-admin'.
--
-- It is the type of the bootstrap admin credential AC creates at startup when
-- AC_BOOTSTRAP_ADMIN_CLIENT_ID / AC_BOOTSTRAP_ADMIN_CLIENT_SECRET are set
-- (crates/ac-service/src/services/registration_service.rs,
-- `ensure_bootstrap_admin`): the one credential holding `admin:services`.
--
-- 'auth-admin' is deliberately NOT a `ServiceType` variant
-- (crates/ac-service/src/models/mod.rs). The admin API parses `service_type`
-- through that enum, so it can neither create a row of this type nor change
-- the scopes of one, and no service accepts it as a caller type.
--
-- The new CHECK is a strict superset of the old one, so no existing row can
-- violate it. service_credentials holds one row per registered service
-- client, so the validating scan under ACCESS EXCLUSIVE is short; lock_timeout
-- makes a long-held conflicting lock fail the migration loudly instead of
-- queueing every other session behind it (rerun the db-migrate Job).

SET LOCAL lock_timeout = '5s';

ALTER TABLE service_credentials
    DROP CONSTRAINT valid_service_type,
    ADD CONSTRAINT valid_service_type CHECK (service_type IN (
        'global-controller',
        'meeting-controller',
        'media-handler',
        'auth-admin'
    ));

-- DOWN migration (manual rollback):
-- SET LOCAL lock_timeout = '5s';
-- ALTER TABLE service_credentials
--     DROP CONSTRAINT valid_service_type,
--     ADD CONSTRAINT valid_service_type CHECK (service_type IN (
--         'global-controller', 'meeting-controller', 'media-handler'
--     ));
--
-- This DOWN FAILS while an 'auth-admin' row exists, and the row cannot be
-- deleted once it has audit events (auth_events.credential_id references it).
-- Schema rollback is therefore a FORWARD FIX. App-only rollback is safe
-- without touching the schema: the previous binary never writes this type.

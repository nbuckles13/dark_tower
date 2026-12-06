# ADR-0041: Internal Transport Encryption — Server-Authenticated TLS on Every Internal Link

**Status**: Accepted (implemented; see Implementation Status)

**Date**: 2026-12-02

**Deciders**: user

**Amends**: ADR-0003 (Component 5: transport is server-authenticated TLS, not mTLS; Component 4:
JWKS is verified against the internal CA rather than a pinned certificate; service tokens are
requested per recipient; deployed services authenticate to AC with their Kubernetes service
account token instead of a client secret), ADR-0012 (§3 Linkerd — superseded),
ADR-0039 (§7: GC's internal MH endpoint allowlists — scheme, CIDR, port — are removed; the
client-facing ones stay).

**Provenance**: written with the user, without `/debate`. It is independent of the ADR-0041
draft on `origin/internal-mtls-debate`; no text or code from that branch is used. An earlier
draft on this branch specified mTLS with SPIRE-issued per-pod identities; the user chose this
simpler design on 2026-12-02 (see Alternatives).

---

## Context

**Every internal link is plaintext today.** From `infra/services/*/config.env` and the
deployments:

| Link | Today |
|---|---|
| MC/MH → GC gRPC (`GC_GRPC_URL`) | `http://gc-service.dark-tower:50051` |
| GC → MC gRPC (registered `grpc_endpoint`) | `http://$(POD_IP):50052` |
| MH → MC gRPC (endpoint from `RegisterMeeting`) | `http://$(POD_IP):50052` |
| MC → MH gRPC (`MH_GRPC_ADVERTISE_ADDRESS`) | `grpc://$(POD_IP):50053` |
| GC/MC/MH → AC (`AC_JWKS_URL`, `AC_ENDPOINT`, `AC_INTERNAL_URL`) | `http://ac-service.dark-tower:8082` |
| AC/GC/db-migrate → Postgres | no TLS |
| MC → Redis | `redis://` |
| services → OTel collector (4317), GC → collector (4318) | `http://` |
| Prometheus → `/metrics`; Grafana → Prometheus/Loki; Promtail → Loki | `http://` |
| Vite proxy / env-tests / `deploy.sh` → AC 8082, GC 8080 | `http://` |

Only the MC/MH WebTransport listeners are TLS.

What that exposes, worst first:

1. **JWKS fetched in clear.** Anything on the path can substitute AC's signing keys and forge
   any service, user or meeting token.
2. **Client secrets and bearers in clear.** The OAuth client secret on every token request, and
   a service bearer on every internal call (MH's on every heartbeat, `docs/TODO.md` S6).
3. **No server authentication.** A caller believes whatever answers at the address it dialled,
   including addresses a peer registered (RegisterMC, `RegisterMeeting`).
4. Postgres, Redis, telemetry and metrics traffic readable and alterable in transit.

Two accepted ADRs promise otherwise and disagree: ADR-0003 Component 5 says in-service mTLS;
ADR-0012 §3 says Linkerd. Neither exists.

**Constraints**: instances are dialled by pod IP; MC/MH may run `hostNetwork`; the design must
extend to several regions, each with its own AC/GC/MC/MH, and to internal QUIC links; Kind uses
the same mechanism as production (ADR-0038); no plaintext listeners and no compatibility modes;
crypto per ADR-0027.

**Scope decision (user, 2026-12-02).** The threat addressed is a network attacker. Client
identity stays where it is today, in the service token. Authenticating *which instance* a peer
is — and binding `handler_id` / `mc_id` to it — is deferred: it is not established that it
needs special handling, and the ownership checks it would harden may themselves be wrong (for
example, any MC may need to end a meeting on any MH after a crash).

## Decision

**Every listener serves TLS. Every client verifies the server's certificate against the
internal CA and checks that it is the expected service. Clients authenticate with the service
tokens they already use, now requested per recipient.** There are no client certificates.

### 1. Certificates

- **Issuer**: cert-manager with an internal CA issuer, the same in Kind and production. The
  difference is where the CA key comes from: created in-cluster at provisioning in Kind, held
  in a KMS or secret manager in production (a declared ADR-0038 overlay delta).
- **One certificate per service class**, not per pod: `ac-service`, `gc-service`,
  `mc-service`, `mh-service`, `postgres`, `redis`, `otel-collector`, `prometheus`, `grafana`,
  `loki`, and the exporters. Its DNS SANs are the service's cluster DNS names. Every pod of a
  class mounts that class's certificate Secret.
- **CA bundle**: published to every namespace as a ConfigMap (trust-manager) and mounted by
  every client. It may hold more than one CA, which is how a CA is rotated and how regions
  trust each other (§6).
- **Keys and lifetime**: ECDSA P-256 (ADR-0027). 90-day certificates renewed 30 days before
  expiry. One value for Kind and production.
- The MC/MH browser-facing WebTransport certificates are separate and unchanged.

### 2. One TLS stack in `crates/common`

- One module builds every rustls server and client config and the tonic, axum/hyper, reqwest
  and quinn wrappers around them. Services do not build TLS configs themselves.
- **Client verification**: standard WebPKI verification against the CA bundle, TLS 1.3 only,
  ring provider. The name verified is the **expected service's DNS name**, not the address
  dialled:
  - For a URL with a service hostname (`GC_GRPC_URL`, `AC_JWKS_URL`), that is the hostname.
  - For a pod-IP endpoint (the registered MC and MH gRPC endpoints), the caller supplies the
    name of the service class it expects, from config. An MC endpoint must present the
    `mc-service` certificate whatever IP it is at.
  - Host-side clients that reach a service through a port-forward (env-tests, `deploy.sh`,
    the Vite proxy) follow the same rule: they dial the forwarded
    address and verify the service's DNS name. No `localhost` SAN is issued and verification
    is never switched off.

  This is what makes pod-IP dialling and `hostNetwork` work, and it means a compromised
  service of one class cannot answer as another.
- **Rotation**: certificate, key and bundle are re-read from their mounted files when they
  change; new handshakes use the new material. A failed reload keeps the old material and is
  counted.
- **Failure is loud**: missing or unreadable certificate files are a startup error.
- **Tests**: a test-only CA mints certificates at runtime, so each service tests plaintext
  refused, unknown CA, wrong service name and expired certificate without a cluster.

### 3. Service tokens

Service tokens and scopes stay as ADR-0003 defines them. Two things change.

**One token per recipient.** This limits what a stolen or replayed token is worth:

- Scopes are already per recipient (`service.write.gc`, `.mc`, `.mh`), and each receiver
  requires its own. But a caller today holds **one** token carrying all its scopes, so MC,
  receiving MH's token, could replay it to GC.
- **A caller now requests a separate token for each service it calls, carrying only that
  recipient's scope**, using the token endpoint's existing `scope` parameter. A token received
  by MC is then useless at any other service class.
- No new claim; each service's token manager holds one token per peer.
- AC enforces it rather than trusting callers: a token that carries a `service.write.*`
  scope carries no other scope. A request that would produce such a bundle — one that omits
  `scope` when the client holds several, or names several — is refused (400), after the
  credential is verified. "No other scope" rather than "no other `service.write.*`" because
  AC is a recipient too: GC's `internal:meeting-token` scope must not ride on the token GC
  hands to an MC.

What stays true: a token is a bearer credential. A compromised service that receives one can
replay it to other instances of its own class until it expires.

**Deployed services hold no client secret.** GC, MC and MH authenticate to AC with their pod's
Kubernetes service account token instead of `client_id` / `client_secret`:

- GC, MC and MH each run as their own ServiceAccount (today they and the datastores run
  as `default`). A client record's subject must be unique and must not be a `default` account;
  AC refuses to store or match otherwise.
- Each pod mounts a projected service account token with audience `ac-service`. The kubelet
  issues it, rotates it (1-hour lifetime) and binds it to the pod; nothing is stored in git, a
  Secret or the database.
- The token request stays the `client_credentials` grant. The service account token is sent as
  the client assertion (RFC 7523's assertion type, `...:jwt-bearer`), in the JSON body AC's token
  endpoint already takes: `clientAssertionType`, `clientAssertion` (camelCase, ADR-0004 "JSON
  bodies").
- AC validates the assertion with the cluster's TokenReview API, which checks signature,
  audience, expiry and that the pod still exists. AC then looks up the service client whose
  record names that service account (`system:serviceaccount:<namespace>:<name>`) and issues
  the same service token as today.
- A service client record carries **either** a service account subject **or** a secret hash,
  never both. GC, MC and MH records carry a subject; their `*_CLIENT_SECRET` Secrets and seeded
  hashes are deleted. A service reads the token file on each refresh and fails startup if it
  is missing.
- A service authenticates to the AC of its own cluster, so AC only ever reviews tokens from its
  own API server. This relies on every cluster that runs GC, MC or MH also running an AC,
  which is the deployment model (each region has its own AC). A cluster without an AC would
  need client records keyed by issuer as well as subject; that is not built.
- AC's NetworkPolicy gains egress to the Kubernetes API server, and AC's ServiceAccount is
  bound to a ClusterRole that allows creating TokenReviews and nothing else.
  **[Corrected 2026-12-06: this said `system:auth-delegator`, which also grants
  SubjectAccessReviews; AC never makes one.]**
- Clients that are not pods keep client secrets: the bootstrap admin and clients created
  through the admin API (env-tests, operators). There is no host-run mode for a service:
  `iterate.sh` was deleted (2026-12-05) rather than taught to borrow cluster credentials.
  Tooling that needs a service's token asks the cluster for one (`kubectl create token`).

The service account token names the pod, but AC does not copy that into the issued token:
instance identity stays deferred. Adding it later is a change to AC alone.

### 4. Listeners and URLs

- **No plaintext listener**: gRPC, HTTP, health and metrics all serve TLS with the service's
  certificate. Kubelet probes use `scheme: HTTPS`.
- **No client certificate is requested anywhere.**
- Every URL-valued config key for an internal link is validated at load: a non-TLS scheme is a
  startup error. Registered gRPC endpoints (RegisterMC, RegisterMH, `mc_grpc_endpoint`) must
  use the TLS scheme and are refused otherwise.
- `/metrics` is encrypted but, as today, not authenticated; NetworkPolicy bounds who can reach
  it.
- **AC and GC's HTTP listeners** serve the internal certificate. Whatever fronts them for
  browsers terminates public TLS and connects on over internal TLS; in Kind that is the Vite
  proxy. env-tests, `deploy.sh` and operator tooling connect directly with the CA bundle,
  using the token flows they use today.

### 5. Third-party components

| Component | Server side | Clients |
|---|---|---|
| Postgres | `ssl=on`, TLS 1.3 only; `pg_hba.conf` (an explicit `hba_file`) has no network line but `hostssl`; password auth unchanged; the key is the mounted Secret file as is | `sslmode=verify-full` with the CA bundle (AC, GC, db-migrate, sqlx-cli) |
| Redis | `port 0`, `tls-port`, TLS 1.3 only, no session caching, no client certificate requested; password unchanged | `rediss://` with the CA bundle (MC) |
| OTel collector | TLS on both OTLP receivers | services and GC's forwarder verify `otel-collector` |
| Prometheus, Grafana, Loki | TLS on their HTTP listeners | each other, Promtail, and scrapes verify the target's service name |
| node-exporter, kube-state-metrics | TLS | Prometheus |

- Most of these re-read certificate files on change. Postgres and Redis do not; each gets a
  small reload sidecar that applies a renewed certificate (`pg_reload_conf`, `CONFIG SET`).
- The db-migrate image's sqlx-cli is rebuilt with a rustls TLS backend; it has none today.
- **[Corrected in implementation, 2026-12-06]** PostgreSQL does not need the key copied. With the
  pod's `fsGroup` the kubelet presents the Secret's key as root-owned and group-readable (0440,
  group `postgres`), and PostgreSQL accepts a root-owned key that is group-readable. The reload
  sidecar therefore only asks the server to reload (`pg_reload_conf()` over the local socket)
  when the certificate file changes.
- **Redis client** (the `redis` crate, like sqlx, builds its own rustls configuration): given
  the CA bundle it trusts that CA and nothing else, with the process's ring provider. It allows
  TLS 1.2 client-side, which the server refuses; it reads the bundle once, when MC starts; and
  its handshakes are not counted in `mc_tls_handshake_failures_total` — a failure to verify
  Redis appears as MC failing to start with a Redis connection error. It also loads the
  system trust store on every connect before discarding it for the given CA, and fails the
  connect if that load errors; MC's image has a readable store and sets no `SSL_CERT_*`.
- **Readiness is checked through the TLS listener** for both PostgreSQL and Redis, verifying
  the certificate against its CA, so a pod whose certificate is missing, broken or expired is
  not Ready even though its process is up.
- **OTLP** (row 11): both collector receivers serve TLS 1.3 only and re-read their certificate
  every five minutes. Each service's exporter is verified, for the host in `OTLP_ENDPOINT`,
  against the internal CA bundle through `common::tls` (tonic stays without a TLS feature);
  with a bundle configured a non-`https://` endpoint is a startup error, and outside test
  builds a bundle is always configured. The exporter starts before anything else in a service,
  so it loads the bundle itself: that load and its handshakes are not counted in the service's
  `*_tls_*` metrics — a collector that does not verify appears as the service failing to start
  with `OTLP collector unreachable`. AC gains `INTERNAL_CA_BUNDLE_PATH` for this. GC's
  browser-telemetry forwarder uses the internal bundle's HTTPS-only client, and a non-empty
  `OTEL_COLLECTOR_ENDPOINT` must be `https://`.
- **The observability stack** (row 11). Prometheus, node-exporter and kube-state-metrics share
  one TLS server file (`web-tls.yml`); they and Loki read the certificate on each handshake.
  Every Prometheus scrape job is `https` with the internal CA bundle and the target's service
  name, including Prometheus's scrape of itself. Promtail and Grafana's two datasources verify
  Loki and Prometheus the same way. Host tooling (env-tests, the browser suite, `layer7.sh`)
  reaches Prometheus, Grafana and Loki as it reaches AC and GC: the forwarded address, verified
  for the service's name.
  - **The kubelet scrape verifies.** It always went through the API server's node proxy; the
    `insecure_skip_verify` it carried was unnecessary and is deleted, so the API server is
    verified against the cluster CA.
  - **The collector's own telemetry** cannot be served over TLS by the collector (its reader
    has no such setting). The reader listens on loopback and a second pipeline re-serves it on
    the same port with the collector's certificate. The stored series are unchanged — names,
    `job` and `instance` — which was measured, not assumed: without
    `translation_strategy: UnderscoreEscapingWithoutSuffixes` the re-export renames counters.
    The collector's client-metrics exporter and health check are TLS too.
  - **Loki's gRPC port** carries only the single Loki process talking to itself: it listens on
    loopback. **Promtail's own server** had no consumer and is off.
  - **Grafana reads its certificate and the CA bundle once, at start** (measured on 10.2.2). A
    liveness probe fails when either file is newer than the process, so the kubelet restarts
    Grafana on a renewal or a CA rotation — a restart of a stateless UI roughly every 60 days.
  - Kubelet probes of these listeners use `scheme: HTTPS`; the kubelet does not verify the
    certificate, as for the services (row 2b).
- **The local socket stays.** It is not a network listener: it is reachable only from inside
  the pod, by `kubectl exec`, the readiness probe and the reload sidecar.
- **What sqlx does not let a caller control** (accepted, recorded): its rustls configuration
  adds the public web roots beside the `sslrootcert` CA and allows TLS 1.2, and it reads the
  CA bundle once, when the pool is built. So the client side alone would accept a
  publicly-issued certificate for the name it dials — no public CA can issue for a
  `.svc.cluster.local` name, and the server refuses anything below TLS 1.3 — and AC and GC
  need a restart to pick up a rotated CA. `common::db::connect_pool` refuses any `sslmode`
  but `verify-full`; there is no development exception.
- A managed datastore in production brings its own certificate; its CA is added to that
  client's bundle by config.

### 6. Regions and QUIC

- **Regions**: a service verifies a peer in another region exactly as it verifies a local one
  — expected service name, CA bundle. The bundle lists every CA it should trust, so whether
  regions share one CA or each has its own is a deploy-time choice. Cross-region token
  validation is ADR-0003's JWKS federation, unchanged, now over TLS.
- **Internal QUIC links** (the MC↔MC and MH↔MH relays of ADR-0023 §5e, when built) use the same
  certificates and verification through the `common` quinn builder, with their own ALPN and a
  service token for the connecting side.

### 7. Guards and observability

- **Plaintext guard** (`dt-guard`): fails on a plaintext scheme or TLS-off setting for any
  internal link in `infra/` and service config (`http://`, `grpc://`, `redis://`, `sslmode`
  below `verify-full`, `insecure: true`, `secure: false`, `rejectUnauthorized`,
  `danger_accept_invalid_certs`, `curl -k` / `--insecure`). It lands early with an explicit list of the links
  still plaintext; each link's commit deletes its entry; the last commit deletes the list
  mechanism. **[Done, 2026-12-06: that list and its support are deleted. A separate list
  remains for matches that are not internal links at all; it has one entry, the browser
  origin GC's CORS allows.]**
- **Metrics** (bounded labels): TLS handshake failures by reason, certificate reload outcomes,
  and the expiry time of the certificate each process has loaded.
- **Alerts**: a loaded certificate within 14 days of expiry (renewal should have happened 16
  days earlier); reload failures; sustained handshake failures; cert-manager unavailable.
  Runbook rows for each.

## Consequences

**Positive**:

- Nothing internal is readable or alterable on the network. JWKS substitution, client-secret
  capture and bearer sniffing — threats 1 and 2 — are closed.
- A caller knows it reached a server of the expected service. An address registered by a peer
  receives a bearer only if it holds that service's certificate, which reduces the RegisterMC
  credential-harvest exposure from "any address" to "a compromised instance of that class".
- A token received by one service class cannot be replayed to another class.
- GC, MC and MH have no long-lived credential to leak or rotate; a copied service account
  token expires within the hour and is refused once its pod is deleted. (A service token
  already issued from it stays valid until its own expiry.)
- Small footprint: one issuer, standard verification, no client certificates, no identity
  infrastructure. Probes, env-tests, `deploy.sh`, operator access and the bootstrap admin flow
  keep working as they do now, over `https`.
- ADR-0003 and ADR-0012 stop contradicting each other and the deployed system.

**Negative**:

- cert-manager and trust-manager become dependencies of every environment. Their outage does
  not break running links (certificates last 90 days) but blocks renewal and new clusters.
- Certificates are per class and long-lived: a key copied from one pod is that service's
  server identity until renewal.
- AC stays on the path of internal calls: a service that cannot refresh its tokens cannot
  call its peers.
- AC gains a dependency on the Kubernetes API server (TokenReview) for service token issuance,
  and a ClusterRole to call it. An API server outage stops token refresh; issued tokens keep
  working until they expire.
- AC has two ways to authenticate a client: service account assertion for deployed services,
  secret for admin and test clients.
- No compatibility mode means each link flips in one commit touching client, server, manifests
  and tests together.

**Not addressed (deferred by decision)**:

- **Instance identity.** The transport says "an MC", "an MH", never which one. `handler_id`,
  `mc_id` and `controller_id` remain self-asserted. The TODO entries on self-asserted handler
  identity and on MH meeting ownership stay open, the latter pending a decision on what the
  ownership rule should be.
- **S6 is half closed**: the MC↔MH channel is encrypted and MH verifies it reached an MC, but
  not the specific MC that owns the meeting.
- **Bearer replay within a service class.**

If these are taken up later, mTLS with per-instance certificates, or copying the pod identity
from the service account token (§3) into the issued token, are both additive to this design.

**Neutral**:

- NetworkPolicies keep their ports. The one addition is AC's egress to the Kubernetes API
  server (§3).
- ADR-0039 §7's internal MH endpoint allowlists (`GC_MH_GRPC_ALLOWED_SCHEMES`, `_CIDRS`,
  `_PORTS`) are deleted. The scheme is no longer a choice (§4: registered internal endpoints
  are TLS-only; the host must still be an IP literal, so a registrant cannot steer MC's dials
  through a resolver, and never a loopback, link-local, unspecified, multicast or broadcast
  address, so a registration cannot point MC at its own node or at the IPv4 cloud metadata
  address. Other routable addresses are bounded by the dialler's egress NetworkPolicy, not here.
  The same rule applies to the gRPC endpoint an MC registers, which GC and MH dial
  (`common::tls::require_peer_endpoint`). There is no setting to relax it: peers are pods, in
  Kind as in production; only in-process tests, whose mock peers are on loopback, allow
  loopback, through a test seam), and the certificate check replaces the address lists as the bound on
  bearer harvest: an MC sends nothing to an address that does not present the `mh-service`
  certificate. What the lists additionally stopped — a compromised MH causing MCs to attempt
  TLS handshakes to arbitrary addresses, which fail and carry no data — is accepted, in
  exchange for not maintaining per-zone pod-subnet config in every region.
- The client-facing `GC_MH_WT_ALLOWED_*` lists stay: a browser verifies a public certificate,
  which proves a host owns its name, not that it is one of our MHs.

## Implementation Status

Each row is one or more self-contained commits; each passes `scripts/layer-all.sh`. Rows are
cut by listener, so a listener and every client of it flip together, along with that
listener's probes and Prometheus scrape config, manifests, tests, runbooks and TODO edits.

| # | Component | Status | Notes |
|---|-----------|--------|-------|
| 1 | cert-manager and trust-manager in Kind; internal CA; per-class certificates and the bundle ConfigMap; env-test: every certificate verifies against the bundle for its own name and no other class's | ✅ Done | `provision.sh:install_cert_manager`, `infra/kind/platform/`, `infra/kubernetes/components/internal-tls`, `crates/env-tests/tests/04_internal_pki.rs`. No consumer yet. There is no production overlay in the tree; its CA issuer and bundle sources are the declared delta when one is added |
| 2a | `common` TLS stack (§2) and test CA | ✅ Done | `crates/common/src/tls/`: the tonic, axum and reqwest wrappers. The quinn wrapper lands with the first internal QUIC link (§6). Emits `TlsEvent`s; `common` records no metrics, so each service's TLS metrics, alerts and dashboard panels (§7) land in the row that puts that service on TLS (3–6) |
| 2b | Plaintext guard with the shrinking list (§7) | ✅ Done | `dt-guard plaintext-links`, `scripts/guards/simple/plaintext-links.yaml`. It sees explicit plaintext settings only; an implicit default (a scrape job or probe with no `scheme`) is caught when its listener flips |
| 3 | AC listener (8082) on TLS: JWKS and token clients in GC/MC/MH; AC probes and scrape; AC TLS metrics, alerts, dashboard and runbook; Vite proxy, Playwright harness, env-tests, `deploy.sh` and `layer7.sh` verify the AC service at its forwarded address; `iterate.sh` host-run loads its service's certificate and the bundle | ✅ Done | Closes threats 1–2 for AC. Host-side rule in one place per language: `infra/kind/scripts/lib/internal-tls.sh`, `crates/env-tests/src/cluster.rs`, `packages/web-app/vite/internalTls.ts`. GC, MC and MH load the CA bundle here but record no TLS metrics yet: each service's TLS metrics land with its own listener (rows 4–6) |
| 4 | GC listeners (HTTP 8080, gRPC 50051) on TLS: MC/MH → GC gRPC clients; GC probes and scrape; GC TLS metrics, alerts, dashboard and runbook; Vite proxy, Playwright harness, env-tests, `deploy.sh` and `layer7.sh` verify the GC service | ✅ Done | GC → MC stays plaintext until row 5. Also here: `INTERNAL_TLS_RELOAD_INTERVAL_SECONDS` is a required config key in all four services (it was a constant) |
| 5 | MC and MH gRPC listeners (50052, 50053) on TLS: GC → MC, MC → MH and MH → MC dials verify the expected service class at a pod IP (`MC_GRPC_TLS_NAME`, `MH_GRPC_TLS_NAME`); registered gRPC endpoints are `https` only; GC's internal MH endpoint allowlists (`GC_MH_GRPC_ALLOWED_*`) deleted and ADR-0039 §7 amended; MC and MH TLS metrics, alerts, dashboards and runbooks; S6 and RegisterMC TODO entries updated | ✅ Done | S6: encryption and class authentication closed; instance identity stays deferred. The env-tests reach MH gRPC with their own verifying connector (`cluster::connect_internal_grpc`) |
| 6 | MC and MH health/metrics listeners (8081, 8083) on TLS with the class certificate; kubelet probes `scheme: HTTPS`; Prometheus scrapes verify the service name at the pod IP; MC and MH runbook commands are the working TLS form | ✅ Done | No env-test or browser test reads these ports directly (they go through Prometheus), so no client code changed. With this row every TCP listener of the four services is TLS |
| 7 | One token per recipient (§3): GC, MC and MH each run one token manager per service they call, requesting that recipient's scope alone; AC refuses to issue a `service.write.*` scope together with any other | ✅ Done | Caller-side scope names live once in `common::jwt` (`SCOPE_CALL_*`); each recipient's required scope is pinned to them by a test |
| 8 | Service account authentication (§3): ServiceAccounts for AC, GC, MC, MH; AC accepts a service account token as a client assertion, validates it by TokenReview, and matches the client record by `subject` (schema: a subject or a secret hash, never both; never `default`; unique); AC's `system:auth-delegator` binding and API-server egress; projected token mounts (audience `ac-service`); GC/MC/MH token managers read the token file; their client secrets, Secrets and seeded hashes deleted | ✅ Done | Decisions made in implementation: no lockout on this path, and a secret guessed at a service-account client is treated as an unknown client (so nobody can lock a service out); a token that does not claim a registered subject is refused without asking the API server; TokenReview unavailable is 503, with `ac_client_assertions_total{outcome}` and an alert; the wire format stays JSON; subject records are still seeded by SQL in Kind (the admin API does not create them) |
| 9 | Postgres: server TLS (1.3 only, explicit `pg_hba.conf` with no plaintext network line); AC, GC and the migration Job on `verify-full` against the CA bundle, enforced in `common::db`; sqlx and the db-migrate image's sqlx-cli with the ring rustls backend; reload sidecar; the CA bundle published before migrations | ✅ Done | The key needed no copy (see §5). Residuals in §5: sqlx's extra public roots and its once-per-pool CA read |
| 10 | Redis: TLS only on the standard port (plaintext port closed, TLS 1.3, no client certificate requested); MC on `rediss://`, verifying against the CA bundle and refusing a `redis://` URL at startup; reload sidecar | ✅ Done | The redis crate, given a root CA, trusts only that CA. Residuals in §5: it allows TLS 1.2 client-side (the server refuses it), reads the CA once at MC start, and its handshakes are not counted in `mc_tls_*`. The local socket stays for probes and the sidecar. MC never reconnects to Redis (pre-existing; filed) |
| 11 | OTLP, Prometheus/Grafana/Loki/Promtail, node-exporter, kube-state-metrics | ✅ Done | Every listener in §5's table is TLS 1.3 only and every client verifies it; the guard's pending list is empty and the kubelet scrape's exception is gone (it verifies the API server). Details and residuals in §5: the collector's own telemetry is re-served over TLS; Loki's gRPC and Promtail's server are not network listeners; Grafana restarts on a renewal |
| 12 | Delete the guard's list mechanism; mark ADR-0003/0012 amendments in place | ✅ Done | `dt-guard plaintext-links` has no "not yet on TLS" list and refuses a file that carries one; what remains is the list of matches that are not internal links (one entry: a browser origin). ADR-0003 (decision, Components 4 and 5) and ADR-0012 §3 carry dated amendment notes |

## Alternatives Considered

- **mTLS with SPIRE-issued per-pod identities, ids derived from the certificate, and a
  certificate-based authorization table replacing service tokens** (this branch's earlier
  draft). It closes instance identity and bearer replay. Not chosen now: it adds SPIRE as a
  critical dependency, client certificates for every datastore and telemetry component, a
  special probe listener, and a new access path for env-tests, operators and tooling, to
  defend against a compromised internal workload rather than a network attacker. It remains
  the upgrade path.
- **Carrying the pod identity from the service account token into the issued service token.**
  Gives instance identity without client certificates. Deferred with the instance-identity
  question; the exchange itself is adopted (§3) to remove client secrets.
- **Validating service account tokens against the cluster's OIDC keys instead of TokenReview.**
  No API server call per request, but it does not notice a deleted pod and needs the issuer's
  keys distributed to AC. TokenReview is one call per token refresh.
- **Keeping client secrets for GC, MC and MH.** Rejected: a long-lived secret in a Kubernetes
  Secret and a hash in the database, for something the platform already attests.
- **Linkerd (ADR-0012 §3).** Rejected: it does not mesh `hostNetwork` pods or UDP/QUIC.
- **Per-pod server certificates** (pod IP or pod UID in the SAN). Not needed to verify the
  service class, and pod IPs are reused and shared under `hostNetwork`.
- **A new `aud` claim for audience restriction.** Not needed: scopes are already per recipient,
  so one token per recipient with one scope achieves it; AC only has to refuse
  multi-recipient tokens.
- **Keeping the dev certificate script (`scripts/generate-dev-certs.sh`) for internal
  certificates.** Rejected: production would need a different mechanism, and it has no renewal.
- **Keeping a plaintext or permissive mode during rollout.** Rejected by the brief; nothing is
  deployed that needs it.

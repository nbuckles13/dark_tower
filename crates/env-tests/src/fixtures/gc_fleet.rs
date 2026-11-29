//! The live GC replica set, GC's deployed config keys, and GC's own answer to
//! "which media handlers can placement select right now": the ONE home for all
//! three, shared by `tests/03_gc_deployment_config.rs` (config wiring, config
//! gauges, availability), `tests/44_gc_mh_registration.rs` (the RegisterMH rule
//! against real slot addresses) and the MH pool fixture (`mh_pool.rs`: a pool
//! waits until the MHs it added are selectable and the ones it removed are not).
//!
//! GC has one Deployment with N replicas and no `instance` label, so pods are
//! found by [`GC_SELECTOR`], and every serving replica is checked on its own.
//! One pod never stands in for all of them.

use std::time::Duration;

use serde_json::Value;

use crate::cluster::ClusterConnection;
use crate::fixtures::auth_client::{AuthClient, OwnedClient};
use crate::fixtures::deployment_config::{cm_value, parse_positive, LivePod};
use crate::fixtures::gc_client::GcClient;
use crate::fixtures::kube::{
    is_terminating, kubectl_get_json, max_termination_grace, pods_json, resolve_generation,
    settled_serving_pods, REDEPLOY_HINT,
};
use crate::fixtures::metrics::{
    agreed_value, format_instance_map, instance_for_pod_ip, PrometheusClient,
};

/// The label every GC pod carries (`infra/services/gc-service/deployment.yaml`).
pub const GC_SELECTOR: &str = "app=gc-service";
/// The GC container name in the pod spec.
pub const GC_CONTAINER: &str = "gc-service";
/// Generator base name. The live name carries a hash suffix (ADR-0038 §2) and
/// is resolved from the pod specs.
pub const GC_CONFIGMAP: &str = "gc-service-config";

/// The RegisterMH endpoint-allowlist keys (story 4 GC-2, R-25; ADR-0039 §7
/// arm 0). All are REQUIRED in GC.
///
/// This is a MIRROR of `gc_service::config::MH_ENDPOINT_ALLOWLIST_KEYS`. The
/// suite links no service crate (ADR-0028), so the list cannot be imported.
/// The hermetic test
/// `tests::allowlist_keys_match_gc_config` reads the reader's source and fails
/// on drift in either direction.
pub const MH_ENDPOINT_ALLOWLIST_KEYS: [&str; 5] = [
    "GC_MH_WT_ALLOWED_HOSTS",
    "GC_MH_WT_ALLOWED_PORTS",
    "GC_MH_GRPC_ALLOWED_SCHEMES",
    "GC_MH_GRPC_ALLOWED_CIDRS",
    "GC_MH_GRPC_ALLOWED_PORTS",
];

/// The REQUIRED MH registry keys (story 4 GC-1 R-24/R-26, plus GC-3's
/// `GC_MH_MAX_EXCLUDE_HANDLER_IDS`, R-23). Each is a positive integer.
///
/// This is a MIRROR of `gc_service::config::MH_REGISTRY_KEYS` (the suite links
/// no service crate, ADR-0028). The hermetic test
/// `tests::registry_keys_match_gc_config` reads the reader's source and fails
/// on drift in either direction.
pub const MH_REGISTRY_KEYS: [&str; 5] = [
    INTERVAL_KEY,
    MULTIPLIER_KEY,
    "GC_MH_REGISTRY_RETENTION_SECONDS",
    INITIAL_HANDLERS_KEY,
    "GC_MH_MAX_EXCLUDE_HANDLER_IDS",
];

/// GC-1's load-report interval key (ms).
pub const INTERVAL_KEY: &str = "GC_MH_LOAD_REPORT_INTERVAL_MS";
/// GC-1's staleness multiplier key: `B = k × I`.
pub const MULTIPLIER_KEY: &str = "GC_MH_STALENESS_MULTIPLIER";
/// GC's per-meeting initial handler count key (story 4 MC-B2 placement).
pub const INITIAL_HANDLERS_KEY: &str = "GC_MH_INITIAL_HANDLERS_PER_MEETING";

/// Margin over the deployed termination grace. After SIGKILL at the end of the
/// grace, the kubelet still has to report the container gone and the API
/// server has to remove the pod object. This is a failure-only ceiling: it is
/// spent only when a pod is genuinely slow to go.
pub const POD_REMOVAL_MARGIN: Duration = Duration::from_secs(15);

/// A settled GC pod set: the live (non-terminating) pod documents, their
/// serving view, and the ONE `gc-service-config` generation they all
/// reference. All three come from ONE listing, so the specs checked, the IPs
/// pinned and the ConfigMap read belong to the same pods.
pub struct GcPods {
    pub items: Vec<Value>,
    pub serving: Vec<LivePod>,
    pub configmap: String,
}

impl GcPods {
    /// The serving pod names, sorted. This is the replica-set identity two
    /// listings are compared by.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.serving.iter().map(|p| p.name.clone()).collect();
        names.sort();
        names
    }
}

/// Wait out a GC rollout's tail, then read the pod set.
///
/// `rollout status` returns while an old ReplicaSet's pod is still inside its
/// termination grace, so the first run after every GC deploy can see a
/// Terminating pod. The wait is bounded by the largest
/// `terminationGracePeriodSeconds` on the live pods (including the Terminating
/// one), read from the API server and never retyped, plus
/// [`POD_REMOVAL_MARGIN`]. Past the bound, a pod still Terminating or not Ready
/// is a loud PRECONDITION (`gc-pods-unserving`); it is never dropped.
///
/// `resolve_generation` then refuses a bare name, zero generations, or more
/// than one. The serving replicas must run ONE config generation.
///
/// # Panics
/// PRECONDITION, as above.
pub async fn live_gc_pods() -> GcPods {
    let first = tokio::task::spawn_blocking(|| pods_json(GC_SELECTOR))
        .await
        .expect("kubectl listing task");
    let grace = max_termination_grace(&first, GC_SELECTOR)
        .unwrap_or_else(|e| panic!("PRECONDITION (gc-pods-unserving): {e}. {REDEPLOY_HINT}."));
    let (doc, serving) =
        settled_serving_pods(GC_SELECTOR, grace + POD_REMOVAL_MARGIN, "gc-pods-unserving").await;
    let items: Vec<Value> = doc
        .get("items")
        .and_then(Value::as_array)
        .expect("partition_serving accepted the document, so it has `items`")
        .iter()
        .filter(|p| !is_terminating(p))
        .cloned()
        .collect();
    assert_eq!(
        items.len(),
        serving.len(),
        "PRECONDITION: the settled GC listing holds a pod that is neither serving nor \
         terminating"
    );
    let configmap = resolve_generation(&doc, GC_SELECTOR, GC_CONFIGMAP)
        .unwrap_or_else(|e| panic!("PRECONDITION: {e}"));
    GcPods {
        items,
        serving,
        configmap,
    }
}

/// A deployed GC-1 value, strictly positive, read from the live generation.
///
/// # Panics
/// The value is absent or not a positive integer.
#[must_use]
pub fn deployed(cm: &Value, key: &str) -> u64 {
    parse_positive(key, &cm_value(cm, GC_CONFIGMAP, key), GC_CONFIGMAP)
        .unwrap_or_else(|e| panic!("{e}"))
}

/// `(B in ms, I in ms, k)` from the live generation: `B = k × I`, the
/// expression `MhRegistryConfig::new` uses. Overflow is a loud failure, not a
/// wrap.
///
/// # Panics
/// A key is invalid, or `k × I` overflows.
#[must_use]
pub fn deployed_bound_and_interval_ms(cm: &Value) -> (u64, u64, u64) {
    let interval_ms = deployed(cm, INTERVAL_KEY);
    let k = deployed(cm, MULTIPLIER_KEY);
    let bound_ms = interval_ms.checked_mul(k).unwrap_or_else(|| {
        panic!("{MULTIPLIER_KEY}={k} × {INTERVAL_KEY}={interval_ms} overflows u64")
    });
    (bound_ms, interval_ms, k)
}

/// Per-replica healthy MH count (summed over `region` WITHIN a replica).
pub const HEALTHY_PER_REPLICA_PROMQL: &str =
    "sum by (instance) (gc_mh_available{state=\"healthy\"})";

/// The staleness bound each running GC publishes (the process value; 03 pins
/// it equal to the live ConfigMap's k x I).
pub const STALENESS_PER_REPLICA_PROMQL: &str =
    "max by (instance) (gc_mh_staleness_threshold_seconds)";

/// GC's health-checker tick: its ONE home is this source constant (the GC
/// image is built from this tree; deploy.sh reads the same line). Read by
/// `tests/33_alert_rules_loaded.rs` for an alert-window derivation.
pub const GC_HEALTH_TICK_SRC: &str = "crates/gc-service/src/tasks/generic_health_checker.rs";

/// PURE: `DEFAULT_CHECK_INTERVAL_SECONDS` from the health checker's source.
///
/// # Errors
/// The declaration is absent, or not a positive integer.
pub fn gc_health_tick(source: &str) -> Result<Duration, String> {
    source
        .lines()
        .find_map(|l| {
            l.trim()
                .strip_prefix("pub const DEFAULT_CHECK_INTERVAL_SECONDS: u64 = ")?
                .strip_suffix(';')
        })
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v > 0)
        .map(Duration::from_secs)
        .ok_or_else(|| {
            format!(
                "no `pub const DEFAULT_CHECK_INTERVAL_SECONDS: u64 = <n>;` in {GC_HEALTH_TICK_SRC}"
            )
        })
}

/// The load-report interval each running GC publishes (story 4 GC-1;
/// `GC_MH_LOAD_REPORT_INTERVAL_MS`), per replica.
pub const LOAD_REPORT_INTERVAL_PER_REPLICA_PROMQL: &str =
    "max by (instance) (gc_mh_load_report_interval_seconds)";

/// `promql` (a `max by (instance) (...)` per-replica read) for EVERY serving
/// GC replica in `gc`, as `(pod name, value)`. The ONE per-replica GC reader
/// (config gauges, read as VALUES): [`gc_config_gauge_agreed`] requires
/// agreement.
///
/// # Errors
/// A serving replica publishes no series for `promql` (a scrape/startup fault,
/// never a default), or no replica serves.
pub async fn gc_replica_values(
    prom: &PrometheusClient,
    promql: &str,
    gc: &GcPods,
) -> Result<Vec<(String, f64)>, String> {
    if gc.serving.is_empty() {
        return Err(format!("no serving GC replica to read `{promql}` from"));
    }
    let map = prom.instance_counter_map(promql).await;
    gc.serving
        .iter()
        .map(|p| {
            instance_for_pod_ip(&map, &p.ip)
                .map(|(_, v)| (p.name.clone(), v))
                .ok_or_else(|| {
                    format!(
                        "GC pod {} publishes no `{promql}`; instances {}",
                        p.name,
                        format_instance_map(&map)
                    )
                })
        })
        .collect()
}

/// A GC config gauge every serving replica publishes with the SAME value
/// (`promql` is the per-replica read). For a derivation that must hold on
/// every replica, never the max of a mixed fleet.
///
/// # Errors
/// As [`gc_replica_values`] and [`agreed_value`].
pub async fn gc_config_gauge_agreed(
    prom: &PrometheusClient,
    promql: &str,
    gc: &GcPods,
) -> Result<Duration, String> {
    let values = gc_replica_values(prom, promql, gc).await?;
    let v = agreed_value(promql, &values)?;
    if v <= 0.0 {
        return Err(format!("`{promql}` is not positive ({v})"));
    }
    Ok(Duration::from_secs_f64(v))
}

// ---------------------------------------------------------------------------
// GC's selectable media handlers (`GET /api/v1/media-handlers/selectable`,
// `GcClient::selectable_media_handlers`).
//
// GC evaluates its placement predicate at request time against the shared
// registry, so ONE answer from any replica is authoritative: no per-replica
// loop, no Prometheus, no recompute tick. Every wait below is scoped to
// addresses the CALLER owns (operator ruling): concurrent tests add and remove
// their own MHs, so a fleet-wide condition ("as many selectable as serving",
// "every listed address is a serving slot") is never asked.
// ---------------------------------------------------------------------------

/// Reason token: an MH the caller removed is still in GC's selectable list.
pub const REMOVED_MH_STILL_SELECTABLE: &str = "removed-mh-still-selectable";
/// Reason token: an MH the caller added never appeared in GC's selectable list.
pub const OWNED_MH_NOT_SELECTABLE: &str = "owned-mh-not-selectable";

/// The service type of the fleet-reader client: one whose default scopes
/// include [`FLEET_READER_SCOPE`].
const FLEET_READER_SERVICE_TYPE: &str = "media-handler";
/// The ONE scope of the fleet-reader client: the scope GC's handler requires
/// (`gc-service/src/handlers/media_handlers.rs` `SELECTABLE_SCOPE`, whose home
/// is [`GC_REQUIRED_SCOPE_SRC`]). A MIRROR (the suite links no service crate,
/// ADR-0028); `tests::fleet_reader_scope_matches_gc` fails on drift.
pub const FLEET_READER_SCOPE: &str = "service.write.gc";
/// The source file of GC's `REQUIRED_SCOPE`.
pub const GC_REQUIRED_SCOPE_SRC: &str = "crates/gc-service/src/grpc/auth_layer.rs";

const SELECTABLE_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// The ONE process-wide service client the selectable-list reads use, created
/// on first use through AC's admin API (`AuthClient::create_owned_client`).
///
/// DELIBERATELY CACHED, unlike a test's own `OwnedClient`: the pool fixture
/// reads the list before and after every leg, and the client is used only with
/// its own correct secret (never for a deliberate bad login), so sharing it
/// inside one process cannot couple tests through AC's per-credential lockout.
/// It is never handed to a test. A fresh TOKEN is issued per wait, so no wait
/// can outlive its credential.
static FLEET_READER: tokio::sync::OnceCell<OwnedClient> = tokio::sync::OnceCell::const_new();

/// A task that did not complete, as text: the panic's own message when it
/// panicked (never just "task panicked"), so a fault collected as an `Err`
/// still says what went wrong.
#[must_use]
pub fn task_failure(e: tokio::task::JoinError) -> String {
    if !e.is_panic() {
        return e.to_string();
    }
    let payload = e.into_panic();
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_string()))
        .unwrap_or_else(|| "task panicked with a non-text payload".to_string())
}

/// A fresh token for the cached [`FLEET_READER`] client.
///
/// # Panics
/// As `create_owned_client` (PRECONDITION on the bootstrap admin variables).
/// [`SelectableView::open`] runs this in its own task and returns the panic
/// as an `Err`.
async fn fleet_reader_token(auth: &AuthClient) -> Result<String, String> {
    let client = FLEET_READER
        .get_or_init(|| auth.create_owned_client(FLEET_READER_SERVICE_TYPE, &[FLEET_READER_SCOPE]))
        .await;
    auth.issue_token(client.token_request())
        .await
        .map(|t| t.access_token)
        .map_err(|e| format!("AC did not issue the fleet-reader token ({FLEET_READER_SCOPE}): {e}"))
}

/// GC's view of what placement can select, read for one wait: the clients and
/// ONE token (issued at [`SelectableView::open`]).
pub struct SelectableView {
    gc: GcClient,
    token: String,
}

impl SelectableView {
    /// Issue the fleet-reader token against `cluster`'s AC.
    ///
    /// # Errors
    /// AC refused the token, or the fleet-reader client could not be created
    /// (a missing or refused bootstrap admin credential): every fault is an
    /// `Err`, never a panic, so a settle step inside a leg scaffold cannot
    /// replace the leg's own failure.
    pub async fn open(cluster: &ClusterConnection) -> Result<Self, String> {
        let ac_base_url = cluster.ac_base_url.clone();
        let token =
            tokio::spawn(async move { fleet_reader_token(&AuthClient::new(ac_base_url)).await })
                .await
                .map_err(task_failure)??;
        Ok(Self {
            gc: GcClient::new(&cluster.gc_base_url),
            token,
        })
    }

    /// The `webtransportEndpoint` of EVERY handler placement could select
    /// right now. It equals the slot `address` `mh.sh list` reports
    /// (`mh_pool::SlotEntry::address`).
    ///
    /// # Errors
    /// GC's answer was not a 200 with the expected body (never an empty list).
    pub async fn addresses(&self) -> Result<Vec<String>, String> {
        self.gc
            .selectable_media_handlers(&self.token)
            .await
            .map(|handlers| {
                handlers
                    .into_iter()
                    .map(|h| h.webtransport_endpoint)
                    .collect()
            })
            .map_err(|e| format!("GET /api/v1/media-handlers/selectable: {e}"))
    }
}

/// PURE: the members of `mine` that ARE in `listed` (exact match, in `mine`'s
/// order). For the removed-MH wait: what is still selectable.
#[must_use]
pub fn listed_of(mine: &[String], listed: &[String]) -> Vec<String> {
    mine.iter()
        .filter(|a| listed.contains(a))
        .cloned()
        .collect()
}

/// PURE: the members of `mine` that are NOT in `listed`. For the owned-MH
/// wait: what is not selectable yet.
#[must_use]
pub fn unlisted_of(mine: &[String], listed: &[String]) -> Vec<String> {
    mine.iter()
        .filter(|a| !listed.contains(a))
        .cloned()
        .collect()
}

/// GC's staleness bound `B = k × I`, from the ConfigMap generation the serving
/// GC replicas run ([`deployed_bound_and_interval_ms`]). The FAILURE-ONLY
/// ceiling of every selectable-list wait, and of
/// `mh_pool::MhPool::assert_baseline`:
///
/// - a removed MH whose DRAINING report never landed stays selectable until
///   its last heartbeat is older than B, and no longer: the list is the
///   placement predicate evaluated at request time, so no health-checker tick
///   and no scrape sits between that moment and the read;
/// - an added MH that has not become selectable within B of registering has
///   not reported inside the staleness bound, so it never will be.
///
/// # Panics
/// PRECONDITION: the GC pod set or its ConfigMap is unreadable, or a key is
/// invalid.
pub async fn staleness_bound() -> Duration {
    let gc = live_gc_pods().await;
    let cm = tokio::task::spawn_blocking(move || {
        kubectl_get_json(&["configmap", &gc.configmap, "-n", crate::NAMESPACE])
            .unwrap_or_else(|e| panic!("PRECONDITION (gc-staleness-bound): {e}"))
    })
    .await
    .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()));
    let (bound_ms, _, _) = deployed_bound_and_interval_ms(&cm);
    Duration::from_millis(bound_ms)
}

/// [`staleness_bound`] with every fault as an `Err` (the selectable-list
/// waits run inside leg scaffolds, where a panic would replace the leg's own
/// failure).
///
/// # Errors
/// The PRECONDITION text [`staleness_bound`] would have panicked with.
pub async fn try_staleness_bound() -> Result<Duration, String> {
    tokio::spawn(staleness_bound()).await.map_err(task_failure)
}

/// THE selectable-list poll: read `mine` and the list, until `pending` (the
/// addresses that still fail the caller's condition) is empty. One read is
/// always taken AFTER the deadline, so the whole `budget` is really waited.
///
/// # Errors
/// The addresses still pending at the deadline, with everything GC listed.
async fn poll_selectable<M, Fut>(
    view: &SelectableView,
    budget: Duration,
    mut mine: M,
    pending: fn(&[String], &[String]) -> Vec<String>,
) -> Result<(), (Vec<String>, Vec<String>)>
where
    M: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Vec<String>, String>>,
{
    let deadline = std::time::Instant::now() + budget;
    loop {
        let past_deadline = std::time::Instant::now() > deadline;
        // A failed read (of the caller's own addresses, or of GC's list) is
        // retried inside the budget and reported at its end: it is never
        // "nothing owned" and never "nothing listed".
        let (left, listed) = match mine().await {
            Err(e) => (vec![format!("<own addresses unreadable: {e}>")], Vec::new()),
            Ok(mine_now) if mine_now.is_empty() => return Ok(()),
            Ok(mine_now) => match view.addresses().await {
                Ok(listed) => (pending(&mine_now, &listed), listed),
                Err(e) => (mine_now, vec![format!("<read failed: {e}>")]),
            },
        };
        if left.is_empty() {
            return Ok(());
        }
        if past_deadline {
            return Err((left, listed));
        }
        tokio::time::sleep(SELECTABLE_POLL_INTERVAL).await;
    }
}

/// After a pool ADDED MHs: wait until every address in `owned` is in GC's
/// selectable list, so the next meeting CAN be placed on them. `mh.sh up`
/// returns at Ready (= RegisterMH accepted), but a just-registered MH is not
/// selectable until GC has its first load report.
///
/// Scoped to `owned`: nothing is asked about any other handler in the list.
///
/// # Errors
/// [`OWNED_MH_NOT_SELECTABLE`], naming the missing addresses, what GC listed
/// and the budget ([`staleness_bound`]).
pub async fn wait_owned_mh_selectable(
    cluster: &ClusterConnection,
    owned: &[String],
) -> Result<(), String> {
    if owned.is_empty() {
        return Ok(());
    }
    let fault = |e: String| format!("SETTLE ({OWNED_MH_NOT_SELECTABLE}): {e}");
    let budget = try_staleness_bound().await.map_err(fault)?;
    let view = SelectableView::open(cluster).await.map_err(fault)?;
    poll_selectable(
        &view,
        budget,
        || std::future::ready(Ok(owned.to_vec())),
        unlisted_of,
    )
    .await
    .map_err(|(missing, listed)| {
        format!(
            "SETTLE ({OWNED_MH_NOT_SELECTABLE}): within {budget:?} (GC's staleness bound B = \
             {MULTIPLIER_KEY} x {INTERVAL_KEY}) GC's selectable list never held this pool's own \
             MH address(es) {missing:?}; GC listed {listed:?}. `mh.sh up` returned (RegisterMH \
             accepted), so the MH registered but placement cannot select it: check that it sends \
             load reports and reports healthy"
        )
    })
}

/// After a pool REMOVED MHs (owner teardown, a drained baseline MH): wait
/// until none of the addresses it removed is in GC's selectable list, so a
/// later meeting is never handed a dead handler.
///
/// # Why this wait exists
///
/// An MH reports DRAINING to GC on SIGTERM (story 4 MH-3), which excludes its
/// row from selection at once, so this normally returns on the first read. It
/// bounds the case where that report never lands (an MH killed before it
/// could send it): GC's row then stays `healthy` with a fresh heartbeat and
/// placement still selects it until the heartbeat ages past `B = k × I`. The
/// window is the ADR-0039 design, not a bug, but a test that removes an MH
/// must not leak it to the next suite.
///
/// # Scope
///
/// `removed` is asked at EVERY poll for the addresses the caller removed and
/// that are STILL nobody's (a slot address is reused by whoever brings the
/// next MH up in that slot, and that MH is rightly selectable). Nothing is
/// asked about any other handler in the list.
///
/// # Errors
/// [`REMOVED_MH_STILL_SELECTABLE`], naming the addresses still listed, what
/// GC listed and the budget ([`staleness_bound`]). EVERY fault of the wait
/// itself (the budget read, the fleet-reader credential, `removed` failing
/// until the deadline) is returned under the same token, never panicked.
pub async fn wait_removed_mh_unselectable<M, Fut>(
    cluster: &ClusterConnection,
    mut removed: M,
) -> Result<(), String>
where
    M: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Vec<String>, String>>,
{
    // Nothing removed: nothing to ask GC, and no credential needed. A FAILED
    // first read is not "nothing": the poll below retries it.
    if removed().await.is_ok_and(|r| r.is_empty()) {
        return Ok(());
    }
    let fault = |e: String| format!("SETTLE ({REMOVED_MH_STILL_SELECTABLE}): {e}");
    let budget = try_staleness_bound().await.map_err(fault)?;
    let view = SelectableView::open(cluster).await.map_err(fault)?;
    poll_selectable(&view, budget, removed, listed_of)
        .await
        .map_err(|(still, listed)| {
            format!(
                "SETTLE ({REMOVED_MH_STILL_SELECTABLE}): within {budget:?} (GC's staleness bound \
                 B = {MULTIPLIER_KEY} x {INTERVAL_KEY}) GC's selectable list still held the \
                 address(es) this pool removed: {still:?}; GC listed {listed:?}. The next meeting \
                 may be placed on a dead handler. A removed MH is unselectable at once when its \
                 DRAINING report lands, and after B when it does not, so this is GC not ageing \
                 the row out: check GC's `last_heartbeat_at` for that handler"
            )
        })
}

/// PURE: the string literals of the `pub const <name>: [&str; N] = [ ... ];`
/// array in `source`, in order.
///
/// # Errors
/// The declaration is absent or unterminated.
pub fn const_str_array(source: &str, name: &str) -> Result<Vec<String>, String> {
    let decl = format!("pub const {name}:");
    let start = source
        .find(&decl)
        .ok_or_else(|| format!("no `{decl}` declaration"))?;
    let body = &source[start..];
    let open = body
        .find('[')
        .and_then(|i| body[i + 1..].find('[').map(|j| i + 1 + j))
        .ok_or_else(|| format!("`{name}` has no array initialiser"))?;
    let close = body[open..]
        .find("];")
        .map(|i| open + i)
        .ok_or_else(|| format!("`{name}`'s array is not terminated by `];`"))?;
    Ok(body[open + 1..close]
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with("//"))
        .map(|s| s.trim_matches('"').to_string())
        .collect())
}

/// PURE: the value of the ONE `const <name>: Duration = Duration::from_secs(<n>);`
/// (optionally `pub`) declaration in `source`. The home a derivation reads a
/// service's source const from when that const has no gauge (env-tests cannot
/// import service crates, ADR-0028).
///
/// # Errors
/// FAIL-CLOSED, as `SOURCE-CONST-MISSING` (distinct from any content verdict):
/// no such declaration, more than one, or any other initialiser form
/// (`from_millis`, an expression, a non-integer) — never a default and never a
/// unit guess.
pub fn const_duration_secs(source: &str, name: &str) -> Result<Duration, String> {
    let decls: Vec<&str> = source
        .lines()
        .map(str::trim)
        .filter(|l| {
            let l = l.strip_prefix("pub ").unwrap_or(l);
            l.strip_prefix("const ")
                .and_then(|rest| rest.strip_prefix(name))
                .is_some_and(|rest| rest.trim_start().starts_with(':'))
        })
        .collect();
    let [decl] = decls.as_slice() else {
        return Err(format!(
            "SOURCE-CONST-MISSING: expected exactly one `const {name}: Duration` declaration, \
             found {}",
            decls.len()
        ));
    };
    decl.split_once('=')
        .map(|(_, init)| init.trim())
        .and_then(|init| init.strip_prefix("Duration::from_secs("))
        .and_then(|rest| rest.strip_suffix(");"))
        .and_then(|n| n.trim().parse::<u64>().ok())
        .filter(|n| *n > 0)
        .map(Duration::from_secs)
        .ok_or_else(|| {
            format!(
                "SOURCE-CONST-MISSING: `{name}` is not `Duration::from_secs(<positive integer>);` \
                 (found `{decl}`); re-derive the reader rather than guessing a unit"
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn const_duration_secs_reads_one_from_secs_and_fails_closed() {
        let src = "const BACKOFF_BASE: Duration = Duration::from_secs(1);\n\
                   /// docs\n\
                   const BACKOFF_MAX: Duration = Duration::from_secs(30);\n";
        assert_eq!(
            const_duration_secs(src, "BACKOFF_MAX").unwrap(),
            Duration::from_secs(30)
        );
        // `pub` and a prefix-sharing sibling are both handled.
        let src_pub = "pub const ADMISSION_WINDOW_BUCKET: Duration = Duration::from_secs(10);\n\
                       pub const ADMISSION_WINDOW_BUCKETS: usize = 30;\n";
        assert_eq!(
            const_duration_secs(src_pub, "ADMISSION_WINDOW_BUCKET").unwrap(),
            Duration::from_secs(10)
        );
        // Renamed const: absent, never a default.
        let renamed = src.replace("BACKOFF_MAX", "BACKOFF_CAP");
        let e = const_duration_secs(&renamed, "BACKOFF_MAX").unwrap_err();
        assert!(e.starts_with("SOURCE-CONST-MISSING"), "{e}");
        // from_millis must NOT be read as seconds.
        let millis = "const BACKOFF_MAX: Duration = Duration::from_millis(30000);";
        let e = const_duration_secs(millis, "BACKOFF_MAX").unwrap_err();
        assert!(e.starts_with("SOURCE-CONST-MISSING"), "{e}");
        // Two declarations: ambiguous.
        let twice = format!("{src}const BACKOFF_MAX: Duration = Duration::from_secs(31);");
        let e = const_duration_secs(&twice, "BACKOFF_MAX").unwrap_err();
        assert!(e.contains("found 2"), "{e}");
        // Zero is not a bound.
        assert!(const_duration_secs("const X: Duration = Duration::from_secs(0);", "X").is_err());
    }

    /// [`MH_ENDPOINT_ALLOWLIST_KEYS`] == the reader's list in
    /// `crates/gc-service/src/config.rs` (its ONE home), read from the tree.
    #[test]
    fn allowlist_keys_match_gc_config() {
        let path = crate::repo_root().join("crates/gc-service/src/config.rs");
        let text = std::fs::read_to_string(&path).expect("read gc-service config.rs");
        let keys = const_str_array(&text, "MH_ENDPOINT_ALLOWLIST_KEYS")
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        // Vacuity control: an extraction that went wrong (empty, or literals
        // carrying quotes/whitespace) must not compare equal to anything.
        assert_eq!(keys.len(), 5, "extraction produced {keys:?}");
        assert!(
            keys.iter()
                .all(|k| k.starts_with("GC_MH_") && !k.contains(['"', ' '])),
            "malformed extraction: {keys:?}"
        );
        assert_eq!(
            keys, MH_ENDPOINT_ALLOWLIST_KEYS,
            "GC's MH_ENDPOINT_ALLOWLIST_KEYS drifted from this mirror"
        );
    }

    /// [`MH_REGISTRY_KEYS`] == the reader's list in
    /// `crates/gc-service/src/config.rs`, read from the tree; the named
    /// interval/multiplier constants are members of it.
    #[test]
    fn registry_keys_match_gc_config() {
        let path = crate::repo_root().join("crates/gc-service/src/config.rs");
        let text = std::fs::read_to_string(&path).expect("read gc-service config.rs");
        let keys = const_str_array(&text, "MH_REGISTRY_KEYS")
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        assert_eq!(
            keys.len(),
            MH_REGISTRY_KEYS.len(),
            "extraction produced {keys:?}"
        );
        assert!(
            keys.iter()
                .all(|k| k.starts_with("GC_MH_") && !k.contains(['"', ' '])),
            "malformed extraction: {keys:?}"
        );
        assert_eq!(
            keys, MH_REGISTRY_KEYS,
            "GC's MH_REGISTRY_KEYS drifted from this mirror"
        );
        assert!(MH_REGISTRY_KEYS.contains(&INTERVAL_KEY));
        assert!(MH_REGISTRY_KEYS.contains(&MULTIPLIER_KEY));
        assert!(MH_REGISTRY_KEYS.contains(&INITIAL_HANDLERS_KEY));
    }

    /// Adverse input for the drift check: a reader source missing one key (or
    /// carrying an extra one) does NOT compare equal to the mirror.
    #[test]
    fn registry_key_drift_is_detected() {
        let path = crate::repo_root().join("crates/gc-service/src/config.rs");
        let text = std::fs::read_to_string(&path).expect("read gc-service config.rs");
        let missing = text.replacen("    \"GC_MH_MAX_EXCLUDE_HANDLER_IDS\",\n", "", 1);
        assert_ne!(missing, text, "fixture edit must apply");
        let keys = const_str_array(&missing, "MH_REGISTRY_KEYS").unwrap();
        assert_ne!(keys, MH_REGISTRY_KEYS, "a missing key must be detected");
        let extra = text.replacen(
            "    \"GC_MH_MAX_EXCLUDE_HANDLER_IDS\",\n",
            "    \"GC_MH_MAX_EXCLUDE_HANDLER_IDS\",\n    \"GC_MH_NEW_KEY\",\n",
            1,
        );
        let keys = const_str_array(&extra, "MH_REGISTRY_KEYS").unwrap();
        assert_ne!(keys, MH_REGISTRY_KEYS, "an extra key must be detected");
    }

    #[tokio::test]
    async fn task_failure_carries_the_panic_message() {
        let e = tokio::spawn(async { panic!("PRECONDITION (x): {}", 7) })
            .await
            .unwrap_err();
        assert_eq!(task_failure(e), "PRECONDITION (x): 7");
        let e = tokio::spawn(async { panic!("plain") }).await.unwrap_err();
        assert_eq!(task_failure(e), "plain");
    }

    #[test]
    fn listed_and_unlisted_are_scoped_to_the_callers_addresses() {
        let v = |a: &[&str]| a.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        let mine = v(&["https://h:1", "https://h:2"]);
        let listed = v(&["https://h:2", "https://h:9"]);
        assert_eq!(listed_of(&mine, &listed), v(&["https://h:2"]));
        assert_eq!(unlisted_of(&mine, &listed), v(&["https://h:1"]));
        // A handler the caller does not own never enters either verdict: the
        // list may hold any number of other tests' MHs.
        assert!(listed_of(&v(&["https://h:1"]), &listed).is_empty());
        assert!(unlisted_of(&v(&["https://h:2"]), &listed).is_empty());
        // Exact match only: a prefix of a listed address is not it.
        assert!(listed_of(&v(&["https://h:"]), &listed).is_empty());
        // Nothing owned: nothing pending, whatever is listed.
        assert!(listed_of(&[], &listed).is_empty());
        assert!(unlisted_of(&[], &listed).is_empty());
        // An empty list: every owned address is missing, none is listed.
        assert_eq!(unlisted_of(&mine, &[]), mine);
        assert!(listed_of(&mine, &[]).is_empty());
    }

    /// [`FLEET_READER_SCOPE`] == GC's `REQUIRED_SCOPE` (its ONE home), read
    /// from the tree.
    #[test]
    fn fleet_reader_scope_matches_gc() {
        let path = crate::repo_root().join(GC_REQUIRED_SCOPE_SRC);
        let text = std::fs::read_to_string(&path).expect("read GC's auth_layer.rs");
        let scope = text
            .lines()
            .find_map(|l| {
                l.trim()
                    .strip_prefix("pub(crate) const REQUIRED_SCOPE: &str = \"")?
                    .strip_suffix("\";")
            })
            .unwrap_or_else(|| panic!("no REQUIRED_SCOPE declaration in {}", path.display()));
        assert!(!scope.is_empty(), "extraction produced an empty scope");
        assert_eq!(
            scope, FLEET_READER_SCOPE,
            "GC's REQUIRED_SCOPE drifted from this mirror"
        );
    }

    #[test]
    fn gc_health_tick_reads_the_source_constant() {
        let src = std::fs::read_to_string(crate::repo_root().join(GC_HEALTH_TICK_SRC))
            .expect("read the health checker source");
        let tick = gc_health_tick(&src).expect("the live constant parses");
        assert!(tick > Duration::ZERO);
        assert!(gc_health_tick("pub const OTHER: u64 = 5;")
            .unwrap_err()
            .contains("DEFAULT_CHECK_INTERVAL_SECONDS"));
        assert!(gc_health_tick("pub const DEFAULT_CHECK_INTERVAL_SECONDS: u64 = 0;").is_err());
    }

    #[test]
    fn const_str_array_reads_literals_and_refuses_absence() {
        let src = "x\npub const K: [&str; 2] = [\n    \"A_B\",\n    \"C\", // trailing\n];\n";
        assert_eq!(const_str_array(src, "K").unwrap(), vec!["A_B", "C"]);
        assert!(const_str_array(src, "Z")
            .unwrap_err()
            .contains("no `pub const Z:`"));
        assert!(const_str_array("pub const K: [&str; 1] = [\"A\"", "K")
            .unwrap_err()
            .contains("not terminated"));
    }
}

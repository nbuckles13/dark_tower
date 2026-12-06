//! Validating a Kubernetes service account token (ADR-0041 §3).
//!
//! A deployed service authenticates to AC with its pod's projected service
//! account token, sent as a client assertion. AC does not verify that token
//! itself: it asks the cluster that issued it, through the TokenReview API,
//! which checks the signature, the expiry, the audience and that the pod the
//! token is bound to still exists.
//!
//! [`TokenReview`] is the seam: [`KubeTokenReview`] is the cluster, and tests
//! substitute their own.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde::Deserialize;

/// Every service account's user name starts with this.
pub const SERVICE_ACCOUNT_PREFIX: &str = "system:serviceaccount:";

/// What the cluster said about a token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reviewed {
    /// The token is valid for the audience asked about, and this is the user
    /// it authenticates (`system:serviceaccount:<namespace>:<name>`).
    Authenticated { username: String },
    /// The cluster does not vouch for the token: bad signature, expired, the
    /// wrong audience, or bound to a pod that is gone.
    NotAuthenticated,
}

/// The review could not be carried out (the API server is unreachable, refused
/// AC, or answered with something that is not a review). Not a statement about
/// the token. Carries a fixed description only, never response content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("token review unavailable: {0}")]
pub struct ReviewUnavailable(pub &'static str);

/// Asks the cluster whether a service account token is valid for AC's audience.
#[async_trait]
pub trait TokenReview: Send + Sync {
    async fn review(&self, token: &str) -> Result<Reviewed, ReviewUnavailable>;
}

/// The reviewer, behind a limit on how often one source may be refused.
///
/// The token endpoint is reachable by every pod AC admits, a review costs the
/// API server a request, and a refusal writes an audit row — all before the
/// caller has proved anything. So refusals that cost a review are counted per
/// SOURCE (the caller's address together with the service account its token
/// claims), in memory: after `max_failures` within `window`, further
/// assertions from that source are answered 429 without a review or an audit
/// row until the window passes. A deployed service is never locked out by
/// someone else's failures: its pod has its own address.
pub struct AssertionGate {
    reviewer: Arc<dyn TokenReview>,
    max_failures: u32,
    window: Duration,
    failures: std::sync::Mutex<std::collections::HashMap<String, (u32, std::time::Instant)>>,
}

/// Above this many tracked addresses, expired entries are dropped on the next
/// failure.
const GATE_PRUNE_ABOVE: usize = 1024;

impl AssertionGate {
    #[must_use]
    pub fn new(reviewer: Arc<dyn TokenReview>, max_failures: u32, window: Duration) -> Self {
        Self {
            reviewer,
            max_failures,
            window,
            failures: std::sync::Mutex::default(),
        }
    }

    #[must_use]
    pub fn reviewer(&self) -> &dyn TokenReview {
        self.reviewer.as_ref()
    }

    fn lock(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, (u32, std::time::Instant)>>
    {
        self.failures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Take one of `source`'s refusals for the current window BEFORE the
    /// review, or `None` when it has none left. Taken up front, under the
    /// lock, so requests sent in parallel cannot all pass a check that none of
    /// them has yet failed.
    ///
    /// The slot stays taken for the rest of the window UNLESS the returned
    /// [`Reservation`] is released: a review that started is counted as a
    /// refusal by default, including when the caller disconnects before the
    /// answer, so abandoning requests is not a way to avoid being counted.
    /// [`Reservation::release`] gives it back for the two outcomes that are
    /// not the caller's failure: success, and AC being unable to ask the
    /// cluster.
    ///
    /// In-flight requests therefore count against the allowance too. One pod
    /// makes at most two token requests at once (one per recipient), well
    /// inside the allowance; the source address is the pod's own.
    ///
    /// Callers pass a `source` built from a REGISTERED subject, so the map is
    /// bounded by (addresses x registered clients), not by what tokens claim.
    #[must_use]
    pub fn try_reserve(&self, source: &str) -> Option<Reservation<'_>> {
        let mut failures = self.lock();
        if failures.len() > GATE_PRUNE_ABOVE {
            failures.retain(|_, (_, since)| since.elapsed() < self.window);
        }
        let entry = failures
            .entry(source.to_owned())
            .or_insert((0, std::time::Instant::now()));
        if entry.1.elapsed() >= self.window {
            *entry = (0, std::time::Instant::now());
        }
        if entry.0 >= self.max_failures {
            return None;
        }
        entry.0 += 1;
        Some(Reservation {
            gate: self,
            source: source.to_owned(),
            window: entry.1,
        })
    }

    /// Give a slot back. A slot from a window that has since been replaced is
    /// not given back against the new one, and an entry that reaches zero is
    /// removed.
    fn release(&self, source: &str, window: std::time::Instant) {
        let mut failures = self.lock();
        if let Some(entry) = failures.get_mut(source) {
            if entry.1 == window {
                entry.0 = entry.0.saturating_sub(1);
                if entry.0 == 0 {
                    failures.remove(source);
                }
            }
        }
    }
}

/// One of a source's refusals, taken before a review. It stays taken unless
/// [`Self::release`] is called.
#[must_use = "a reservation is a counted refusal unless released"]
pub struct Reservation<'a> {
    gate: &'a AssertionGate,
    source: String,
    window: std::time::Instant,
}

impl Reservation<'_> {
    /// The attempt was not a refusal of the token: give the slot back.
    pub fn release(self) {
        self.gate.release(&self.source, self.window);
    }
}

/// The `sub` a token CLAIMS, read without verifying anything.
///
/// Used only to decide whether a review is worth asking for: a token that does
/// not even claim a registered service account is refused without a call to
/// the API server. Never an identity — that is the review's `username`.
#[must_use]
pub fn claimed_subject(token: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Claims {
        sub: String,
    }
    let mut parts = token.split('.');
    let (Some(_header), Some(payload), Some(_signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
    serde_json::from_slice::<Claims>(&bytes).ok().map(|c| c.sub)
}

/// Whether `subject` can name a service client: a service account, and not a
/// namespace's `default` account (every pod that names no account runs as it).
/// The schema enforces the same on stored records.
#[must_use]
pub fn is_registrable_subject(subject: &str) -> bool {
    subject
        .strip_prefix(SERVICE_ACCOUNT_PREFIX)
        .and_then(|rest| rest.split_once(':'))
        .is_some_and(|(namespace, name)| {
            !namespace.is_empty() && !name.is_empty() && !name.contains(':') && name != "default"
        })
}

/// The cluster's TokenReview API.
pub struct KubeTokenReview {
    http: reqwest::Client,
    url: String,
    /// AC's own service account token, which authenticates the review request.
    /// Re-read on every call: the kubelet rotates it.
    identity_file: String,
    audience: String,
}

/// A review is one small request to the API server.
const REVIEW_TIMEOUT: Duration = Duration::from_secs(5);

impl KubeTokenReview {
    /// `url` is the full TokenReview endpoint; `trust` is the cluster CA the
    /// API server is verified against; `token_path` is AC's own service account
    /// token; `audience` is the audience a client assertion must carry.
    ///
    /// # Errors
    ///
    /// A fixed description when the HTTPS client cannot be built or AC's own
    /// token cannot be read (checked once here so a missing mount stops
    /// startup, not the first token request).
    pub fn new(
        url: String,
        trust: &Arc<common::tls::TrustBundle>,
        token_path: String,
        audience: String,
    ) -> Result<Self, String> {
        common::tls::require_https("AC_TOKEN_REVIEW_URL", &url)?;
        let http = trust
            .http_client_builder(&common::tls::VerifyName::Dialled)
            .map_err(|e| format!("token review client: {e}"))?
            .timeout(REVIEW_TIMEOUT)
            .build()
            .map_err(|e| format!("token review client: {e}"))?;
        // Readable AND non-empty: an empty file would let AC start, report
        // ready and then have every review refused.
        if std::fs::read_to_string(&token_path)
            .map_err(|e| format!("AC's service account token ({token_path}): {e}"))?
            .trim()
            .is_empty()
        {
            return Err(format!(
                "AC's service account token ({token_path}) is empty"
            ));
        }
        Ok(Self {
            http,
            url,
            identity_file: token_path,
            audience,
        })
    }
}

#[derive(Deserialize)]
struct ReviewResponse {
    status: ReviewStatus,
}

#[derive(Deserialize)]
struct ReviewStatus {
    #[serde(default)]
    authenticated: bool,
    #[serde(default)]
    user: ReviewUser,
    #[serde(default)]
    audiences: Vec<String>,
}

#[derive(Deserialize, Default)]
struct ReviewUser {
    #[serde(default)]
    username: String,
}

/// Read a TokenReview response for `audience`.
fn read_review(body: &[u8], audience: &str) -> Result<Reviewed, ReviewUnavailable> {
    let review: ReviewResponse = serde_json::from_slice(body)
        .map_err(|_| ReviewUnavailable("the API server's answer is not a TokenReview"))?;
    let status = review.status;
    // `audiences` is the subset of the audiences asked about that the token is
    // valid for. An API server that ignores `spec.audiences` omits the field;
    // treating that as "valid for ours" would accept any service account
    // token in the cluster, so it is required.
    if status.authenticated
        && status.audiences.iter().any(|a| a == audience)
        && !status.user.username.is_empty()
    {
        Ok(Reviewed::Authenticated {
            username: status.user.username,
        })
    } else {
        Ok(Reviewed::NotAuthenticated)
    }
}

#[async_trait]
impl TokenReview for KubeTokenReview {
    async fn review(&self, token: &str) -> Result<Reviewed, ReviewUnavailable> {
        let own_token = tokio::fs::read_to_string(&self.identity_file)
            .await
            .map_err(|error| {
                tracing::error!(target: "ac.token_review", %error, path = %self.identity_file, "AC's own API server credential file is unreadable");
                ReviewUnavailable("AC's service account token is unreadable")
            })?;
        if own_token.trim().is_empty() {
            tracing::error!(target: "ac.token_review", path = %self.identity_file, "AC's own API server credential file is empty");
            return Err(ReviewUnavailable("AC's service account token is empty"));
        }
        let response = self
            .http
            .post(&self.url)
            .bearer_auth(own_token.trim())
            .json(&serde_json::json!({
                "apiVersion": "authentication.k8s.io/v1",
                "kind": "TokenReview",
                "spec": { "token": token, "audiences": [self.audience] },
            }))
            .send()
            .await
            .map_err(|error| {
                // The cause (DNS, a dropped connection, the CA, a timeout) is
                // what an operator needs; it carries no credential.
                tracing::error!(target: "ac.token_review", %error, "The review request did not reach the API server");
                ReviewUnavailable("the API server could not be reached")
            })?;
        if !response.status().is_success() {
            // 401/403 here are about AC (its token, its RBAC), not the token
            // under review.
            tracing::error!(
                target: "ac.token_review",
                status = response.status().as_u16(),
                "TokenReview request refused by the API server"
            );
            return Err(ReviewUnavailable(
                "the API server refused the review request",
            ));
        }
        let body = response
            .bytes()
            .await
            .map_err(|error| {
                tracing::error!(target: "ac.token_review", %error, "The API server's answer could not be read");
                ReviewUnavailable("the API server's answer could not be read")
            })?;
        read_review(&body, &self.audience)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token_with_payload(payload: &str) -> String {
        format!("e30.{}.c2ln", URL_SAFE_NO_PAD.encode(payload))
    }

    #[test]
    fn claimed_subject_reads_sub_and_nothing_else() {
        let token = token_with_payload(r#"{"sub":"system:serviceaccount:dark-tower:mc-service"}"#);
        assert_eq!(
            claimed_subject(&token).as_deref(),
            Some("system:serviceaccount:dark-tower:mc-service")
        );
        for bad in [
            "",
            "not-a-jwt",
            "a.b",
            "a.b.c.d",
            "e30.!!!.c2ln",
            &token_with_payload("{}"),
            &token_with_payload(r#"{"sub":7}"#),
        ] {
            assert_eq!(claimed_subject(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_gate_limits_a_source_after_its_refusals_and_only_that_source() {
        struct Never;
        #[async_trait]
        impl TokenReview for Never {
            async fn review(&self, _: &str) -> Result<Reviewed, ReviewUnavailable> {
                Ok(Reviewed::NotAuthenticated)
            }
        }
        let gate = AssertionGate::new(Arc::new(Never), 3, Duration::from_secs(60));
        // Three reviews started and never released (refused, or abandoned by
        // the caller mid-review): all three are counted...
        for _ in 0..3 {
            drop(gate.try_reserve("10.0.0.1"));
        }
        // ...so there is no fourth, for that source only.
        assert!(gate.try_reserve("10.0.0.1").is_none());

        // A released slot (success, or AC unable to ask the cluster) comes
        // back, and a source with nothing held leaves nothing behind.
        gate.try_reserve("10.0.0.2").unwrap().release();
        assert!(!gate.lock().contains_key("10.0.0.2"));
        let in_flight: Vec<_> = (0..3).map(|_| gate.try_reserve("10.0.0.3")).collect();
        assert!(
            gate.try_reserve("10.0.0.3").is_none(),
            "in flight count too"
        );
        for slot in in_flight {
            slot.unwrap().release();
        }
        assert!(gate.try_reserve("10.0.0.3").is_some());

        // The window passing clears it, and a slot from the OLD window is not
        // given back against the new one.
        let brief = AssertionGate::new(Arc::new(Never), 1, Duration::from_millis(20));
        let old = brief.try_reserve("10.0.0.1").unwrap();
        assert!(brief.try_reserve("10.0.0.1").is_none());
        std::thread::sleep(Duration::from_millis(40));
        drop(brief.try_reserve("10.0.0.1").unwrap());
        old.release();
        assert!(brief.try_reserve("10.0.0.1").is_none());
    }

    #[test]
    fn only_named_service_accounts_are_registrable() {
        assert!(is_registrable_subject(
            "system:serviceaccount:dark-tower:mc-service"
        ));
        for bad in [
            "system:serviceaccount:dark-tower:default",
            "system:serviceaccount:dark-tower:",
            "system:serviceaccount::mc-service",
            "system:serviceaccount:dark-tower",
            "system:serviceaccount:dark-tower:mc:service",
            "system:node:worker-1",
            "meeting-controller",
            "",
        ] {
            assert!(!is_registrable_subject(bad), "{bad}");
        }
    }

    #[test]
    fn a_review_is_authenticated_only_for_our_audience() {
        let ok = br#"{"status":{"authenticated":true,
            "user":{"username":"system:serviceaccount:dark-tower:mc-service"},
            "audiences":["ac-service"]}}"#;
        assert_eq!(
            read_review(ok, "ac-service"),
            Ok(Reviewed::Authenticated {
                username: "system:serviceaccount:dark-tower:mc-service".to_owned()
            })
        );
        for not in [
            // Valid, but for another audience.
            &br#"{"status":{"authenticated":true,"user":{"username":"system:serviceaccount:a:b"},"audiences":["https://kubernetes.default.svc"]}}"#[..],
            // An API server that did not evaluate audiences at all.
            &br#"{"status":{"authenticated":true,"user":{"username":"system:serviceaccount:a:b"}}}"#[..],
            &br#"{"status":{"authenticated":false,"error":"token expired"}}"#[..],
            &br#"{"status":{"authenticated":true,"audiences":["ac-service"]}}"#[..],
            &br#"{"status":{}}"#[..],
        ] {
            assert_eq!(read_review(not, "ac-service"), Ok(Reviewed::NotAuthenticated));
        }
        assert!(read_review(b"<html>", "ac-service").is_err());
        assert!(read_review(br#"{"kind":"Status"}"#, "ac-service").is_err());
    }
}

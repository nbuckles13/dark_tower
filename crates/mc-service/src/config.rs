//! Meeting Controller configuration.
//!
//! Configuration is loaded from environment variables. All sensitive
//! fields are redacted in Debug output.
//!
//! ## OAuth Configuration (ADR-0010)
//!
//! MC uses OAuth 2.0 client credentials for authenticating to GC via AC.
//! Required environment variables:
//! - `AC_ENDPOINT`: Authentication Controller endpoint (e.g., `https://ac.example.com`)
//! - `AC_CLIENT_ASSERTION_PATH`: this pod's service account token, its credential to AC

use common::secret::SecretString;
use std::collections::HashMap;
use std::env;
use std::fmt;
use std::time::Duration;
use thiserror::Error;

use crate::actors::meeting_timers::{MAX_JOIN_WINDOW, MIN_JOIN_WINDOW};

// No behaviour or topology key has a Rust default (meeting-end-safety P2):
// every one is REQUIRED, set in the base `config.env` and read by a hard ref,
// so a missing key refuses boot instead of running a value nobody configured.

/// Default MC instance ID prefix.
pub const DEFAULT_MC_ID_PREFIX: &str = "mc";

// ============================================================================
// Bounds on the ADR-0036 client-signalling knobs
//
// These are BOUNDS, not defaults. There are deliberately no `DEFAULT_*`
// constants for the five `MC_*` media-signalling keys — they are required, and
// their documented values live in `infra/services/mc-service/config.env`.
// ============================================================================

/// Smallest legal `MC_MEDIA_CONNECT_SETTLE_MS`.
///
/// Below ~100 ms the window is shorter than the gap between one client's
/// parallel handler connects as MH reports them (~100 ms apart in Kind), so it
/// would stop doing its job: a participant would settle on its first handler
/// and every edge involving it would stay there (`media_routing/connectivity.rs`).
pub const MIN_MEDIA_CONNECT_SETTLE_MS: u64 = 100;

/// Largest legal `MC_MEDIA_CONNECT_SETTLE_MS`.
///
/// The window is added to time-to-first-audio for every participant that does
/// NOT reach every handler, so a typo that sets minutes would silently hold
/// partially-connected participants in silence. Ten seconds is far above any
/// healthy connect gap and still a bounded wait.
pub const MAX_MEDIA_CONNECT_SETTLE_MS: u64 = 10_000;

/// Smallest legal `MC_MH_HEARTBEAT_TIMEOUT_MS` (N, ADR-0039 §1).
///
/// The Lead's range is (0, 30000] ms. The interval MC sends MH is derived from
/// N by [`crate::media_routing::HeartbeatTiming::interval`] as
/// `max(1, floor(N/3))`, so it is never 0 (which MH rejects) for any legal N.
/// Small N is legal but expensive: every (meeting, handler) pair sends one
/// heartbeat per interval into its meeting actor (runbook: do not set below
/// ~1500 ms without load testing).
pub const MIN_MH_HEARTBEAT_TIMEOUT_MS: u32 = 1;

/// Largest legal `MC_MH_HEARTBEAT_TIMEOUT_MS` (N). Far below MH's
/// owner-silence release (`MH_MEETING_OWNER_SILENCE_TIMEOUT_SECONDS`,
/// [300, 3600] s), so a live MC always answers long before MH gives up on it.
/// The value has ONE home, [`common::config::MH_HEARTBEAT_TIMEOUT_CEILING_MS`],
/// because MH's bounds rest on it too (const-asserted there).
pub const MAX_MH_HEARTBEAT_TIMEOUT_MS: u32 = common::config::MH_HEARTBEAT_TIMEOUT_CEILING_MS;

/// Smallest legal `MC_MEDIA_DIAL_TOKEN_TTL_SECONDS` (ADR-0039 §5).
///
/// MC re-pushes every participant's handler set at TTL/3, so the floor bounds
/// the per-meeting signing and push rate.
pub const MIN_MEDIA_DIAL_TOKEN_TTL_SECONDS: u32 = 60;

/// Largest legal `MC_MEDIA_DIAL_TOKEN_TTL_SECONDS` (ADR-0039 §5): the dial
/// credential is reusable for its whole lifetime, so this bounds how long a
/// token outlives its holder's departure.
pub const MAX_MEDIA_DIAL_TOKEN_TTL_SECONDS: u32 = 900;

/// Smallest legal `MC_MH_REPLACEMENT_MIN_INTERVAL_MS` (story 4 MC-C).
///
/// The per-meeting minimum interval between `AcquireMediaHandler` attempts,
/// and the backoff ladder's first step. There is no per-MC limiter (user
/// ruling, 2026-10-31), so this floor is what bounds one meeting's GC request
/// rate; below 100 ms a flapping detector could hammer GC.
pub const MIN_MH_REPLACEMENT_MIN_INTERVAL_MS: u32 = 100;

/// Largest legal `MC_MH_REPLACEMENT_MIN_INTERVAL_MS`: above a minute a meeting
/// that lost a handler waits too long for its first replacement.
pub const MAX_MH_REPLACEMENT_MIN_INTERVAL_MS: u32 = 60_000;

/// Largest legal `MC_MH_REPLACEMENT_BACKOFF_MAX_MS` (its floor is the
/// configured minimum interval). Bounds how long an awaiting-handler meeting
/// waits between attempts once GC is down or out of capacity.
pub const MAX_MH_REPLACEMENT_BACKOFF_MAX_MS: u32 = 300_000;

/// Smallest legal `MC_PLANNED_TRANSFER_MARGIN_MS` (story 4 MC-F).
///
/// MC cuts a planned transfer over at the draining heartbeat's
/// `drain_remaining_ms` minus this margin, so the margin must cover the set
/// push, the old handler's worker drain and the `EndMeeting` round trip (MH
/// then releases by `EndMeeting`, not by its own deadline shed). Below 1 s it
/// cannot.
pub const MIN_PLANNED_TRANSFER_MARGIN_MS: u32 = 1_000;

/// Largest legal `MC_PLANNED_TRANSFER_MARGIN_MS`. At or above MH's drain window
/// (grace − MH's 5 s shutdown margin; 30 s in base) every planned transfer
/// degrades to an immediate cutover (`timed_out`); the deployed-config env-test
/// guards the relation, this bound only stops absurd values.
pub const MAX_PLANNED_TRANSFER_MARGIN_MS: u32 = 30_000;

/// Smallest legal `MC_CLIENT_LOSS_DISAGREEMENT_MIN_CLIENTS` (story 4 MC-E):
/// at least one reporting client.
pub const MIN_CLIENT_LOSS_DISAGREEMENT_MIN_CLIENTS: u32 = std::num::NonZeroU32::MIN.get();

/// Largest legal `MC_CLIENT_LOSS_DISAGREEMENT_MIN_CLIENTS`: the
/// `MC_MAX_PARTICIPANTS` scale. Above it no meeting could ever reach the
/// quorum and the counter would be silently dead.
pub const MAX_CLIENT_LOSS_DISAGREEMENT_MIN_CLIENTS: u32 = 1_000;

/// Smallest legal `MC_KEK_ROTATION_DEBOUNCE_SECONDS` (W).
///
/// The floor is set by the CLIENT, not by MC: the client derives its
/// previous-KEK retention as `min(W/2, ceiling)`, and that retention must
/// exceed its own transmit-key re-wrap latency or frames from senders that have
/// not yet re-wrapped are dropped at every rotation. At the client's floor of
/// 10 s (`KEK_RETENTION_FLOOR_MS` in sdk-core), W/2 ≥ 15 s keeps a margin.
/// Security's Gate-1 input (story 2, recorded in `docs/TODO.md`).
pub const MIN_KEK_ROTATION_DEBOUNCE_SECONDS: u32 = 30;

/// Largest legal `MC_KEK_ROTATION_DEBOUNCE_SECONDS` (W).
///
/// W IS the exposure bound on a departed participant (story 2 R-12, plus one
/// transmit-key interval per R-13): the timer here is unclamped, so an
/// unbounded W would let a typo turn "a leaver loses access within a minute"
/// into "within a day". Five minutes. Security's Gate-1 input.
pub const MAX_KEK_ROTATION_DEBOUNCE_SECONDS: u32 = 300;

/// Smallest legal `MC_MAX_AUDIO_RECEIVE_SLOTS`.
///
/// Zero would mean no client can ever hear anyone — a silent total audio
/// outage that reads as a valid configuration. (Video, by contrast, has a
/// floor of 0: that is the R-26 video-off lever.)
///
/// `u8` end to end (config, `ClientMediaConfig`, the gauge and the
/// `JoinResponse` per-kind cap fields): every widening is a total `From`.
pub const MIN_AUDIO_RECEIVE_SLOTS: u8 = 1;

/// Largest legal `MC_MAX_AUDIO_RECEIVE_SLOTS`.
///
/// A cap set to 100000 quietly retires the per-subscriber work bound while
/// still looking like a cap, so the cap's own value is bounded. It also keeps
/// every kept ordinal inside `egress_stream_id`'s 8-bit field.
pub const MAX_AUDIO_RECEIVE_SLOTS: u8 = 64;

/// Smallest legal `MC_MAX_VIDEO_RECEIVE_SLOTS`: 0 is LEGAL and is the R-26
/// video-off lever (every video slot truncated to `UNAVAILABLE`, no camera
/// directed to send, audio untouched).
pub const MIN_VIDEO_RECEIVE_SLOTS: u8 = 0;

/// Largest legal `MC_MAX_VIDEO_RECEIVE_SLOTS`. As [`MAX_AUDIO_RECEIVE_SLOTS`].
pub const MAX_VIDEO_RECEIVE_SLOTS: u8 = 64;

/// Smallest legal `MC_MAX_RECEIVE_CAPABILITY_DECLARATIONS`.
const MIN_RECEIVE_CAPABILITY_DECLARATIONS: u32 = 1;

/// Largest legal `MC_MAX_RECEIVE_CAPABILITY_DECLARATIONS`.
///
/// Same argument as the slot cap: a budget whose own value is unbounded is not
/// a budget.
const MAX_RECEIVE_CAPABILITY_DECLARATIONS: u32 = 4096;

/// Bound an already-fetched REQUIRED env value as a `usize`, on both sides.
///
/// Fail-loud on every arm — non-numeric or out of range stops the process at
/// load. A media-path knob that silently reverts to a library or code default is
/// the failure mode ADR-0036 §11's "derive rather than guard" rule and R-32 both
/// exist to prevent.
///
/// # The presence check is deliberately NOT in here
///
/// The caller constructs `ConfigError::MissingEnvVar` with a spelled-out string
/// literal inline and passes the value in. That is not an oversight:
/// `dt-guard env-config` discovers required variables by regex-matching that
/// constructor and its literal in this file, so moving the presence check behind
/// a helper would blind its per-workload check on every key routed through it
/// while it kept printing STATUS=OK. Same shape, and the same reason, as
/// `mh-service`'s five ADR-0036 §1 transport keys.
///
/// Two ways to break the discovery, both silent, both found by running the
/// guard's own regex over this file rather than by reading it:
/// - **wrapping** the constructor and its literal onto separate lines, since the
///   pattern does not span lines; and
/// - **writing an example of the pattern in a comment**, which registers a
///   phantom required variable that no ConfigMap declares.
///
/// Neither is caught by `cargo check`, and the first is what an automatic
/// reformat does.
/// # Generic over the integer type, so a knob is bounded in its OWN domain
///
/// `T` is inferred from the bound constants at the call site, so a `u32`-valued
/// knob passes `u32` bounds and gets a `u32` back. This is what removes the
/// casts in each direction: routing a `u32` knob through a `usize`-only helper
/// forced `MIN as usize` / `MAX as usize` going in and a `u32::try_from(..)`
/// with an unreachable "does not fit u32" arm coming out — four lossless casts
/// and three error messages an operator could never see. The generic keeps that
/// property with one body and one pair of messages, where two monomorphic
/// siblings were character-for-character identical modulo the type.
fn bounded<T>(name: &str, raw: &str, min: T, max: T) -> Result<T, ConfigError>
where
    T: std::str::FromStr + PartialOrd + std::fmt::Display,
    T::Err: std::fmt::Display,
{
    let parsed = raw.trim().parse::<T>().map_err(|e| {
        ConfigError::InvalidValue(format!(
            "{name} must be an integer in {min}..={max}, got '{raw}': {e}"
        ))
    })?;
    if parsed < min || parsed > max {
        return Err(ConfigError::InvalidValue(format!(
            "{name} must be in {min}..={max}, got {parsed}"
        )));
    }
    Ok(parsed)
}

/// A REQUIRED unit fraction in `(0, 1]`, finite (story 4 MC-E). The range
/// test is the POSITIVE form inside `DisagreementFraction::new`
/// (`is_finite() && > 0 && <= 1`): a negated form (`v <= 0 || v > 1`) lets NaN
/// through. `-0.0` and an underflow to `0.0` (`1e-400`) are refused.
fn parse_unit_fraction(
    name: &str,
    raw: &str,
) -> Result<crate::media_routing::DisagreementFraction, ConfigError> {
    let parsed = raw.trim().parse::<f64>().map_err(|e| {
        ConfigError::InvalidValue(format!(
            "{name} must be a number in (0, 1], got '{raw}': {e}"
        ))
    })?;
    crate::media_routing::DisagreementFraction::new(parsed).ok_or_else(|| {
        ConfigError::InvalidValue(format!("{name} must be finite and in (0, 1], got '{raw}'"))
    })
}

/// Floor for `MC_MAX_MEETINGS` / `MC_MAX_PARTICIPANTS`: a cap of 0 is a silent
/// total outage, so it is not a valid value.
pub const MIN_CAPACITY_CAP: u32 = 1;

/// Meeting Controller configuration.
///
/// Loaded from environment variables. Every behaviour and topology key is
/// REQUIRED (no code defaults); only identity (`MC_ID`) and the telemetry
/// export switch (`OTEL_ENABLED`, `OTLP_ENDPOINT`) have an unset meaning.
/// Sensitive fields are redacted in Debug output.
#[derive(Clone)]
#[allow(dead_code)] // Fields used in Phase 6b+
pub struct Config {
    /// Redis connection URL (for session state).
    /// Protected by `SecretString` to prevent accidental logging.
    pub redis_url: SecretString,

    /// WebTransport server bind address (default: "0.0.0.0:4433").
    pub webtransport_bind_address: String,

    /// gRPC server bind address for GC communication (default: "0.0.0.0:50052").
    pub grpc_bind_address: String,

    /// Health endpoint bind address (default: "0.0.0.0:8081").
    pub health_bind_address: String,

    /// Deployment region identifier (e.g., "us-east-1").
    pub region: String,

    /// URL to Global Controller for registration.
    pub gc_grpc_url: String,

    /// Unique identifier for this MC instance.
    pub mc_id: String,

    /// Maximum concurrent meetings this MC can handle.
    pub max_meetings: u32,

    /// Maximum total participants across all meetings.
    pub max_participants: u32,

    /// Clock skew allowance in seconds (ADR-0023; `MC_CLOCK_SKEW_SECONDS`,
    /// REQUIRED, bounded `0..=common::jwt::MAX_CLOCK_SKEW`).
    pub clock_skew_seconds: u64,

    /// Reconnect grace for a participant whose connection was LOST, in seconds
    /// (ADR-0023; `MC_DISCONNECT_GRACE_PERIOD_SECONDS`, REQUIRED, bounded
    /// `0..=BINDING_TOKEN_TTL`). A deliberate leave never waits on it.
    /// Enforced by every meeting actor via [`Self::meeting_timers`].
    pub disconnect_grace_period_seconds: u64,

    /// How long a meeting no participant has joined is kept before it ends
    /// (`MC_MEETING_JOIN_WINDOW_SECONDS`). REQUIRED, bounded to
    /// `MIN_JOIN_WINDOW..=MAX_JOIN_WINDOW` (the derived value is a ceiling,
    /// never a fallback), fail-loud.
    pub meeting_join_window_seconds: u64,

    /// QUIC max-idle-timeout in seconds for the WebTransport server
    /// (`MC_QUIC_MAX_IDLE_TIMEOUT_SECONDS`, REQUIRED). The ONLY detector of a
    /// crash / network-loss departure; paired with a keep-alive below it so a
    /// quiet healthy connection is never idle-timed-out. Effective value is
    /// `min(this, peer's)`.
    ///
    /// Bounds detection of a crash/network-loss departure. Parsed FAIL-LOUD
    /// (non-numeric or `0` is rejected at load) — an invalid value must not
    /// silently fall back to a library default, which would re-introduce the
    /// unbounded-detection bug. Env var: `MC_QUIC_MAX_IDLE_TIMEOUT_SECONDS`.
    pub quic_max_idle_timeout_seconds: u64,

    /// Master secret for binding token HMAC (base64-encoded).
    /// Rotates on each deployment for defense-in-depth.
    /// Protected by `SecretString` to prevent accidental logging.
    pub binding_token_secret: SecretString,

    /// Authentication Controller endpoint for OAuth token acquisition.
    /// Must use HTTPS in production (enforced by TokenManager::new_secure).
    pub ac_endpoint: String,

    /// Path of this pod's projected Kubernetes service account token (audience
    /// `ac-service`), which it presents to AC as its client assertion
    /// (ADR-0041 §3). REQUIRED. There is no client id or secret: the kubelet
    /// issues and rotates the token, and the file is re-read on every refresh.
    pub ac_client_assertion_path: String,

    /// URL to Auth Controller's JWKS endpoint for meeting token validation.
    /// Required environment variable: `AC_JWKS_URL`.
    pub ac_jwks_url: String,

    /// The internal CA bundle this service verifies internal servers against
    /// (ADR-0041): the mounted `internal-ca-bundle` `ConfigMap`'s `ca-bundle.pem`.
    /// REQUIRED.
    pub internal_ca_bundle_path: String,

    /// The server certificate MC presents on its gRPC and health/metrics
    /// listeners (ADR-0041):
    /// the mounted `mc-service-internal-tls` Secret's `tls.crt`. REQUIRED —
    /// there is no plaintext listener. (Not the WebTransport certificate,
    /// which browsers pin: that is `tls_cert_path`.)
    pub internal_tls_cert_path: String,

    /// Its private key (`tls.key`). REQUIRED.
    pub internal_tls_key_path: String,

    /// The DNS name every MH gRPC endpoint MC dials must present a certificate
    /// for (ADR-0041 §2). MH endpoints are pod IPs handed out by GC; the name
    /// is what makes an endpoint an MH. REQUIRED.
    pub mh_grpc_tls_name: String,

    /// How often the mounted internal TLS files are checked for a renewal
    /// (ADR-0041 §2). REQUIRED.
    pub internal_tls_reload_interval: std::time::Duration,

    /// Path to TLS certificate file (PEM) for WebTransport server.
    /// Required environment variable: `MC_TLS_CERT_PATH`.
    pub tls_cert_path: String,

    /// Path to TLS private key file (PEM) for WebTransport server.
    /// Required environment variable: `MC_TLS_KEY_PATH`.
    pub tls_key_path: String,

    /// Advertised gRPC address for GC registration.
    /// This is the address GC uses to reach this MC pod (e.g., `http://10.244.0.5:50052`).
    /// Required environment variable: `MC_GRPC_ADVERTISE_ADDRESS`.
    pub grpc_advertise_address: String,

    /// Advertised WebTransport address for GC registration.
    /// This is the address GC uses to reach this MC pod (e.g., `https://10.244.0.5:4433`).
    /// Required environment variable: `MC_WEBTRANSPORT_ADVERTISE_ADDRESS`.
    pub webtransport_advertise_address: String,

    /// Whether OpenTelemetry SDK export is enabled (R-55).
    /// Explicit boolean gating (env `OTEL_ENABLED`, default `false`) — NOT
    /// presence-of-endpoint. When `true`, `otel_endpoint` must be non-empty.
    pub otel_enabled: bool,

    /// OTLP-gRPC collector endpoint (R-55, env `OTLP_ENDPOINT`, default `""`).
    /// Consumed by `init_otel` only when `otel_enabled` is `true`.
    pub otel_endpoint: String,

    /// Trace sample rate in `[0.0, 1.0]` (R-55, env `OTEL_SAMPLE_RATE`,
    /// REQUIRED). Parsed here; range validation is `init_otel`'s responsibility.
    pub otel_sample_rate: f64,

    /// Deployment environment resource attribute (R-55, env
    /// `DEPLOYMENT_ENVIRONMENT`, REQUIRED).
    pub environment: String,

    // ========================================================================
    // Client-facing media signalling (ADR-0036 §5, §6)
    //
    // All of them are REQUIRED — `ConfigError::MissingEnvVar`, no Rust default.
    // A Rust-defaulted key wired into `mc-0` and forgotten on `mc-1` passes
    // `dt-guard env-config` green (its `orphan_configmap_key` check fires only
    // when NO workload references a key; per-workload enforcement exists only
    // for keys it discovers from the spelled-out constructor literal), and the two
    // MC instances would then direct DIFFERENT encoder parameters to their
    // respective clients with nothing failing anywhere. Making them required IS
    // the drift guard. Same shape and reasoning as mh-service's five ADR-0036 §1
    // transport keys.
    //
    // The `MissingEnvVar("...")` literals below are deliberately written out at
    // each site rather than extracted into a helper: the guard discovers
    // required vars by matching that literal, so a helper would blind it on all
    // five while it kept printing STATUS=OK.
    //
    // Documented defaults live in `infra/services/mc-service/config.env`,
    // which is the artifact an operator actually reads — deliberately NOT in
    // `DEFAULT_*` constants here, including in test fixtures, since a constant
    // surviving only in a fixture reads as retired while remaining a live second
    // encoding of the value.
    // ========================================================================
    /// Per-kind receive-slot caps (`MC_MAX_AUDIO_RECEIVE_SLOTS`,
    /// `MC_MAX_VIDEO_RECEIVE_SLOTS`), laid out by `MediaKindLabel::index`.
    ///
    /// Story 3 R-1: MC TRUNCATES each kind of a declaration to its cap (the
    /// excess slots are `UNAVAILABLE`), never refuses it. Read once at startup;
    /// live vectors are never re-truncated. Bounded at load: audio
    /// [`MIN_AUDIO_RECEIVE_SLOTS`]`..=`[`MAX_AUDIO_RECEIVE_SLOTS`], video
    /// [`MIN_VIDEO_RECEIVE_SLOTS`]`..=`[`MAX_VIDEO_RECEIVE_SLOTS`] (0 = video off).
    pub receive_slot_caps: [u8; 2],

    /// Connect settle window in milliseconds (`MC_MEDIA_CONNECT_SETTLE_MS`).
    ///
    /// Required, no Rust default, bounded
    /// [`MIN_MEDIA_CONNECT_SETTLE_MS`]`..=`[`MAX_MEDIA_CONNECT_SETTLE_MS`] at load.
    /// Not a debounce: it is what keeps an all-connected meeting co-located on
    /// one handler under staggered connects (`media_routing/connectivity.rs`).
    pub media_connect_settle_ms: u64,

    /// N, the media-handler heartbeat timeout in milliseconds
    /// (`MC_MH_HEARTBEAT_TIMEOUT_MS`, ADR-0039 §1). MC's ONE liveness value:
    /// the send interval MH uses is derived from it and pushed per meeting, so
    /// MH has no cadence config and the two ends cannot drift.
    ///
    /// Required, no Rust default, bounded
    /// [`MIN_MH_HEARTBEAT_TIMEOUT_MS`]`..=`[`MAX_MH_HEARTBEAT_TIMEOUT_MS`] at
    /// load. Projected once through [`Config::mh_heartbeat`].
    pub mh_heartbeat_timeout_ms: u32,

    /// W, the KEK rotation debounce window in seconds
    /// (`MC_KEK_ROTATION_DEBOUNCE_SECONDS`, ADR-0036 §4 Rotation).
    ///
    /// Required, no Rust default, bounded
    /// [`MIN_KEK_ROTATION_DEBOUNCE_SECONDS`]`..=`[`MAX_KEK_ROTATION_DEBOUNCE_SECONDS`]
    /// at load. Every roster removal schedules a rotation debounced to at most
    /// once per W, measured from the oldest un-rotated removal. W is also carried
    /// on the wire (`kek_rotation_debounce_seconds`), and clients derive their
    /// previous-KEK retention from it — so tuning W moves client key hygiene,
    /// not just a server timer. Projected once through [`Config::kek_lifecycle`]
    /// so the timer, the wire field and the published gauge share one value.
    pub kek_rotation_debounce_seconds: u32,

    /// The `media_dial` credential lifetime in seconds
    /// (`MC_MEDIA_DIAL_TOKEN_TTL_SECONDS`, ADR-0039 §5).
    ///
    /// Required, no Rust default (the shipped value lives in the ConfigMap
    /// only), bounded [`MIN_MEDIA_DIAL_TOKEN_TTL_SECONDS`]`..=`
    /// [`MAX_MEDIA_DIAL_TOKEN_TTL_SECONDS`] at load. Projected once through
    /// [`Config::media_dial`] (TTL and the derived TTL/3 refresh interval).
    pub media_dial_token_ttl_seconds: u32,

    /// The per-meeting minimum interval between replacement attempts in
    /// milliseconds (`MC_MH_REPLACEMENT_MIN_INTERVAL_MS`, ADR-0039 §3), also
    /// the backoff ladder's first step.
    ///
    /// Required, no Rust default, bounded
    /// [`MIN_MH_REPLACEMENT_MIN_INTERVAL_MS`]`..=`[`MAX_MH_REPLACEMENT_MIN_INTERVAL_MS`]
    /// at load. Projected once through [`Config::mh_replacement`].
    pub mh_replacement_min_interval_ms: u32,

    /// The replacement backoff cap in milliseconds
    /// (`MC_MH_REPLACEMENT_BACKOFF_MAX_MS`). Required, no Rust default, bounded
    /// `[MC_MH_REPLACEMENT_MIN_INTERVAL_MS, MAX_MH_REPLACEMENT_BACKOFF_MAX_MS]`
    /// at load (a cap below the minimum interval refuses boot).
    pub mh_replacement_backoff_max_ms: u32,

    /// The planned-transfer cutover margin in milliseconds
    /// (`MC_PLANNED_TRANSFER_MARGIN_MS`, ADR-0039 §4; story 4 MC-F): cutover is
    /// at the draining heartbeat's receipt + `drain_remaining_ms` − margin.
    ///
    /// Required, no Rust default, bounded
    /// [`MIN_PLANNED_TRANSFER_MARGIN_MS`]`..=`[`MAX_PLANNED_TRANSFER_MARGIN_MS`]
    /// at load. Projected once through [`Config::planned_transfer`].
    pub planned_transfer_margin_ms: u32,

    /// The client-loss disagreement threshold (story 4 MC-E; ADR-0039 §8):
    /// `MC_CLIENT_LOSS_DISAGREEMENT_FRACTION` (finite, in `(0, 1]`) and
    /// `MC_CLIENT_LOSS_DISAGREEMENT_MIN_CLIENTS`
    /// ([`MIN_CLIENT_LOSS_DISAGREEMENT_MIN_CLIENTS`]`..=`
    /// [`MAX_CLIENT_LOSS_DISAGREEMENT_MIN_CLIENTS`]). Both required, no Rust
    /// default (the ConfigMap ships 0.5 and 3). Observational only: it moves
    /// `mc_media_handler_client_loss_disagreements_total` and nothing else.
    pub client_loss_disagreement: crate::media_routing::DisagreementThreshold,

    /// Maximum ACCEPTED receive-capability declarations per connection
    /// (`MC_MAX_RECEIVE_CAPABILITY_DECLARATIONS`).
    ///
    /// Bounds client-driven O(N) roster reads on the shared meeting actor.
    /// Charged only on acceptance; every rejection is decided without touching
    /// the actor, so a client looping rejects cannot bypass it. Validated
    /// `1..=4096` for the same reason the slot cap is.
    pub max_receive_capability_declarations: u32,

    /// The audio encoding MC directs clients to produce, from the shared
    /// `media-codec-profile` (`MEDIA_AUDIO_CODEC`, `MEDIA_AUDIO_MAX_BITRATE_BPS`,
    /// `MEDIA_AUDIO_FRAME_RATE_HZ`; story 3 R-24 — MH derives its costs from
    /// the same keys).
    ///
    /// A parsed, validated value rather than three loose scalars:
    /// `CODEC_UNSPECIFIED` is rejected at load, which is what makes it
    /// structurally unrepresentable at the send-directive emit site.
    pub audio_encoding: crate::media_signaling::AudioEncoding,

    /// The video encoding MC directs (story 3 R-8): the five `MEDIA_VIDEO_*`
    /// profile keys plus MC's own `MC_VIDEO_MIN_KEYFRAME_INTERVAL_MS`. Every
    /// bound refuses to boot (`directive.rs`).
    pub video_encoding: crate::media_signaling::VideoEncoding,
}

/// Custom Debug implementation that redacts sensitive fields.
impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("redis_url", &"[REDACTED]")
            .field("webtransport_bind_address", &self.webtransport_bind_address)
            .field("grpc_bind_address", &self.grpc_bind_address)
            .field("health_bind_address", &self.health_bind_address)
            .field("region", &self.region)
            .field("gc_grpc_url", &self.gc_grpc_url)
            .field("mc_id", &self.mc_id)
            .field("max_meetings", &self.max_meetings)
            .field("max_participants", &self.max_participants)
            .field("clock_skew_seconds", &self.clock_skew_seconds)
            .field(
                "disconnect_grace_period_seconds",
                &self.disconnect_grace_period_seconds,
            )
            .field(
                "meeting_join_window_seconds",
                &self.meeting_join_window_seconds,
            )
            .field(
                "quic_max_idle_timeout_seconds",
                &self.quic_max_idle_timeout_seconds,
            )
            .field("binding_token_secret", &"[REDACTED]")
            .field("ac_endpoint", &self.ac_endpoint)
            .field("ac_client_assertion_path", &self.ac_client_assertion_path)
            .field("ac_jwks_url", &self.ac_jwks_url)
            .field("internal_ca_bundle_path", &self.internal_ca_bundle_path)
            .field("internal_tls_cert_path", &self.internal_tls_cert_path)
            .field("internal_tls_key_path", &self.internal_tls_key_path)
            .field("mh_grpc_tls_name", &self.mh_grpc_tls_name)
            .field(
                "internal_tls_reload_interval",
                &self.internal_tls_reload_interval,
            )
            .field("tls_cert_path", &self.tls_cert_path)
            .field("tls_key_path", &self.tls_key_path)
            .field("grpc_advertise_address", &self.grpc_advertise_address)
            .field(
                "webtransport_advertise_address",
                &self.webtransport_advertise_address,
            )
            .field("otel_enabled", &self.otel_enabled)
            .field("otel_endpoint", &self.otel_endpoint)
            .field("otel_sample_rate", &self.otel_sample_rate)
            .field("environment", &self.environment)
            .field("receive_slot_caps", &self.receive_slot_caps)
            .field("media_connect_settle_ms", &self.media_connect_settle_ms)
            .field("mh_heartbeat_timeout_ms", &self.mh_heartbeat_timeout_ms)
            .field(
                "kek_rotation_debounce_seconds",
                &self.kek_rotation_debounce_seconds,
            )
            .field(
                "media_dial_token_ttl_seconds",
                &self.media_dial_token_ttl_seconds,
            )
            .field(
                "mh_replacement_min_interval_ms",
                &self.mh_replacement_min_interval_ms,
            )
            .field(
                "mh_replacement_backoff_max_ms",
                &self.mh_replacement_backoff_max_ms,
            )
            .field(
                "planned_transfer_margin_ms",
                &self.planned_transfer_margin_ms,
            )
            .field("client_loss_disagreement", &self.client_loss_disagreement)
            .field(
                "max_receive_capability_declarations",
                &self.max_receive_capability_declarations,
            )
            .field("audio_encoding", &self.audio_encoding)
            .field("video_encoding", &self.video_encoding)
            .finish()
    }
}

#[derive(Debug, Error)]
#[allow(dead_code)] // InvalidValue used in Phase 6b+
pub enum ConfigError {
    #[error("Missing required environment variable: {0}")]
    MissingEnvVar(String),

    #[error("Invalid configuration value: {0}")]
    InvalidValue(String),

    #[error("Plaintext internal URL: {0}")]
    PlaintextInternalUrl(String),

    #[error("Invalid OTel configuration: {0}")]
    InvalidOtelConfig(String),
}

impl Config {
    /// ADR-0041 §4: every URL-valued key for an internal link that is on TLS must
    /// be `https://`. Called by `main` at startup, so a plaintext URL stops the
    /// process instead of being dialled. (Not part of `from_vars`: tests point
    /// these keys at in-process plaintext mock servers.)
    ///
    /// # Errors
    ///
    /// [`ConfigError::PlaintextInternalUrl`] naming the first offending key.
    pub fn require_tls_internal_urls(&self) -> Result<(), ConfigError> {
        for (key, url) in [
            ("AC_ENDPOINT", &self.ac_endpoint),
            ("AC_JWKS_URL", &self.ac_jwks_url),
            ("GC_GRPC_URL", &self.gc_grpc_url),
        ] {
            common::tls::require_https(key, url).map_err(ConfigError::PlaintextInternalUrl)?;
        }
        // Redis is TLS only too (ADR-0041 §5): `rediss://`, never `redis://`.
        // The message names the key and nothing of the URL, which carries the
        // password.
        if !common::secret::ExposeSecret::expose_secret(&self.redis_url).starts_with("rediss://") {
            return Err(ConfigError::PlaintextInternalUrl(
                "REDIS_URL must be a rediss:// URL: internal links are TLS-only (ADR-0041)"
                    .to_string(),
            ));
        }
        // What this service registers for its peers to dial is checked here
        // by the SAME rule they apply on receipt (`https`, a canonical IP
        // literal, an address a peer can be at), so a value they would refuse
        // stops startup instead of leaving a pod that looks alive and never
        // registers.
        common::tls::require_peer_endpoint(
            "MC_GRPC_ADVERTISE_ADDRESS",
            &self.grpc_advertise_address,
            common::tls::LoopbackPeers::Refused,
        )
        .map_err(ConfigError::PlaintextInternalUrl)?;
        Ok(())
    }

    /// Load configuration from environment variables.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_vars(&env::vars().collect())
    }

    /// Load configuration from a `HashMap` (for testing).
    pub fn from_vars(vars: &HashMap<String, String>) -> Result<Self, ConfigError> {
        let redis_url = SecretString::from(
            vars.get("REDIS_URL")
                .ok_or_else(|| ConfigError::MissingEnvVar("REDIS_URL".to_string()))?
                .clone(),
        );

        let binding_token_secret = SecretString::from(
            vars.get("MC_BINDING_TOKEN_SECRET")
                .ok_or_else(|| ConfigError::MissingEnvVar("MC_BINDING_TOKEN_SECRET".to_string()))?
                .clone(),
        );

        let ac_endpoint = vars
            .get("AC_ENDPOINT")
            .ok_or_else(|| ConfigError::MissingEnvVar("AC_ENDPOINT".to_string()))?
            .clone();

        // REQUIRED (ADR-0041 §3): this service authenticates to AC with its
        // pod's service account token, not a client secret.
        let ac_client_assertion_path = vars
            .get("AC_CLIENT_ASSERTION_PATH")
            .ok_or_else(|| ConfigError::MissingEnvVar("AC_CLIENT_ASSERTION_PATH".to_string()))?
            .clone();

        let ac_jwks_url = vars
            .get("AC_JWKS_URL")
            .ok_or_else(|| ConfigError::MissingEnvVar("AC_JWKS_URL".to_string()))?
            .clone();

        // REQUIRED (ADR-0041): no internal client runs without the CA bundle.
        let internal_ca_bundle_path = vars
            .get("INTERNAL_CA_BUNDLE_PATH")
            .ok_or_else(|| ConfigError::MissingEnvVar("INTERNAL_CA_BUNDLE_PATH".to_string()))?
            .clone();

        // REQUIRED (ADR-0041 §4): the gRPC listener serves TLS or the process
        // does not start. The files are read, and must be usable, at startup.
        let internal_tls_cert_path = vars
            .get("INTERNAL_TLS_CERT_PATH")
            .ok_or_else(|| ConfigError::MissingEnvVar("INTERNAL_TLS_CERT_PATH".to_string()))?
            .clone();
        let internal_tls_key_path = vars
            .get("INTERNAL_TLS_KEY_PATH")
            .ok_or_else(|| ConfigError::MissingEnvVar("INTERNAL_TLS_KEY_PATH".to_string()))?
            .clone();

        // REQUIRED (ADR-0041 §2): the service a dialled pod-IP endpoint must
        // prove to be. Never derived from the endpoint itself.
        let mh_grpc_tls_name = vars
            .get("MH_GRPC_TLS_NAME")
            .ok_or_else(|| ConfigError::MissingEnvVar("MH_GRPC_TLS_NAME".to_string()))?
            .clone();

        // REQUIRED (ADR-0041 §2): how often the mounted TLS files are checked
        // for a renewal.
        let internal_tls_reload_interval = common::tls::parse_reload_interval(
            "INTERNAL_TLS_RELOAD_INTERVAL_SECONDS",
            vars.get("INTERNAL_TLS_RELOAD_INTERVAL_SECONDS")
                .ok_or_else(|| {
                    ConfigError::MissingEnvVar("INTERNAL_TLS_RELOAD_INTERVAL_SECONDS".to_string())
                })?,
        )
        .map_err(ConfigError::InvalidValue)?;

        // Basic validation: JWKS URL must use http:// or https://
        if !ac_jwks_url.starts_with("http://") && !ac_jwks_url.starts_with("https://") {
            return Err(ConfigError::InvalidValue(
                "AC_JWKS_URL must start with http:// or https://".to_string(),
            ));
        }

        let tls_cert_path = vars
            .get("MC_TLS_CERT_PATH")
            .ok_or_else(|| ConfigError::MissingEnvVar("MC_TLS_CERT_PATH".to_string()))?
            .clone();

        let tls_key_path = vars
            .get("MC_TLS_KEY_PATH")
            .ok_or_else(|| ConfigError::MissingEnvVar("MC_TLS_KEY_PATH".to_string()))?
            .clone();

        // Validate TLS cert and key files exist at startup (fail-fast)
        if !std::path::Path::new(&tls_cert_path).exists() {
            return Err(ConfigError::InvalidValue(format!(
                "MC_TLS_CERT_PATH file does not exist: {tls_cert_path}"
            )));
        }
        if !std::path::Path::new(&tls_key_path).exists() {
            return Err(ConfigError::InvalidValue(format!(
                "MC_TLS_KEY_PATH file does not exist: {tls_key_path}"
            )));
        }

        let grpc_advertise_address = vars
            .get("MC_GRPC_ADVERTISE_ADDRESS")
            .ok_or_else(|| ConfigError::MissingEnvVar("MC_GRPC_ADVERTISE_ADDRESS".to_string()))?
            .clone();

        let webtransport_advertise_address = vars
            .get("MC_WEBTRANSPORT_ADVERTISE_ADDRESS")
            .ok_or_else(|| {
                ConfigError::MissingEnvVar("MC_WEBTRANSPORT_ADVERTISE_ADDRESS".to_string())
            })?
            .clone();

        // Topology: REQUIRED (meeting-end-safety P2). A code default here
        // ran a pod that started, passed readiness and talked to nothing
        // (`localhost` GC, a wrong region) when a key went missing.
        let webtransport_bind_address = vars
            .get("MC_WEBTRANSPORT_BIND_ADDRESS")
            .ok_or_else(|| ConfigError::MissingEnvVar("MC_WEBTRANSPORT_BIND_ADDRESS".to_string()))?
            .clone();
        let grpc_bind_address = vars
            .get("MC_GRPC_BIND_ADDRESS")
            .ok_or_else(|| ConfigError::MissingEnvVar("MC_GRPC_BIND_ADDRESS".to_string()))?
            .clone();
        let health_bind_address = vars
            .get("MC_HEALTH_BIND_ADDRESS")
            .ok_or_else(|| ConfigError::MissingEnvVar("MC_HEALTH_BIND_ADDRESS".to_string()))?
            .clone();
        let region = vars
            .get("MC_REGION")
            .ok_or_else(|| ConfigError::MissingEnvVar("MC_REGION".to_string()))?
            .clone();
        let gc_grpc_url = vars
            .get("GC_GRPC_URL")
            .ok_or_else(|| ConfigError::MissingEnvVar("GC_GRPC_URL".to_string()))?
            .clone();

        // Capacity limits (R-37): REQUIRED. A missing key, an unparseable value
        // or 0 refuses boot. Before story 4 MC-A both silently fell back to a
        // default on a typo, which masked a mistyped load-shed lever. 0 is
        // rejected because a cap of 0 refuses every meeting / connection — a
        // silent total outage that would read as valid config.
        // `MissingEnvVar(` and the key literal stay on ONE line for
        // `dt-guard env-config`, which builds the required set from them.
        let max_meetings = bounded(
            "MC_MAX_MEETINGS",
            vars.get("MC_MAX_MEETINGS")
                .ok_or_else(|| ConfigError::MissingEnvVar("MC_MAX_MEETINGS".to_string()))?,
            MIN_CAPACITY_CAP,
            u32::MAX,
        )?;
        let max_participants = bounded(
            "MC_MAX_PARTICIPANTS",
            vars.get("MC_MAX_PARTICIPANTS")
                .ok_or_else(|| ConfigError::MissingEnvVar("MC_MAX_PARTICIPANTS".to_string()))?,
            MIN_CAPACITY_CAP,
            u32::MAX,
        )?;

        // ADR-0023 session-binding parameters: REQUIRED (meeting-end-safety
        // P2), bounded, fail-loud. MC_CLOCK_SKEW_SECONDS is also bounded by the
        // shared JWT ceiling (`common::jwt::MAX_CLOCK_SKEW`, as AC enforces),
        // which is what makes `main.rs`'s "bounded to <= MAX_CLOCK_SKEW" cast
        // justifications true.
        //
        // `MC_BINDING_TOKEN_TTL_SECONDS` and `MC_NONCE_GRACE_WINDOW_SECONDS`
        // were REMOVED (2026-11-12 join-window devloop): neither was enforced —
        // the binding TTL is `actors::session::BINDING_TOKEN_TTL`, which also
        // caps the disconnect grace. Both are now unread (see
        // `test_retired_keys_are_not_read`).
        let clock_skew_seconds = bounded(
            "MC_CLOCK_SKEW_SECONDS",
            vars.get("MC_CLOCK_SKEW_SECONDS")
                .ok_or_else(|| ConfigError::MissingEnvVar("MC_CLOCK_SKEW_SECONDS".to_string()))?,
            0,
            common::jwt::MAX_CLOCK_SKEW.as_secs(),
        )?;
        // Ceiling = the binding-token TTL (security S-1): a longer grace cannot
        // serve any reconnect (the binding token has expired), it only keeps a
        // departed participant on the roster — deferring the leave KEK
        // rotation and keeping the meeting alive. Floor 0 fails closed
        // (immediate removal). The grace covers network LOSS only: a deliberate
        // leave (`LeaveRequest`) removes at once.
        let disconnect_grace_period_seconds = bounded(
            "MC_DISCONNECT_GRACE_PERIOD_SECONDS",
            vars.get("MC_DISCONNECT_GRACE_PERIOD_SECONDS")
                .ok_or_else(|| {
                    ConfigError::MissingEnvVar("MC_DISCONNECT_GRACE_PERIOD_SECONDS".to_string())
                })?,
            0,
            crate::actors::session::BINDING_TOKEN_TTL.as_secs(),
        )?;
        // The join window: REQUIRED, bounded on BOTH sides. The floor
        // (`MIN_JOIN_WINDOW`, shared with GC as
        // `common::meeting_lifecycle::MIN_MEETING_JOIN_WINDOW`) refuses a
        // degenerate 0 / sub-tick window and is what GC's accept->commit budget
        // sits under; the ceiling (`MAX_JOIN_WINDOW`, derived) keeps the
        // never-joined leak from being configured back in. The derived value
        // is a ceiling only, never a value MC runs. See `actors::meeting_timers`.
        let meeting_join_window_seconds = bounded(
            "MC_MEETING_JOIN_WINDOW_SECONDS",
            vars.get("MC_MEETING_JOIN_WINDOW_SECONDS").ok_or_else(|| {
                ConfigError::MissingEnvVar("MC_MEETING_JOIN_WINDOW_SECONDS".to_string())
            })?,
            MIN_JOIN_WINDOW.as_secs(),
            MAX_JOIN_WINDOW.as_secs(),
        )?;

        // QUIC max-idle-timeout: FAIL-LOUD parse (mirrors the OTEL_SAMPLE_RATE
        // pattern; every numeric MC key is fail-loud since story 4 MC-A). A
        // non-numeric value, or `0` (which maps to an
        // infinite idle timeout — the wtransport docs warn this can hang
        // futures, and it re-introduces the unbounded crash-detection bug),
        // must crash the process at load rather than silently reverting to a
        // library default.
        let quic_max_idle_timeout_seconds = {
            let value_str = vars
                .get("MC_QUIC_MAX_IDLE_TIMEOUT_SECONDS")
                .ok_or_else(|| {
                    ConfigError::MissingEnvVar("MC_QUIC_MAX_IDLE_TIMEOUT_SECONDS".to_string())
                })?;
            let parsed = value_str.trim().parse::<u64>().map_err(|e| {
                ConfigError::InvalidValue(format!(
                    "MC_QUIC_MAX_IDLE_TIMEOUT_SECONDS must be a positive integer, got '{value_str}': {e}"
                ))
            })?;
            if parsed == 0 {
                return Err(ConfigError::InvalidValue(
                    "MC_QUIC_MAX_IDLE_TIMEOUT_SECONDS must be greater than 0 (0 = infinite idle timeout, which leaves crash/network-loss departures undetected)".to_string(),
                ));
            }
            parsed
        };

        // Generate MC instance ID
        let mc_id = vars.get("MC_ID").cloned().unwrap_or_else(|| {
            let hostname = std::env::var("HOSTNAME").unwrap_or_else(|_| "unknown".to_string());
            let uuid_suffix = uuid::Uuid::new_v4().to_string();
            let short_suffix = uuid_suffix.get(..8).unwrap_or("00000000");
            format!("{DEFAULT_MC_ID_PREFIX}-{hostname}-{short_suffix}")
        });

        // OpenTelemetry configuration (R-55). Explicit boolean gating via
        // OTEL_ENABLED — NOT presence-of-endpoint. Mirrors AC/GC/MH exactly:
        // case-insensitive + trimmed, and an unrecognized value fails fast at
        // load (never silently coerces to false — that would leave an operator's
        // `OTEL_ENABLED=TRUE`/`1`/`yes` on MC silently OFF while ON elsewhere).
        let otel_enabled = if let Some(value_str) = vars.get("OTEL_ENABLED") {
            match value_str.trim().to_ascii_lowercase().as_str() {
                "true" => true,
                "false" => false,
                _ => {
                    return Err(ConfigError::InvalidOtelConfig(format!(
                        "OTEL_ENABLED must be 'true' or 'false', got '{}'",
                        value_str
                    )))
                }
            }
        } else {
            false
        };

        let otel_endpoint = vars.get("OTLP_ENDPOINT").cloned().unwrap_or_default();

        // Sample rate: PARSE-ONLY. The `[0.0, 1.0]` bound has a SINGLE owner —
        // `init_otel` — which re-validates at startup on the enabled path. We do
        // NOT duplicate the range check here (mirrors AC/GC/MH). Non-numeric
        // still fails fast at load rather than silently sampling at the default.
        // REQUIRED (meeting-end-safety P2, uniform across services): unset
        // used to substitute 1.0 silently.
        let otel_sample_rate = {
            let value_str = vars
                .get("OTEL_SAMPLE_RATE")
                .ok_or_else(|| ConfigError::MissingEnvVar("OTEL_SAMPLE_RATE".to_string()))?;
            value_str.parse::<f64>().map_err(|e| {
                ConfigError::InvalidOtelConfig(format!(
                    "OTEL_SAMPLE_RATE must be a number, got '{}': {}",
                    value_str, e
                ))
            })?
        };

        let environment = vars
            .get("DEPLOYMENT_ENVIRONMENT")
            .ok_or_else(|| ConfigError::MissingEnvVar("DEPLOYMENT_ENVIRONMENT".to_string()))?
            .clone();

        // Story 3 R-1/R-26: the per-kind receive-slot caps. Required,
        // fail-loud, bounded on both sides. Video's floor is 0 (the off lever).
        let max_audio_receive_slots = bounded(
            "MC_MAX_AUDIO_RECEIVE_SLOTS",
            vars.get("MC_MAX_AUDIO_RECEIVE_SLOTS").ok_or_else(|| {
                ConfigError::MissingEnvVar("MC_MAX_AUDIO_RECEIVE_SLOTS".to_string())
            })?,
            MIN_AUDIO_RECEIVE_SLOTS,
            MAX_AUDIO_RECEIVE_SLOTS,
        )?;
        let max_video_receive_slots = bounded(
            "MC_MAX_VIDEO_RECEIVE_SLOTS",
            vars.get("MC_MAX_VIDEO_RECEIVE_SLOTS").ok_or_else(|| {
                ConfigError::MissingEnvVar("MC_MAX_VIDEO_RECEIVE_SLOTS".to_string())
            })?,
            MIN_VIDEO_RECEIVE_SLOTS,
            MAX_VIDEO_RECEIVE_SLOTS,
        )?;
        let receive_slot_caps = [max_audio_receive_slots, max_video_receive_slots];

        // ADR-0036 §9 connect settle window. Required and bounded on both
        // sides: too short stops it working, too long silently delays audio.
        let media_connect_settle_ms = bounded(
            "MC_MEDIA_CONNECT_SETTLE_MS",
            // `MissingEnvVar(` and the key literal must stay on ONE line for
            // `dt-guard env-config` (see the note on the next knob below).
            vars.get("MC_MEDIA_CONNECT_SETTLE_MS").ok_or_else(|| {
                ConfigError::MissingEnvVar("MC_MEDIA_CONNECT_SETTLE_MS".to_string())
            })?,
            MIN_MEDIA_CONNECT_SETTLE_MS,
            MAX_MEDIA_CONNECT_SETTLE_MS,
        )?;

        // ADR-0039 §1 heartbeat timeout, N. Required and bounded on both sides
        // (Lead ruling: (0, 30000] ms). `MissingEnvVar(` and the key literal
        // stay on ONE line for `dt-guard env-config`.
        let mh_heartbeat_timeout_ms = bounded(
            "MC_MH_HEARTBEAT_TIMEOUT_MS",
            vars.get("MC_MH_HEARTBEAT_TIMEOUT_MS").ok_or_else(|| {
                ConfigError::MissingEnvVar("MC_MH_HEARTBEAT_TIMEOUT_MS".to_string())
            })?,
            MIN_MH_HEARTBEAT_TIMEOUT_MS,
            MAX_MH_HEARTBEAT_TIMEOUT_MS,
        )?;

        // ADR-0036 §4 KEK rotation debounce, W. Required and bounded on both
        // sides: W is the exposure bound on a departed participant, so an
        // unbounded W is a security defect, and a too-small W starves the
        // client's derived retention. `MissingEnvVar(` and the key literal stay
        // on ONE line for `dt-guard env-config`'s single-line discovery regex.
        let kek_rotation_debounce_seconds = bounded(
            "MC_KEK_ROTATION_DEBOUNCE_SECONDS",
            vars.get("MC_KEK_ROTATION_DEBOUNCE_SECONDS")
                .ok_or_else(|| {
                    ConfigError::MissingEnvVar("MC_KEK_ROTATION_DEBOUNCE_SECONDS".to_string())
                })?,
            MIN_KEK_ROTATION_DEBOUNCE_SECONDS,
            MAX_KEK_ROTATION_DEBOUNCE_SECONDS,
        )?;

        // ADR-0039 §5 media_dial credential lifetime. Required and bounded on
        // both sides. `MissingEnvVar(` and the key literal stay on ONE line for
        // `dt-guard env-config`'s single-line discovery regex.
        let media_dial_token_ttl_seconds = bounded(
            "MC_MEDIA_DIAL_TOKEN_TTL_SECONDS",
            vars.get("MC_MEDIA_DIAL_TOKEN_TTL_SECONDS").ok_or_else(|| {
                ConfigError::MissingEnvVar("MC_MEDIA_DIAL_TOKEN_TTL_SECONDS".to_string())
            })?,
            MIN_MEDIA_DIAL_TOKEN_TTL_SECONDS,
            MAX_MEDIA_DIAL_TOKEN_TTL_SECONDS,
        )?;

        // ADR-0039 §3 replacement pacing (story 4 MC-C). Required and bounded;
        // the cap's floor is the minimum interval (a ladder that starts above
        // its own cap is refused). `MissingEnvVar(` and the key literal stay on
        // ONE line for `dt-guard env-config`'s single-line discovery regex.
        let mh_replacement_min_interval_ms = bounded(
            "MC_MH_REPLACEMENT_MIN_INTERVAL_MS",
            vars.get("MC_MH_REPLACEMENT_MIN_INTERVAL_MS")
                .ok_or_else(|| {
                    ConfigError::MissingEnvVar("MC_MH_REPLACEMENT_MIN_INTERVAL_MS".to_string())
                })?,
            MIN_MH_REPLACEMENT_MIN_INTERVAL_MS,
            MAX_MH_REPLACEMENT_MIN_INTERVAL_MS,
        )?;
        let mh_replacement_backoff_max_ms = bounded(
            "MC_MH_REPLACEMENT_BACKOFF_MAX_MS",
            vars.get("MC_MH_REPLACEMENT_BACKOFF_MAX_MS")
                .ok_or_else(|| {
                    ConfigError::MissingEnvVar("MC_MH_REPLACEMENT_BACKOFF_MAX_MS".to_string())
                })?,
            mh_replacement_min_interval_ms,
            MAX_MH_REPLACEMENT_BACKOFF_MAX_MS,
        )?;

        // ADR-0039 §4 planned-transfer cutover margin (story 4 MC-F). Required
        // and bounded; same single-line `MissingEnvVar(` rule as above.
        let planned_transfer_margin_ms = bounded(
            "MC_PLANNED_TRANSFER_MARGIN_MS",
            vars.get("MC_PLANNED_TRANSFER_MARGIN_MS").ok_or_else(|| {
                ConfigError::MissingEnvVar("MC_PLANNED_TRANSFER_MARGIN_MS".to_string())
            })?,
            MIN_PLANNED_TRANSFER_MARGIN_MS,
            MAX_PLANNED_TRANSFER_MARGIN_MS,
        )?;

        // ADR-0039 §8 client-loss disagreement threshold (story 4 MC-E).
        // Required and bounded; same single-line `MissingEnvVar(` rule.
        let client_loss_disagreement_fraction = parse_unit_fraction(
            "MC_CLIENT_LOSS_DISAGREEMENT_FRACTION",
            vars.get("MC_CLIENT_LOSS_DISAGREEMENT_FRACTION")
                .ok_or_else(|| {
                    ConfigError::MissingEnvVar("MC_CLIENT_LOSS_DISAGREEMENT_FRACTION".to_string())
                })?,
        )?;
        let client_loss_disagreement_min_clients = bounded(
            "MC_CLIENT_LOSS_DISAGREEMENT_MIN_CLIENTS",
            vars.get("MC_CLIENT_LOSS_DISAGREEMENT_MIN_CLIENTS")
                .ok_or_else(|| {
                    ConfigError::MissingEnvVar(
                        "MC_CLIENT_LOSS_DISAGREEMENT_MIN_CLIENTS".to_string(),
                    )
                })?,
            MIN_CLIENT_LOSS_DISAGREEMENT_MIN_CLIENTS,
            MAX_CLIENT_LOSS_DISAGREEMENT_MIN_CLIENTS,
        )?;
        let client_loss_disagreement = crate::media_routing::DisagreementThreshold::new(
            client_loss_disagreement_fraction,
            // Unreachable after `bounded` (its minimum IS `NonZeroU32::MIN`),
            // kept as an error rather than a panic (ADR-0002).
            std::num::NonZeroU32::new(client_loss_disagreement_min_clients).ok_or_else(|| {
                ConfigError::InvalidValue(format!(
                    "MC_CLIENT_LOSS_DISAGREEMENT_MIN_CLIENTS must be at least \
                     {MIN_CLIENT_LOSS_DISAGREEMENT_MIN_CLIENTS}"
                ))
            })?,
        );

        // Per-connection budget on ACCEPTED declarations (client-driven
        // meeting-actor work). Bounded on both sides by the same argument.
        let max_receive_capability_declarations = bounded(
            "MC_MAX_RECEIVE_CAPABILITY_DECLARATIONS",
            // DO NOT LET `cargo fmt` TIDY THE NEXT LINE, AND DO NOT LENGTHEN
            // THIS KEY'S NAME. The `MissingEnvVar` constructor and its string
            // literal must stay on ONE line: `dt-guard env-config` discovers
            // required variables with a regex that does not span lines, so a
            // rustfmt-shaped wrap between `MissingEnvVar(` and the string
            // silently removes this key from the discovered required set — and
            // the guard then prints STATUS=OK while the key is unenforced
            // per-workload on every deployment. Verified by running that regex
            // over this file: it missed this key before the hand-reflow.
            //
            // THE MARGIN IS EXACTLY ZERO. That line is **exactly 100
            // characters**, which is rustfmt's default `max_width`, and there is
            // no `rustfmt.toml` anywhere in the tree to change it. One more
            // level of nesting, or one more character in the key name, and the
            // formatter reflows it and the failure is silent. This comment is a
            // warning, NOT a control — the formatter does not read it and acts
            // on width, not intent. The real fix is guard-side and tracked in
            // `docs/TODO.md` §Infrastructure Validation in Devloops.
            vars.get("MC_MAX_RECEIVE_CAPABILITY_DECLARATIONS")
                .ok_or_else(|| {
                    ConfigError::MissingEnvVar("MC_MAX_RECEIVE_CAPABILITY_DECLARATIONS".to_string())
                })?,
            MIN_RECEIVE_CAPABILITY_DECLARATIONS,
            MAX_RECEIVE_CAPABILITY_DECLARATIONS,
        )?;

        // The audio encoding MC directs, from the shared media-codec-profile.
        // Parsed and validated here so that `CODEC_UNSPECIFIED` and
        // out-of-band values cannot reach the emit site at all — an
        // unrecognised codec is an error, NEVER a fall-back to Opus.
        let audio_codec_raw = vars
            .get("MEDIA_AUDIO_CODEC")
            .ok_or_else(|| ConfigError::MissingEnvVar("MEDIA_AUDIO_CODEC".to_string()))?;
        let audio_codec = crate::media_signaling::parse_codec(audio_codec_raw).map_err(|e| {
            ConfigError::InvalidValue(format!(
                "MEDIA_AUDIO_CODEC is invalid: {e} (got {audio_codec_raw:?})"
            ))
        })?;

        let audio_max_bitrate_bps = bounded(
            "MEDIA_AUDIO_MAX_BITRATE_BPS",
            vars.get("MEDIA_AUDIO_MAX_BITRATE_BPS").ok_or_else(|| {
                ConfigError::MissingEnvVar("MEDIA_AUDIO_MAX_BITRATE_BPS".to_string())
            })?,
            crate::media_signaling::AUDIO_BITRATE_MIN_BPS,
            crate::media_signaling::AUDIO_BITRATE_MAX_BPS,
        )?;

        let audio_frame_rate_hz = bounded(
            "MEDIA_AUDIO_FRAME_RATE_HZ",
            vars.get("MEDIA_AUDIO_FRAME_RATE_HZ").ok_or_else(|| {
                ConfigError::MissingEnvVar("MEDIA_AUDIO_FRAME_RATE_HZ".to_string())
            })?,
            crate::media_signaling::AUDIO_FRAME_RATE_MIN_HZ,
            crate::media_signaling::AUDIO_FRAME_RATE_MAX_HZ,
        )?;

        // Codec, bitrate and frame rate become ONE validated value here.
        let audio_encoding = crate::media_signaling::AudioEncoding::new(
            audio_codec,
            audio_max_bitrate_bps,
            audio_frame_rate_hz,
        )
        .map_err(|e| {
            // Name all THREE inputs: an operator reading this in a CrashLoop
            // gets the effective value of every key that feeds the failure.
            ConfigError::InvalidValue(format!(
                "audio encoding configuration is invalid: {e} \
                 (MEDIA_AUDIO_CODEC={audio_codec:?}, \
                  MEDIA_AUDIO_MAX_BITRATE_BPS={audio_max_bitrate_bps}, \
                  MEDIA_AUDIO_FRAME_RATE_HZ={audio_frame_rate_hz})"
            ))
        })?;

        // The video encoding MC directs (story 3 R-8): the five MEDIA_VIDEO_*
        // profile keys and MC's own minimum keyframe interval. Each numeric
        // key is bounded here by the directive.rs band, so the returned error
        // names the key, the value and the bound; `VideoEncoding::new` then
        // refuses any codec other than VP8.
        let video_codec_raw = vars
            .get("MEDIA_VIDEO_CODEC")
            .ok_or_else(|| ConfigError::MissingEnvVar("MEDIA_VIDEO_CODEC".to_string()))?;
        let video_codec = crate::media_signaling::parse_codec(video_codec_raw).map_err(|e| {
            ConfigError::InvalidValue(format!(
                "MEDIA_VIDEO_CODEC is invalid: {e} (got {video_codec_raw:?}; only vp8 is \
                     directed)"
            ))
        })?;
        let video_width = bounded(
            "MEDIA_VIDEO_WIDTH",
            vars.get("MEDIA_VIDEO_WIDTH")
                .ok_or_else(|| ConfigError::MissingEnvVar("MEDIA_VIDEO_WIDTH".to_string()))?,
            crate::media_signaling::directive::VIDEO_DIMENSION_MIN_PX,
            crate::media_signaling::directive::VIDEO_DIMENSION_MAX_PX,
        )?;
        let video_height = bounded(
            "MEDIA_VIDEO_HEIGHT",
            vars.get("MEDIA_VIDEO_HEIGHT")
                .ok_or_else(|| ConfigError::MissingEnvVar("MEDIA_VIDEO_HEIGHT".to_string()))?,
            crate::media_signaling::directive::VIDEO_DIMENSION_MIN_PX,
            crate::media_signaling::directive::VIDEO_DIMENSION_MAX_PX,
        )?;
        let video_frame_rate_hz = bounded(
            "MEDIA_VIDEO_FRAME_RATE_HZ",
            vars.get("MEDIA_VIDEO_FRAME_RATE_HZ").ok_or_else(|| {
                ConfigError::MissingEnvVar("MEDIA_VIDEO_FRAME_RATE_HZ".to_string())
            })?,
            crate::media_signaling::directive::VIDEO_FRAME_RATE_MIN_HZ,
            crate::media_signaling::directive::VIDEO_FRAME_RATE_MAX_HZ,
        )?;
        let video_max_bitrate_bps = bounded(
            "MEDIA_VIDEO_MAX_BITRATE_BPS",
            vars.get("MEDIA_VIDEO_MAX_BITRATE_BPS").ok_or_else(|| {
                ConfigError::MissingEnvVar("MEDIA_VIDEO_MAX_BITRATE_BPS".to_string())
            })?,
            crate::media_signaling::directive::VIDEO_BITRATE_MIN_BPS,
            crate::media_signaling::directive::VIDEO_BITRATE_MAX_BPS,
        )?;
        // MC-only config since story 3 amendment 4 (MH does not read it).
        let video_min_keyframe_interval_ms = bounded(
            "MC_VIDEO_MIN_KEYFRAME_INTERVAL_MS",
            vars.get("MC_VIDEO_MIN_KEYFRAME_INTERVAL_MS")
                .ok_or_else(|| {
                    ConfigError::MissingEnvVar("MC_VIDEO_MIN_KEYFRAME_INTERVAL_MS".to_string())
                })?,
            crate::media_signaling::MIN_KEYFRAME_INTERVAL_MS_FLOOR,
            crate::media_signaling::MIN_KEYFRAME_INTERVAL_MS_CEILING,
        )?;
        let video_encoding = crate::media_signaling::VideoEncoding::new(
            video_codec,
            video_width,
            video_height,
            video_frame_rate_hz,
            video_max_bitrate_bps,
            video_min_keyframe_interval_ms,
        )
        .map_err(|e| {
            ConfigError::InvalidValue(format!(
                "video encoding configuration is invalid: {e} \
                 (MEDIA_VIDEO_CODEC={video_codec:?}, MEDIA_VIDEO_WIDTH={video_width}, \
                  MEDIA_VIDEO_HEIGHT={video_height}, \
                  MEDIA_VIDEO_FRAME_RATE_HZ={video_frame_rate_hz}, \
                  MEDIA_VIDEO_MAX_BITRATE_BPS={video_max_bitrate_bps}, \
                  MC_VIDEO_MIN_KEYFRAME_INTERVAL_MS={video_min_keyframe_interval_ms})"
            ))
        })?;

        // Fail-fast: enabling OTel without an endpoint is a config bug — surface
        // it at startup rather than silently no-op'ing exports.
        if otel_enabled && otel_endpoint.trim().is_empty() {
            return Err(ConfigError::InvalidOtelConfig(
                "OTEL_ENABLED=true requires a non-empty OTLP_ENDPOINT".to_string(),
            ));
        }

        Ok(Config {
            redis_url,
            webtransport_bind_address,
            grpc_bind_address,
            health_bind_address,
            region,
            gc_grpc_url,
            mc_id,
            max_meetings,
            max_participants,
            clock_skew_seconds,
            disconnect_grace_period_seconds,
            meeting_join_window_seconds,
            quic_max_idle_timeout_seconds,
            binding_token_secret,
            ac_endpoint,
            ac_client_assertion_path,
            ac_jwks_url,
            internal_ca_bundle_path,
            internal_tls_cert_path,
            internal_tls_key_path,
            mh_grpc_tls_name,
            internal_tls_reload_interval,
            tls_cert_path,
            tls_key_path,
            grpc_advertise_address,
            webtransport_advertise_address,
            otel_enabled,
            otel_endpoint,
            otel_sample_rate,
            environment,
            receive_slot_caps,
            media_connect_settle_ms,
            mh_heartbeat_timeout_ms,
            kek_rotation_debounce_seconds,
            media_dial_token_ttl_seconds,
            mh_replacement_min_interval_ms,
            mh_replacement_backoff_max_ms,
            planned_transfer_margin_ms,
            client_loss_disagreement,
            max_receive_capability_declarations,
            audio_encoding,
            video_encoding,
        })
    }

    /// The client-facing media-signalling configuration, as one validated
    /// value.
    ///
    /// Everything here was validated at load, so this is a projection rather
    /// than a second parse.
    #[must_use]
    pub fn client_media_config(&self) -> crate::media_signaling::ClientMediaConfig {
        crate::media_signaling::ClientMediaConfig {
            receive_slot_caps: self.receive_slot_caps,
            max_receive_capability_declarations: self.max_receive_capability_declarations,
            audio_encoding: self.audio_encoding,
            video_encoding: self.video_encoding,
            connect_settle_window: std::time::Duration::from_millis(self.media_connect_settle_ms),
        }
    }

    /// The heartbeat timing, built from N as validated at load (ADR-0039 §1).
    ///
    /// The ONE place N becomes timing. The interval pushed to MH in
    /// `RegisterMeetingRequest.heartbeat_interval_ms`, the heartbeat intake's
    /// actor-send budget, the interval histogram's buckets and the published
    /// deadline gauge all read it from the value returned here.
    #[must_use]
    pub fn mh_heartbeat(&self) -> crate::media_routing::HeartbeatTiming {
        crate::media_routing::HeartbeatTiming::from_timeout_ms(self.mh_heartbeat_timeout_ms)
    }

    /// The `media_dial` credential timing, built from the TTL as validated at
    /// load (ADR-0039 §5).
    ///
    /// The ONE place the TTL becomes timing: the minted `exp`, the TTL/3
    /// refresh schedule and both published config gauges read it from the
    /// value returned here.
    #[must_use]
    pub fn media_dial(&self) -> crate::media_dial::MediaDialTiming {
        crate::media_dial::MediaDialTiming::from_ttl_seconds(self.media_dial_token_ttl_seconds)
    }

    /// The replacement pacing, built from the two validated keys (ADR-0039
    /// §3; story 4 MC-C).
    ///
    /// The ONE place they become timing: the per-meeting scheduler, the
    /// published config gauges (incl. the derived retry budget the
    /// awaiting-handler page reads) and the migration histogram's buckets all
    /// read the value returned here.
    #[must_use]
    pub fn mh_replacement(&self) -> crate::media_routing::ReplacementTiming {
        crate::media_routing::ReplacementTiming::from_config_ms(
            self.mh_replacement_min_interval_ms,
            self.mh_replacement_backoff_max_ms,
        )
    }

    /// The planned-transfer cutover margin (`MC_PLANNED_TRANSFER_MARGIN_MS`,
    /// ADR-0039 §4; story 4 MC-F) as validated at load.
    ///
    /// The ONE place it becomes timing: every meeting's cutover deadline and
    /// the published `mc_media_handler_planned_transfer_margin_seconds` gauge
    /// read the value returned here.
    #[must_use]
    pub fn planned_transfer(&self) -> crate::media_routing::PlannedTransferTiming {
        crate::media_routing::PlannedTransferTiming::from_margin_ms(self.planned_transfer_margin_ms)
    }

    /// The client-loss disagreement threshold as validated at load (story 4
    /// MC-E). The ONE value every meeting's `assess` and the published
    /// `mc_media_handler_client_loss_disagreement_ratio` /
    /// `_min_clients` gauges read.
    #[must_use]
    pub fn client_loss_disagreement(&self) -> crate::media_routing::DisagreementThreshold {
        self.client_loss_disagreement
    }

    /// The KEK rotation lifecycle, built from W as validated at load.
    ///
    /// The ONE place W becomes a `Duration`. The meeting actors' debounce, the
    /// `kek_rotation_debounce_seconds` wire field and the published window gauge
    /// all read it from the value returned here, so the three cannot drift.
    #[must_use]
    pub fn kek_lifecycle(&self) -> crate::media_admission::KekLifecycle {
        crate::media_admission::KekLifecycle::new(self.kek_rotation_debounce_seconds)
    }

    /// The meeting actors' lifetime timers — the ONE place the two keys become
    /// durations. Every meeting actor and both config gauges read the value
    /// returned here.
    #[must_use]
    pub fn meeting_timers(&self) -> crate::actors::MeetingTimers {
        crate::actors::MeetingTimers {
            join_window: Duration::from_secs(self.meeting_join_window_seconds),
            disconnect_grace: Duration::from_secs(self.disconnect_grace_period_seconds),
        }
    }

    /// The admission ceilings — the ONE production construction of
    /// [`crate::actors::AdmissionLimits`], from the required, bounded
    /// `MC_MAX_MEETINGS` / `MC_MAX_PARTICIPANTS`. The meeting controller
    /// enforces this value and `mc_meetings_limit` / `mc_participants_limit`
    /// publish it.
    #[must_use]
    pub fn admission_limits(&self) -> crate::actors::AdmissionLimits {
        crate::actors::AdmissionLimits {
            max_meetings: self.max_meetings,
            max_participants: self.max_participants,
        }
    }

    /// Build an [`OtelConfig`] iff OTel is enabled (R-55).
    ///
    /// Returns `Some` only when `otel_enabled` is `true`; `main.rs` gates the
    /// `init_otel` call on this so a disabled deployment never touches the SDK.
    /// Sample-rate range validation is deferred to `init_otel`.
    #[must_use]
    pub fn otel_config(&self) -> Option<common::observability::otel::OtelConfig> {
        if self.otel_enabled {
            Some(common::observability::otel::OtelConfig {
                endpoint: self.otel_endpoint.clone(),
                sample_rate: self.otel_sample_rate,
                // ADR-0041: the collector is verified against the internal CA.
                ca_bundle_path: self.internal_ca_bundle_path.clone(),
                ca_reload_interval: self.internal_tls_reload_interval,
            })
        } else {
            None
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use common::secret::ExposeSecret;

    /// ADR-0041 §4: a plaintext URL on an internal link that is on TLS stops
    /// startup, naming the key; https passes.
    #[test]
    fn a_plaintext_internal_url_is_a_startup_error_naming_the_key() {
        let mut vars = base_vars();
        vars.insert(
            "AC_ENDPOINT".to_string(),
            "https://ac-service.dark-tower:8082/x".to_string(),
        );
        vars.insert(
            "AC_JWKS_URL".to_string(),
            "https://ac-service.dark-tower:8082/x".to_string(),
        );
        vars.insert(
            "GC_GRPC_URL".to_string(),
            "https://gc-service.dark-tower:50051".to_string(),
        );
        vars.insert(
            "MC_GRPC_ADVERTISE_ADDRESS".to_string(),
            "https://10.0.0.5:5005".to_string(),
        );
        vars.insert(
            "REDIS_URL".to_string(),
            "rediss://:S3NT1NEL@redis.dark-tower:6379".to_string(),
        );
        let config = Config::from_vars(&vars).expect("config");
        config.require_tls_internal_urls().expect("https passes");

        // Redis is TLS only: a plaintext scheme is refused, and the refusal
        // names the key without echoing the URL (it carries the password).
        let mut plaintext_redis = vars.clone();
        plaintext_redis.insert(
            "REDIS_URL".to_string(),
            "redis://:S3NT1NEL@redis.dark-tower:6379".to_string(),
        );
        let err = Config::from_vars(&plaintext_redis)
            .expect("loads")
            .require_tls_internal_urls()
            .expect_err("a plaintext Redis URL");
        assert!(err.to_string().contains("REDIS_URL"), "{err}");
        assert!(!err.to_string().contains("S3NT1NEL"), "{err}");

        // The advertised gRPC address is what peers dial: they refuse a host
        // name, a loopback address or a non-canonical spelling, so this
        // service refuses to start with one.
        for refused in [
            "https://mc-service.dark-tower:50052",
            "https://localhost:50052",
            "https://127.0.0.1:50052",
            "https://10.0.0.5:50052/",
        ] {
            let mut bad = vars.clone();
            bad.insert("MC_GRPC_ADVERTISE_ADDRESS".to_string(), refused.to_string());
            let err = Config::from_vars(&bad)
                .expect("loads")
                .require_tls_internal_urls()
                .expect_err(refused);
            assert!(
                err.to_string().contains("MC_GRPC_ADVERTISE_ADDRESS"),
                "{err}"
            );
        }

        for key in [
            "AC_ENDPOINT",
            "AC_JWKS_URL",
            "GC_GRPC_URL",
            "MC_GRPC_ADVERTISE_ADDRESS",
        ] {
            let mut vars = vars.clone();
            vars.insert(
                key.to_string(),
                "http://ac-service.dark-tower:8082/x".to_string(),
            );
            let config = Config::from_vars(&vars).expect("config");
            let error = config
                .require_tls_internal_urls()
                .expect_err("plaintext must be refused");
            assert!(
                matches!(&error, ConfigError::PlaintextInternalUrl(m) if m.starts_with(key)),
                "{error}"
            );
        }
    }

    fn base_vars() -> HashMap<String, String> {
        HashMap::from([
            (
                "REDIS_URL".to_string(),
                "redis://localhost:6379".to_string(),
            ),
            (
                "MC_BINDING_TOKEN_SECRET".to_string(),
                "dGVzdC1zZWNyZXQtMTIzNDU2Nzg5MA==".to_string(),
            ),
            (
                "AC_ENDPOINT".to_string(),
                "https://ac.example.com".to_string(),
            ),
            (
                "AC_CLIENT_ASSERTION_PATH".to_string(),
                "/var/run/secrets/ac-service/token".to_string(),
            ),
            (
                "AC_JWKS_URL".to_string(),
                "https://ac.example.com/.well-known/jwks.json".to_string(),
            ),
            (
                "INTERNAL_CA_BUNDLE_PATH".to_string(),
                "/etc/internal-ca/ca-bundle.pem".to_string(),
            ),
            (
                "INTERNAL_TLS_CERT_PATH".to_string(),
                "/etc/internal-tls/tls.crt".to_string(),
            ),
            (
                "INTERNAL_TLS_KEY_PATH".to_string(),
                "/etc/internal-tls/tls.key".to_string(),
            ),
            (
                "MH_GRPC_TLS_NAME".to_string(),
                "mh-service.dark-tower.svc.cluster.local".to_string(),
            ),
            (
                "INTERNAL_TLS_RELOAD_INTERVAL_SECONDS".to_string(),
                "30".to_string(),
            ),
            ("MC_TLS_CERT_PATH".to_string(), "/dev/null".to_string()),
            ("MC_TLS_KEY_PATH".to_string(), "/dev/null".to_string()),
            // meeting-end-safety P2: REQUIRED topology/behaviour keys (no Rust
            // default). Literals, the base config.env's values.
            (
                "MC_WEBTRANSPORT_BIND_ADDRESS".to_string(),
                "0.0.0.0:4433".to_string(),
            ),
            (
                "MC_GRPC_BIND_ADDRESS".to_string(),
                "0.0.0.0:50052".to_string(),
            ),
            (
                "MC_HEALTH_BIND_ADDRESS".to_string(),
                "0.0.0.0:8081".to_string(),
            ),
            ("MC_REGION".to_string(), "us-east-1".to_string()),
            (
                "GC_GRPC_URL".to_string(),
                "http://localhost:50051".to_string(),
            ),
            ("MC_CLOCK_SKEW_SECONDS".to_string(), "5".to_string()),
            (
                "MC_DISCONNECT_GRACE_PERIOD_SECONDS".to_string(),
                "30".to_string(),
            ),
            (
                "MC_MEETING_JOIN_WINDOW_SECONDS".to_string(),
                "30".to_string(),
            ),
            (
                "MC_QUIC_MAX_IDLE_TIMEOUT_SECONDS".to_string(),
                "10".to_string(),
            ),
            ("OTEL_SAMPLE_RATE".to_string(), "1.0".to_string()),
            (
                "DEPLOYMENT_ENVIRONMENT".to_string(),
                "development".to_string(),
            ),
            // R-37: REQUIRED caps (today's deployed values).
            ("MC_MAX_MEETINGS".to_string(), "1000".to_string()),
            ("MC_MAX_PARTICIPANTS".to_string(), "10000".to_string()),
            (
                "MC_GRPC_ADVERTISE_ADDRESS".to_string(),
                "https://localhost:50052".to_string(),
            ),
            (
                "MC_WEBTRANSPORT_ADVERTISE_ADDRESS".to_string(),
                "https://localhost:4433".to_string(),
            ),
            // ADR-0036 §5/§6 client-signalling keys. Values are spelled out as
            // LITERALS, never referenced from a `DEFAULT_*` constant: a constant
            // surviving only in a fixture reads as retired to a grep of the load
            // path while remaining a live second encoding of the value. Same
            // discipline as `mh-service`, which deleted
            // `DEFAULT_MAX_CONNECTIONS`, its `unwrap_or`, AND the fixture
            // assertion against it.
            ("MC_MAX_AUDIO_RECEIVE_SLOTS".to_string(), "8".to_string()),
            ("MC_MAX_VIDEO_RECEIVE_SLOTS".to_string(), "4".to_string()),
            (
                "MC_MAX_RECEIVE_CAPABILITY_DECLARATIONS".to_string(),
                "64".to_string(),
            ),
            ("MEDIA_AUDIO_CODEC".to_string(), "opus".to_string()),
            (
                "MEDIA_AUDIO_MAX_BITRATE_BPS".to_string(),
                "48000".to_string(),
            ),
            ("MEDIA_AUDIO_FRAME_RATE_HZ".to_string(), "50".to_string()),
            ("MEDIA_VIDEO_CODEC".to_string(), "vp8".to_string()),
            ("MEDIA_VIDEO_WIDTH".to_string(), "640".to_string()),
            ("MEDIA_VIDEO_HEIGHT".to_string(), "360".to_string()),
            ("MEDIA_VIDEO_FRAME_RATE_HZ".to_string(), "30".to_string()),
            (
                "MEDIA_VIDEO_MAX_BITRATE_BPS".to_string(),
                "800000".to_string(),
            ),
            (
                "MC_VIDEO_MIN_KEYFRAME_INTERVAL_MS".to_string(),
                "500".to_string(),
            ),
            // ADR-0036 §9 connect settle window.
            ("MC_MEDIA_CONNECT_SETTLE_MS".to_string(), "1500".to_string()),
            // ADR-0039 §1 heartbeat timeout (N).
            ("MC_MH_HEARTBEAT_TIMEOUT_MS".to_string(), "6000".to_string()),
            // ADR-0036 §4 KEK rotation debounce (W).
            (
                "MC_KEK_ROTATION_DEBOUNCE_SECONDS".to_string(),
                "60".to_string(),
            ),
            // ADR-0039 §5 media_dial credential TTL.
            (
                "MC_MEDIA_DIAL_TOKEN_TTL_SECONDS".to_string(),
                "300".to_string(),
            ),
            // ADR-0039 §3 replacement pacing (story 4 MC-C).
            (
                "MC_MH_REPLACEMENT_MIN_INTERVAL_MS".to_string(),
                "1000".to_string(),
            ),
            (
                "MC_MH_REPLACEMENT_BACKOFF_MAX_MS".to_string(),
                "30000".to_string(),
            ),
            // ADR-0039 §4 planned-transfer cutover margin (story 4 MC-F).
            (
                "MC_PLANNED_TRANSFER_MARGIN_MS".to_string(),
                "5000".to_string(),
            ),
            // ADR-0039 §8 client-loss disagreement threshold (story 4 MC-E).
            (
                "MC_CLIENT_LOSS_DISAGREEMENT_FRACTION".to_string(),
                "0.5".to_string(),
            ),
            (
                "MC_CLIENT_LOSS_DISAGREEMENT_MIN_CLIENTS".to_string(),
                "3".to_string(),
            ),
        ])
    }

    /// Every one of the ADR-0036 client-signalling, connectivity and KEK-rotation
    /// keys is REQUIRED.
    ///
    /// This is the sole runtime backstop for their presence: `dt-guard
    /// env-config` discovers them by a single-line regex over this file that a
    /// reformat can silently defeat (see `bounded`'s rustdoc and
    /// `docs/TODO.md` §Infrastructure Validation in Devloops), so if the guard
    /// stops seeing a key, this test is what still fails.
    #[test]
    fn test_from_vars_missing_each_media_signalling_key_fails() {
        for key in [
            "MC_MAX_AUDIO_RECEIVE_SLOTS",
            "MC_MAX_VIDEO_RECEIVE_SLOTS",
            "MC_MAX_RECEIVE_CAPABILITY_DECLARATIONS",
            "MEDIA_AUDIO_CODEC",
            "MEDIA_AUDIO_MAX_BITRATE_BPS",
            "MEDIA_AUDIO_FRAME_RATE_HZ",
            "MEDIA_VIDEO_CODEC",
            "MEDIA_VIDEO_WIDTH",
            "MEDIA_VIDEO_HEIGHT",
            "MEDIA_VIDEO_FRAME_RATE_HZ",
            "MEDIA_VIDEO_MAX_BITRATE_BPS",
            "MC_VIDEO_MIN_KEYFRAME_INTERVAL_MS",
            "MC_MEDIA_CONNECT_SETTLE_MS",
            "MC_MH_HEARTBEAT_TIMEOUT_MS",
            "MC_KEK_ROTATION_DEBOUNCE_SECONDS",
            "MC_MEDIA_DIAL_TOKEN_TTL_SECONDS",
            "MC_MH_REPLACEMENT_MIN_INTERVAL_MS",
            "MC_MH_REPLACEMENT_BACKOFF_MAX_MS",
            "MC_PLANNED_TRANSFER_MARGIN_MS",
            "MC_CLIENT_LOSS_DISAGREEMENT_FRACTION",
            "MC_CLIENT_LOSS_DISAGREEMENT_MIN_CLIENTS",
        ] {
            let mut vars = base_vars();
            vars.remove(key);
            let err = Config::from_vars(&vars)
                .expect_err(&format!("{key} must be required, not defaulted"));
            match err {
                ConfigError::MissingEnvVar(name) => assert_eq!(name, key),
                other => panic!("{key}: expected MissingEnvVar, got {other:?}"),
            }
        }
    }

    /// Each bounded knob is rejected on BOTH sides.
    ///
    /// Rejecting only the low end would leave the value an operator could
    /// retire with a typo — a cap whose own value is unbounded is not a cap.
    #[test]
    fn test_from_vars_media_signalling_bounds_reject_both_ends() {
        // (key, below-range, above-range)
        for (key, low, high) in [
            ("MC_MAX_AUDIO_RECEIVE_SLOTS", "0", "65"),
            ("MC_MAX_VIDEO_RECEIVE_SLOTS", "-1", "65"),
            ("MC_MAX_RECEIVE_CAPABILITY_DECLARATIONS", "0", "4097"),
            ("MEDIA_AUDIO_MAX_BITRATE_BPS", "31999", "48001"),
            ("MEDIA_AUDIO_FRAME_RATE_HZ", "24", "51"),
            ("MEDIA_VIDEO_WIDTH", "15", "1921"),
            ("MEDIA_VIDEO_HEIGHT", "15", "1921"),
            ("MEDIA_VIDEO_FRAME_RATE_HZ", "0", "61"),
            ("MEDIA_VIDEO_MAX_BITRATE_BPS", "99999", "4000001"),
            ("MC_VIDEO_MIN_KEYFRAME_INTERVAL_MS", "99", "10001"),
            ("MC_MEDIA_CONNECT_SETTLE_MS", "99", "10001"),
            ("MC_MH_HEARTBEAT_TIMEOUT_MS", "0", "30001"),
            ("MC_KEK_ROTATION_DEBOUNCE_SECONDS", "29", "301"),
            ("MC_CLIENT_LOSS_DISAGREEMENT_MIN_CLIENTS", "0", "1001"),
        ] {
            for value in [low, high] {
                let mut vars = base_vars();
                vars.insert(key.to_string(), value.to_string());
                let err =
                    Config::from_vars(&vars).expect_err(&format!("{key}={value} must be rejected"));
                // The returned error names the key, the value and the bound —
                // not only a log line.
                match err {
                    ConfigError::InvalidValue(msg) => assert!(
                        msg.contains(key) && msg.contains("..=") && msg.contains(value),
                        "{key}={value}: error must name key, value and bound: {msg}"
                    ),
                    other => panic!("{key}={value}: expected InvalidValue, got {other:?}"),
                }
            }
        }
    }

    /// W's bounds are INCLUSIVE at both ends, and the value reaches the
    /// lifecycle unchanged — the timer, the wire field and the gauge all read W
    /// from this one projection.
    #[test]
    fn test_kek_rotation_debounce_accepts_its_bounds_and_projects_once() {
        for (value, seconds) in [("30", 30), ("300", 300), ("60", 60)] {
            let mut vars = base_vars();
            vars.insert(
                "MC_KEK_ROTATION_DEBOUNCE_SECONDS".to_string(),
                value.to_string(),
            );
            let config = Config::from_vars(&vars).expect("in-bounds W must load");
            let lifecycle = config.kek_lifecycle();
            assert_eq!(lifecycle.window(), std::time::Duration::from_secs(seconds));
            assert_eq!(u64::from(lifecycle.window_seconds()), seconds);
        }
    }

    /// A value too large for the knob's TYPE (not just its range) still names the
    /// legal range. `MC_MAX_AUDIO_RECEIVE_SLOTS` is a `u8`, so 256 fails in the parse,
    /// before the range check — and "must be a non-negative integer" would send an
    /// operator the wrong way, since 256 is one.
    #[test]
    fn test_type_overflow_error_names_the_legal_range() {
        let mut vars = base_vars();
        vars.insert("MC_MAX_AUDIO_RECEIVE_SLOTS".to_string(), "256".to_string());
        let err = Config::from_vars(&vars).expect_err("256 must be rejected");
        match err {
            ConfigError::InvalidValue(msg) => assert!(
                msg.contains("1..=64") && msg.contains("MC_MAX_AUDIO_RECEIVE_SLOTS"),
                "the type-overflow message must state the legal range: {msg}"
            ),
            other => panic!("expected InvalidValue, got {other:?}"),
        }
    }

    /// Non-numeric values fail loud rather than silently reverting.
    #[test]
    fn test_from_vars_media_signalling_non_numeric_fails_loud() {
        for key in [
            "MC_MAX_AUDIO_RECEIVE_SLOTS",
            "MC_MAX_VIDEO_RECEIVE_SLOTS",
            "MC_MAX_RECEIVE_CAPABILITY_DECLARATIONS",
            "MEDIA_AUDIO_MAX_BITRATE_BPS",
            "MEDIA_AUDIO_FRAME_RATE_HZ",
            "MEDIA_VIDEO_WIDTH",
            "MEDIA_VIDEO_HEIGHT",
            "MEDIA_VIDEO_FRAME_RATE_HZ",
            "MEDIA_VIDEO_MAX_BITRATE_BPS",
            "MC_VIDEO_MIN_KEYFRAME_INTERVAL_MS",
            "MC_KEK_ROTATION_DEBOUNCE_SECONDS",
        ] {
            let mut vars = base_vars();
            vars.insert(key.to_string(), "not-a-number".to_string());
            assert!(
                matches!(Config::from_vars(&vars), Err(ConfigError::InvalidValue(_))),
                "{key} must fail loud on a non-numeric value"
            );
        }
    }

    /// An unrecognised codec is an ERROR at load, never a fall-back to Opus.
    ///
    /// A silent coercion would leave an operator believing they had configured
    /// something they had not — and `CODEC_UNSPECIFIED` reaching a send
    /// directive is what `AudioEncoding`'s private fields make unrepresentable
    /// downstream, so this load-time check is where that guarantee starts.
    #[test]
    fn test_from_vars_audio_codec_rejects_unknown_unspecified_and_video() {
        // Two DIFFERENT failure paths, asserted separately because they produce
        // different messages and the message is the point.
        //
        // Asserting only `InvalidValue(_)` would be satisfied by any text at
        // all, including a message that names no key — so a refactor dropping
        // the key name would pass unchanged. An operator reading this in a
        // CrashLoop needs to know WHICH variable to edit, and this is the
        // file's own convention (see the
        // `MC_QUIC_MAX_IDLE_TIMEOUT_SECONDS` assertions below).

        // Path 1: rejected in `parse_codec` — not a codec name at all.
        for value in ["oppus", "", "unspecified"] {
            let mut vars = base_vars();
            vars.insert("MEDIA_AUDIO_CODEC".to_string(), value.to_string());
            let err = Config::from_vars(&vars)
                .expect_err("an unrecognised codec must be rejected, never coerced to Opus");
            match err {
                ConfigError::InvalidValue(msg) => assert!(
                    msg.contains("MEDIA_AUDIO_CODEC"),
                    "MEDIA_AUDIO_CODEC='{value}': message must name the key, got: {msg}"
                ),
                other => {
                    panic!("MEDIA_AUDIO_CODEC='{value}': expected InvalidValue, got {other:?}")
                }
            }
        }

        // Path 2: a REAL codec that is not an audio codec. `parse_codec`
        // accepts it and `AudioEncoding::new` rejects it, so this takes the
        // message that names all three `MEDIA_AUDIO_*` inputs.
        for value in ["vp8", "vp9", "h264", "av1"] {
            let mut vars = base_vars();
            vars.insert("MEDIA_AUDIO_CODEC".to_string(), value.to_string());
            let err = Config::from_vars(&vars)
                .expect_err("a video codec must be rejected for an audio-only knob");
            match err {
                ConfigError::InvalidValue(msg) => {
                    assert!(
                        msg.contains("not an audio codec"),
                        "MEDIA_AUDIO_CODEC='{value}': expected the audio-kind reason, got: {msg}"
                    );
                    // All three, not just the one that happened to be wrong:
                    // the message must stay useful if the bounds ever diverge
                    // and another variant becomes reachable here.
                    for key in [
                        "MEDIA_AUDIO_CODEC",
                        "MEDIA_AUDIO_MAX_BITRATE_BPS",
                        "MEDIA_AUDIO_FRAME_RATE_HZ",
                    ] {
                        assert!(
                            msg.contains(key),
                            "MEDIA_AUDIO_CODEC='{value}': message must name {key}, got: {msg}"
                        );
                    }
                }
                other => {
                    panic!("MEDIA_AUDIO_CODEC='{value}': expected InvalidValue, got {other:?}")
                }
            }
        }
    }

    /// The codec parse is trimmed and case-folded, so ordinary ConfigMap
    /// whitespace and capitalisation are accepted rather than crashing a pod.
    #[test]
    fn test_from_vars_audio_codec_accepts_trimmed_and_case_folded() {
        for value in ["opus", "  opus  ", "OPUS", "Opus"] {
            let mut vars = base_vars();
            vars.insert("MEDIA_AUDIO_CODEC".to_string(), value.to_string());
            let config = Config::from_vars(&vars)
                .unwrap_or_else(|e| panic!("MEDIA_AUDIO_CODEC='{value}' should load: {e:?}"));
            assert_eq!(
                config.audio_encoding.codec(),
                proto_gen::dark_tower::signaling::v1::Codec::Opus
            );
        }
    }

    /// The effective values reach `Config`, since they are what MC directs every
    /// client's encoder with and what the startup line reports.
    #[test]
    fn test_from_vars_media_signalling_values_are_effective() {
        let mut vars = base_vars();
        vars.insert("MC_MAX_AUDIO_RECEIVE_SLOTS".to_string(), "3".to_string());
        // 0 is LEGAL for video: the R-26 off lever.
        vars.insert("MC_MAX_VIDEO_RECEIVE_SLOTS".to_string(), "0".to_string());
        vars.insert(
            "MC_MAX_RECEIVE_CAPABILITY_DECLARATIONS".to_string(),
            "7".to_string(),
        );
        vars.insert(
            "MEDIA_AUDIO_MAX_BITRATE_BPS".to_string(),
            "32000".to_string(),
        );
        vars.insert("MEDIA_AUDIO_FRAME_RATE_HZ".to_string(), "25".to_string());
        vars.insert("MEDIA_VIDEO_WIDTH".to_string(), "320".to_string());
        vars.insert("MEDIA_VIDEO_HEIGHT".to_string(), "180".to_string());
        vars.insert("MEDIA_VIDEO_FRAME_RATE_HZ".to_string(), "15".to_string());
        vars.insert(
            "MEDIA_VIDEO_MAX_BITRATE_BPS".to_string(),
            "250000".to_string(),
        );
        vars.insert(
            "MC_VIDEO_MIN_KEYFRAME_INTERVAL_MS".to_string(),
            "750".to_string(),
        );

        let config = Config::from_vars(&vars).expect("in-range values load");
        assert_eq!(config.receive_slot_caps, [3, 0]);
        assert_eq!(config.max_receive_capability_declarations, 7);
        assert_eq!(config.audio_encoding.max_bitrate_bps(), 32_000);
        assert_eq!(config.audio_encoding.frame_rate_hz(), 25);
        let v = config.video_encoding;
        assert_eq!(
            (
                v.width(),
                v.height(),
                v.frame_rate_hz(),
                v.max_bitrate_bps()
            ),
            (320, 180, 15, 250_000)
        );
        assert_eq!(v.min_keyframe_interval_ms(), 750);
        assert_eq!(v.codec(), proto_gen::dark_tower::signaling::v1::Codec::Vp8);

        let projected = config.client_media_config();
        assert_eq!(projected.receive_slot_caps, [3, 0]);
        assert_eq!(projected.max_receive_capability_declarations, 7);
        assert_eq!(projected.audio_encoding, config.audio_encoding);
        assert_eq!(projected.video_encoding, config.video_encoding);
    }

    /// The video codec is VP8 only: any other codec, real or not, refuses to
    /// boot with an error naming the key.
    #[test]
    fn test_from_vars_video_codec_is_vp8_only() {
        for value in ["opus", "vp9", "h264", "av1", "vp88", "", "unspecified"] {
            let mut vars = base_vars();
            vars.insert("MEDIA_VIDEO_CODEC".to_string(), value.to_string());
            match Config::from_vars(&vars) {
                Err(ConfigError::InvalidValue(msg)) => {
                    assert!(msg.contains("MEDIA_VIDEO_CODEC"), "'{value}': {msg}");
                }
                other => {
                    panic!("MEDIA_VIDEO_CODEC='{value}': expected InvalidValue, got {other:?}")
                }
            }
        }
        let mut vars = base_vars();
        vars.insert("MEDIA_VIDEO_CODEC".to_string(), " VP8 ".to_string());
        assert!(Config::from_vars(&vars).is_ok());
    }

    /// R-37: the caps are REQUIRED. Missing, unparseable (including negative,
    /// fractional, empty and u32-overflowing) or 0 refuses boot with an error
    /// naming the key; a valid value is taken verbatim.
    #[test]
    fn capacity_caps_are_required_and_fail_loudly() {
        for key in ["MC_MAX_MEETINGS", "MC_MAX_PARTICIPANTS"] {
            let mut vars = base_vars();
            vars.remove(key);
            assert!(
                matches!(Config::from_vars(&vars), Err(ConfigError::MissingEnvVar(ref k)) if k == key),
                "{key} missing must refuse boot"
            );
            for bad in ["abc", "-1", "1.5", "", "4294967296", "0"] {
                let mut vars = base_vars();
                vars.insert(key.to_string(), bad.to_string());
                match Config::from_vars(&vars) {
                    Err(ConfigError::InvalidValue(msg)) => {
                        assert!(
                            msg.contains(key),
                            "{key}={bad:?}: error names the key: {msg}"
                        );
                    }
                    other => panic!("{key}={bad:?} must refuse boot, got {other:?}"),
                }
            }
            // Positive arm: valid values, the floor included.
            for (good, expected) in [("1", 1u32), ("250", 250), ("4294967295", u32::MAX)] {
                let mut vars = base_vars();
                vars.insert(key.to_string(), good.to_string());
                let config = Config::from_vars(&vars).expect("valid cap loads");
                let got = if key == "MC_MAX_MEETINGS" {
                    config.max_meetings
                } else {
                    config.max_participants
                };
                assert_eq!(got, expected, "{key}={good}");
            }
        }
    }

    /// The two ADR-0023 seconds keys: absent = default; unparseable refuses
    /// boot naming the key; MC_CLOCK_SKEW_SECONDS is bounded by the shared
    /// JWT ceiling (MAX passes, MAX+1 refuses).
    #[test]
    fn session_seconds_keys_fail_loudly_on_a_bad_value() {
        let keys = [
            "MC_CLOCK_SKEW_SECONDS",
            "MC_DISCONNECT_GRACE_PERIOD_SECONDS",
        ];
        for key in keys {
            for bad in ["abc", "-1", "1.5", "", "18446744073709551616"] {
                let mut vars = base_vars();
                vars.insert(key.to_string(), bad.to_string());
                match Config::from_vars(&vars) {
                    Err(ConfigError::InvalidValue(msg)) => {
                        assert!(
                            msg.contains(key),
                            "{key}={bad:?}: error names the key: {msg}"
                        );
                    }
                    other => panic!("{key}={bad:?} must refuse boot, got {other:?}"),
                }
            }
            let mut vars = base_vars();
            vars.insert(key.to_string(), "7".to_string());
            let config = Config::from_vars(&vars).expect("valid value loads");
            let got = match key {
                "MC_CLOCK_SKEW_SECONDS" => config.clock_skew_seconds,
                _ => config.disconnect_grace_period_seconds,
            };
            assert_eq!(got, 7, "{key}");
        }
        let max = common::jwt::MAX_CLOCK_SKEW.as_secs();
        let mut vars = base_vars();
        vars.insert("MC_CLOCK_SKEW_SECONDS".to_string(), max.to_string());
        assert_eq!(Config::from_vars(&vars).unwrap().clock_skew_seconds, max);
        vars.insert("MC_CLOCK_SKEW_SECONDS".to_string(), (max + 1).to_string());
        assert!(matches!(
            Config::from_vars(&vars),
            Err(ConfigError::InvalidValue(ref m)) if m.contains("MC_CLOCK_SKEW_SECONDS")
        ));
    }

    /// The retired keys are NOT read: their absence changes nothing, and a
    /// garbage value in one is ignored (MC-A removes the reads; INF-A
    /// schedules the key deletion).
    #[test]
    fn test_retired_keys_are_not_read() {
        let mut vars = base_vars();
        for key in [
            "MC_MAX_RECEIVE_SLOTS",
            "MC_AUDIO_CODEC",
            "MC_AUDIO_MAX_BITRATE_BPS",
            "MC_AUDIO_FRAME_RATE_HZ",
            // Removed 2026-11-12 (never consumed; see `from_vars`).
            "MC_BINDING_TOKEN_TTL_SECONDS",
            "MC_NONCE_GRACE_WINDOW_SECONDS",
        ] {
            vars.insert(key.to_string(), "garbage".to_string());
        }
        assert!(Config::from_vars(&vars).is_ok());
    }

    #[test]
    fn test_from_vars_success_with_the_base_values() {
        let vars = base_vars();

        let config = Config::from_vars(&vars).expect("Config should load successfully");

        assert_eq!(config.redis_url.expose_secret(), "redis://localhost:6379");
        assert_eq!(config.webtransport_bind_address, "0.0.0.0:4433");
        assert_eq!(config.grpc_bind_address, "0.0.0.0:50052");
        assert_eq!(config.health_bind_address, "0.0.0.0:8081");
        assert_eq!(config.region, "us-east-1");
        assert_eq!(config.gc_grpc_url, "http://localhost:50051");
        assert_eq!(config.max_meetings, 1000);
        assert_eq!(config.max_participants, 10000);
        assert_eq!(config.clock_skew_seconds, 5);
        assert_eq!(config.disconnect_grace_period_seconds, 30);
        assert_eq!(config.meeting_join_window_seconds, 30);
        assert_eq!(config.quic_max_idle_timeout_seconds, 10);
        // MC ID should be auto-generated
        assert!(config.mc_id.starts_with("mc-"));
        assert_eq!(
            config.ac_jwks_url,
            "https://ac.example.com/.well-known/jwks.json"
        );
        assert_eq!(config.grpc_advertise_address, "https://localhost:50052");
        assert_eq!(
            config.webtransport_advertise_address,
            "https://localhost:4433"
        );
    }

    #[test]
    fn test_from_vars_success_with_custom_values() {
        let mut vars = base_vars();
        vars.insert(
            "MC_WEBTRANSPORT_BIND_ADDRESS".to_string(),
            "127.0.0.1:4434".to_string(),
        );
        vars.insert(
            "MC_GRPC_BIND_ADDRESS".to_string(),
            "127.0.0.1:50053".to_string(),
        );
        vars.insert(
            "MC_HEALTH_BIND_ADDRESS".to_string(),
            "127.0.0.1:8082".to_string(),
        );
        vars.insert("MC_REGION".to_string(), "eu-west-1".to_string());
        vars.insert("GC_GRPC_URL".to_string(), "http://gc:50051".to_string());
        vars.insert("MC_MAX_MEETINGS".to_string(), "500".to_string());
        vars.insert("MC_MAX_PARTICIPANTS".to_string(), "5000".to_string());
        vars.insert("MC_CLOCK_SKEW_SECONDS".to_string(), "10".to_string());
        vars.insert(
            "MC_DISCONNECT_GRACE_PERIOD_SECONDS".to_string(),
            "25".to_string(),
        );
        vars.insert(
            "MC_QUIC_MAX_IDLE_TIMEOUT_SECONDS".to_string(),
            "15".to_string(),
        );

        let config = Config::from_vars(&vars).expect("Config should load successfully");

        assert_eq!(config.webtransport_bind_address, "127.0.0.1:4434");
        assert_eq!(config.grpc_bind_address, "127.0.0.1:50053");
        assert_eq!(config.health_bind_address, "127.0.0.1:8082");
        assert_eq!(config.region, "eu-west-1");
        assert_eq!(config.gc_grpc_url, "http://gc:50051");
        assert_eq!(config.max_meetings, 500);
        assert_eq!(config.max_participants, 5000);
        assert_eq!(config.clock_skew_seconds, 10);
        assert_eq!(config.disconnect_grace_period_seconds, 25);
        assert_eq!(config.quic_max_idle_timeout_seconds, 15);
    }

    // =========================================================================
    // Meeting join window + grace → MeetingTimers (join-window devloop)
    // =========================================================================

    fn with_window(raw: &str) -> Result<Config, ConfigError> {
        let mut vars = base_vars();
        vars.insert(
            "MC_MEETING_JOIN_WINDOW_SECONDS".to_string(),
            raw.to_string(),
        );
        Config::from_vars(&vars)
    }

    /// meeting-end-safety P2: every behaviour/topology key is REQUIRED. Unset
    /// refuses boot with an error naming THE key — never a derived or code
    /// default (the join window's derived value is a ceiling only).
    #[test]
    fn every_behaviour_and_topology_key_is_required() {
        for key in [
            "MC_MEETING_JOIN_WINDOW_SECONDS",
            "MC_DISCONNECT_GRACE_PERIOD_SECONDS",
            "MC_CLOCK_SKEW_SECONDS",
            "MC_QUIC_MAX_IDLE_TIMEOUT_SECONDS",
            "MC_WEBTRANSPORT_BIND_ADDRESS",
            "MC_GRPC_BIND_ADDRESS",
            "MC_HEALTH_BIND_ADDRESS",
            "MC_REGION",
            "GC_GRPC_URL",
            "OTEL_SAMPLE_RATE",
            "DEPLOYMENT_ENVIRONMENT",
        ] {
            let mut vars = base_vars();
            vars.remove(key);
            match Config::from_vars(&vars) {
                Err(ConfigError::MissingEnvVar(k)) => assert_eq!(k, key),
                other => panic!("{key} unset must refuse boot naming it, got {other:?}"),
            }
        }
    }

    /// The clock skew is bounded by the shared JWT ceiling, fail-loud.
    #[test]
    fn clock_skew_is_bounded_by_the_jwt_ceiling() {
        let ceiling = common::jwt::MAX_CLOCK_SKEW.as_secs();
        let with_skew = |raw: String| {
            let mut vars = base_vars();
            vars.insert("MC_CLOCK_SKEW_SECONDS".to_string(), raw);
            Config::from_vars(&vars)
        };
        assert_eq!(
            with_skew(ceiling.to_string()).unwrap().clock_skew_seconds,
            ceiling
        );
        for bad in [(ceiling + 1).to_string(), "abc".to_string(), String::new()] {
            assert!(
                matches!(with_skew(bad.clone()), Err(ConfigError::InvalidValue(ref m)) if m.contains("MC_CLOCK_SKEW_SECONDS")),
                "MC_CLOCK_SKEW_SECONDS={bad:?} must refuse boot"
            );
        }
    }

    #[test]
    fn join_window_accepts_its_bounds_and_refuses_beyond_them() {
        assert_eq!(with_window("5").unwrap().meeting_join_window_seconds, 5);
        assert_eq!(with_window("10").unwrap().meeting_join_window_seconds, 10);
        assert_eq!(with_window("975").unwrap().meeting_join_window_seconds, 975);
        assert_eq!(with_window("30").unwrap().meeting_join_window_seconds, 30);
        for refused in ["4", "976", "0", "", "abc", "-5", "30s"] {
            assert!(
                matches!(with_window(refused), Err(ConfigError::InvalidValue(_))),
                "MC_MEETING_JOIN_WINDOW_SECONDS={refused:?} must refuse boot"
            );
        }
    }

    /// The grace is capped at the binding-token TTL (security S-1): its
    /// ceiling is accepted, ceiling + 1 refuses boot, 0 is legal.
    #[test]
    fn disconnect_grace_is_capped_at_the_binding_token_ttl() {
        let ceiling = crate::actors::session::BINDING_TOKEN_TTL.as_secs();
        let with_grace = |raw: String| {
            let mut vars = base_vars();
            vars.insert("MC_DISCONNECT_GRACE_PERIOD_SECONDS".to_string(), raw);
            Config::from_vars(&vars)
        };
        assert_eq!(
            with_grace(ceiling.to_string())
                .unwrap()
                .disconnect_grace_period_seconds,
            ceiling
        );
        assert_eq!(
            with_grace("0".to_string())
                .unwrap()
                .disconnect_grace_period_seconds,
            0
        );
        assert!(matches!(
            with_grace((ceiling + 1).to_string()),
            Err(ConfigError::InvalidValue(_))
        ));
    }

    /// Distinct values, so a swapped field or a dropped key is caught.
    #[test]
    fn meeting_timers_carries_each_key_to_its_own_field() {
        let mut vars = base_vars();
        vars.insert(
            "MC_MEETING_JOIN_WINDOW_SECONDS".to_string(),
            "40".to_string(),
        );
        vars.insert(
            "MC_DISCONNECT_GRACE_PERIOD_SECONDS".to_string(),
            "12".to_string(),
        );
        let timers = Config::from_vars(&vars).unwrap().meeting_timers();
        assert_eq!(timers.join_window, Duration::from_secs(40));
        assert_eq!(timers.disconnect_grace, Duration::from_secs(12));
    }

    // =========================================================================
    // QUIC max-idle-timeout config — FAIL-LOUD parse (task #64)
    // =========================================================================

    #[test]
    fn test_quic_max_idle_timeout_custom_value() {
        let mut vars = base_vars();
        vars.insert(
            "MC_QUIC_MAX_IDLE_TIMEOUT_SECONDS".to_string(),
            "7".to_string(),
        );
        let config = Config::from_vars(&vars).expect("Config should load");
        assert_eq!(config.quic_max_idle_timeout_seconds, 7);
    }

    #[test]
    fn test_quic_max_idle_timeout_non_numeric_fails_loud() {
        // A non-numeric value fails fast at load rather than silently reverting
        // to a library default (which would re-introduce unbounded detection).
        let mut vars = base_vars();
        vars.insert(
            "MC_QUIC_MAX_IDLE_TIMEOUT_SECONDS".to_string(),
            "not-a-number".to_string(),
        );
        let result = Config::from_vars(&vars);
        assert!(
            matches!(result, Err(ConfigError::InvalidValue(msg))
                if msg.contains("MC_QUIC_MAX_IDLE_TIMEOUT_SECONDS") && msg.contains("not-a-number")),
            "expected fail-loud error naming the var and echoing the bad value"
        );
    }

    #[test]
    fn test_quic_max_idle_timeout_zero_rejected() {
        // 0 = infinite idle timeout → crash/network-loss departures would never
        // be detected. Must be rejected, not accepted.
        let mut vars = base_vars();
        vars.insert(
            "MC_QUIC_MAX_IDLE_TIMEOUT_SECONDS".to_string(),
            "0".to_string(),
        );
        let result = Config::from_vars(&vars);
        assert!(
            matches!(result, Err(ConfigError::InvalidValue(msg))
                if msg.contains("MC_QUIC_MAX_IDLE_TIMEOUT_SECONDS") && msg.contains("greater than 0")),
            "expected zero to be rejected fail-loud"
        );
    }

    #[test]
    fn test_mc_id_custom_value() {
        let mut vars = base_vars();
        vars.insert("MC_ID".to_string(), "mc-custom-001".to_string());

        let config = Config::from_vars(&vars).expect("Config should load successfully");
        assert_eq!(config.mc_id, "mc-custom-001");
    }

    #[test]
    fn test_from_vars_missing_redis_url() {
        let mut vars = base_vars();
        vars.remove("REDIS_URL");

        let result = Config::from_vars(&vars);
        assert!(matches!(result, Err(ConfigError::MissingEnvVar(v)) if v == "REDIS_URL"));
    }

    #[test]
    fn test_from_vars_missing_binding_token_secret() {
        let mut vars = base_vars();
        vars.remove("MC_BINDING_TOKEN_SECRET");

        let result = Config::from_vars(&vars);
        assert!(
            matches!(result, Err(ConfigError::MissingEnvVar(v)) if v == "MC_BINDING_TOKEN_SECRET")
        );
    }

    #[test]
    fn test_from_vars_missing_ac_endpoint() {
        let mut vars = base_vars();
        vars.remove("AC_ENDPOINT");

        let result = Config::from_vars(&vars);
        assert!(matches!(result, Err(ConfigError::MissingEnvVar(v)) if v == "AC_ENDPOINT"));
    }

    #[test]
    fn test_from_vars_missing_client_assertion_path() {
        let mut vars = base_vars();
        vars.remove("AC_CLIENT_ASSERTION_PATH");

        let result = Config::from_vars(&vars);
        assert!(
            matches!(result, Err(ConfigError::MissingEnvVar(v)) if v == "AC_CLIENT_ASSERTION_PATH")
        );
    }

    #[test]
    fn test_oauth_config_loaded_correctly() {
        let vars = base_vars();
        let config = Config::from_vars(&vars).expect("Config should load successfully");

        assert_eq!(config.ac_endpoint, "https://ac.example.com");
        assert_eq!(
            config.ac_client_assertion_path,
            "/var/run/secrets/ac-service/token"
        );
    }

    #[test]
    fn test_debug_redacts_sensitive_fields() {
        let vars = base_vars();
        let config = Config::from_vars(&vars).expect("Config should load successfully");

        let debug_output = format!("{config:?}");

        // Sensitive fields should be redacted
        assert!(debug_output.contains("[REDACTED]"));
        assert!(!debug_output.contains("redis://"));
        assert!(!debug_output.contains("dGVzdC1zZWNyZXQ"));
        // ac_endpoint and the token PATH are not sensitive
        assert!(debug_output.contains("https://ac.example.com"));
        assert!(debug_output.contains("/var/run/secrets/ac-service/token"));
        // ac_jwks_url is not sensitive
        assert!(debug_output.contains(".well-known/jwks.json"));
    }

    #[test]
    fn test_from_vars_missing_ac_jwks_url() {
        let mut vars = base_vars();
        vars.remove("AC_JWKS_URL");

        let result = Config::from_vars(&vars);
        assert!(matches!(result, Err(ConfigError::MissingEnvVar(v)) if v == "AC_JWKS_URL"));
    }

    #[test]
    fn test_from_vars_invalid_ac_jwks_url_scheme() {
        let mut vars = base_vars();
        vars.insert("AC_JWKS_URL".to_string(), "ftp://bad-scheme".to_string());

        let result = Config::from_vars(&vars);
        assert!(matches!(result, Err(ConfigError::InvalidValue(msg)) if msg.contains("http")));
    }

    #[test]
    fn test_ac_jwks_url_http_allowed() {
        let mut vars = base_vars();
        vars.insert(
            "AC_JWKS_URL".to_string(),
            "http://localhost:8082/.well-known/jwks.json".to_string(),
        );

        let config = Config::from_vars(&vars).expect("http should be allowed for local dev");
        assert_eq!(
            config.ac_jwks_url,
            "http://localhost:8082/.well-known/jwks.json"
        );
    }

    #[test]
    fn test_from_vars_missing_tls_cert_path() {
        let mut vars = base_vars();
        vars.remove("MC_TLS_CERT_PATH");

        let result = Config::from_vars(&vars);
        assert!(matches!(result, Err(ConfigError::MissingEnvVar(v)) if v == "MC_TLS_CERT_PATH"));
    }

    #[test]
    fn test_from_vars_missing_tls_key_path() {
        let mut vars = base_vars();
        vars.remove("MC_TLS_KEY_PATH");

        let result = Config::from_vars(&vars);
        assert!(matches!(result, Err(ConfigError::MissingEnvVar(v)) if v == "MC_TLS_KEY_PATH"));
    }

    #[test]
    fn test_from_vars_tls_cert_path_nonexistent() {
        let mut vars = base_vars();
        vars.insert(
            "MC_TLS_CERT_PATH".to_string(),
            "/nonexistent/cert.pem".to_string(),
        );

        let result = Config::from_vars(&vars);
        assert!(
            matches!(result, Err(ConfigError::InvalidValue(msg)) if msg.contains("does not exist"))
        );
    }

    #[test]
    fn test_from_vars_tls_key_path_nonexistent() {
        let mut vars = base_vars();
        vars.insert(
            "MC_TLS_KEY_PATH".to_string(),
            "/nonexistent/key.pem".to_string(),
        );

        let result = Config::from_vars(&vars);
        assert!(
            matches!(result, Err(ConfigError::InvalidValue(msg)) if msg.contains("does not exist"))
        );
    }

    #[test]
    fn test_tls_config_loaded_correctly() {
        let vars = base_vars();
        let config = Config::from_vars(&vars).expect("Config should load successfully");

        assert_eq!(config.tls_cert_path, "/dev/null");
        assert_eq!(config.tls_key_path, "/dev/null");
    }

    #[test]
    fn test_from_vars_missing_grpc_advertise_address() {
        let mut vars = base_vars();
        vars.remove("MC_GRPC_ADVERTISE_ADDRESS");

        let result = Config::from_vars(&vars);
        assert!(
            matches!(result, Err(ConfigError::MissingEnvVar(v)) if v == "MC_GRPC_ADVERTISE_ADDRESS")
        );
    }

    #[test]
    fn test_from_vars_missing_webtransport_advertise_address() {
        let mut vars = base_vars();
        vars.remove("MC_WEBTRANSPORT_ADVERTISE_ADDRESS");

        let result = Config::from_vars(&vars);
        assert!(
            matches!(result, Err(ConfigError::MissingEnvVar(v)) if v == "MC_WEBTRANSPORT_ADVERTISE_ADDRESS")
        );
    }

    // =========================================================================
    // OpenTelemetry config (R-55) — mirrors AC #25 / GC #26 / MH #27
    // =========================================================================

    #[test]
    fn test_otel_unset_enabled_is_off_and_rate_and_environment_are_taken_verbatim() {
        let config = Config::from_vars(&base_vars()).expect("Config should load");
        assert!(!config.otel_enabled);
        assert_eq!(config.otel_endpoint, "");
        assert!((config.otel_sample_rate - 1.0).abs() < f64::EPSILON);
        assert_eq!(config.environment, "development");
    }

    #[test]
    fn test_otel_enabled_true_with_endpoint() {
        let mut vars = base_vars();
        vars.insert("OTEL_ENABLED".to_string(), "true".to_string());
        vars.insert(
            "OTLP_ENDPOINT".to_string(),
            "https://otel-collector.dark-tower:4317".to_string(),
        );
        let config = Config::from_vars(&vars).expect("Config should load");
        assert!(config.otel_enabled);
        assert_eq!(
            config.otel_endpoint,
            "https://otel-collector.dark-tower:4317"
        );
    }

    #[test]
    fn test_otel_enabled_case_insensitive() {
        // Mirrors AC/GC/MH: parsing is case-insensitive + trimmed, so an
        // operator's `OTEL_ENABLED=TRUE` enables OTel just like elsewhere.
        let mut vars = base_vars();
        vars.insert("OTEL_ENABLED".to_string(), "  TRUE ".to_string());
        vars.insert(
            "OTLP_ENDPOINT".to_string(),
            "https://collector:4317".to_string(),
        );
        let config = Config::from_vars(&vars).expect("Config should load");
        assert!(config.otel_enabled);
    }

    #[test]
    fn test_otel_enabled_invalid_value_rejected() {
        // Mirrors AC/GC/MH: an unrecognized value fails fast at load (carrying
        // the offending value) rather than silently coercing to false — that
        // silent coercion would leave MC's tracing OFF for a value that enables
        // it on the sibling services.
        for bad in ["1", "yes", "on", "enabled"] {
            let mut vars = base_vars();
            vars.insert("OTEL_ENABLED".to_string(), bad.to_string());
            let result = Config::from_vars(&vars);
            assert!(
                matches!(&result, Err(ConfigError::InvalidOtelConfig(msg)) if msg.contains(bad)),
                "OTEL_ENABLED={bad:?} should be rejected with the offending value, got {result:?}"
            );
        }
    }

    #[test]
    fn test_otel_sample_rate_parsed() {
        let mut vars = base_vars();
        vars.insert("OTEL_SAMPLE_RATE".to_string(), "0.25".to_string());
        let config = Config::from_vars(&vars).expect("Config should load");
        assert!((config.otel_sample_rate - 0.25).abs() < f64::EPSILON);
    }

    #[test]
    fn test_otel_sample_rate_non_numeric_rejected() {
        // Mirrors AC/GC/MH: a non-numeric value fails fast at load rather than
        // silently sampling at the default (a prod typo → 100% collector flood).
        // Range validation ([0.0, 1.0]) stays init_otel's job — parse-only here.
        let mut vars = base_vars();
        vars.insert("OTEL_SAMPLE_RATE".to_string(), "not-a-number".to_string());
        let result = Config::from_vars(&vars);
        assert!(
            matches!(result, Err(ConfigError::InvalidOtelConfig(msg)) if msg.contains("OTEL_SAMPLE_RATE"))
        );
    }

    #[test]
    fn test_environment_parsed() {
        let mut vars = base_vars();
        vars.insert(
            "DEPLOYMENT_ENVIRONMENT".to_string(),
            "production".to_string(),
        );
        let config = Config::from_vars(&vars).expect("Config should load");
        assert_eq!(config.environment, "production");
    }

    #[test]
    fn test_otel_config_none_when_disabled() {
        let config = Config::from_vars(&base_vars()).expect("Config should load");
        assert!(config.otel_config().is_none());
    }

    #[test]
    fn test_otel_config_some_when_enabled() {
        let mut vars = base_vars();
        vars.insert("OTEL_ENABLED".to_string(), "true".to_string());
        vars.insert(
            "OTLP_ENDPOINT".to_string(),
            "https://collector:4317".to_string(),
        );
        vars.insert("OTEL_SAMPLE_RATE".to_string(), "0.5".to_string());
        let config = Config::from_vars(&vars).expect("Config should load");
        let otel = config.otel_config().expect("otel_config should be Some");
        assert_eq!(otel.endpoint, "https://collector:4317");
        assert!((otel.sample_rate - 0.5).abs() < f64::EPSILON);
    }

    #[test]
    fn test_otel_enabled_empty_endpoint_fails_fast() {
        let mut vars = base_vars();
        vars.insert("OTEL_ENABLED".to_string(), "true".to_string());
        // OTLP_ENDPOINT deliberately absent → default "".
        let result = Config::from_vars(&vars);
        assert!(
            matches!(result, Err(ConfigError::InvalidOtelConfig(msg)) if msg.contains("OTLP_ENDPOINT"))
        );
    }

    #[test]
    fn test_otel_enabled_whitespace_endpoint_fails_fast() {
        let mut vars = base_vars();
        vars.insert("OTEL_ENABLED".to_string(), "true".to_string());
        vars.insert("OTLP_ENDPOINT".to_string(), "   ".to_string());
        let result = Config::from_vars(&vars);
        assert!(matches!(result, Err(ConfigError::InvalidOtelConfig(_))));
    }

    #[test]
    fn test_otel_disabled_empty_endpoint_ok() {
        // Disabled + empty endpoint is the safe base default — must NOT fail.
        let config = Config::from_vars(&base_vars()).expect("disabled+empty must load");
        assert!(!config.otel_enabled);
        assert!(config.otel_config().is_none());
    }

    #[test]
    fn test_debug_includes_otel_non_secret_fields() {
        let mut vars = base_vars();
        vars.insert("OTEL_ENABLED".to_string(), "true".to_string());
        vars.insert(
            "OTLP_ENDPOINT".to_string(),
            "https://otel-collector.dark-tower:4317".to_string(),
        );
        let config = Config::from_vars(&vars).expect("Config should load");
        let debug_output = format!("{config:?}");
        // OTel fields are non-secret and appear in Debug (mirrors AC/GC/MH).
        assert!(debug_output.contains("otel_enabled"));
        assert!(debug_output.contains("otel-collector.dark-tower:4317"));
        assert!(debug_output.contains("environment"));
    }

    /// ADR-0039 §1: N's boundaries are accepted, and the interval derived from
    /// N is the one `HeartbeatTiming` computes (floor(N/3), minimum 1).
    #[test]
    fn mh_heartbeat_timeout_boundaries_and_derived_interval() {
        for (raw, interval_ms) in [
            ("1", 1),
            ("30000", 10_000),
            ("6000", 2_000),
            ("7000", 2_333),
        ] {
            let mut vars = base_vars();
            vars.insert("MC_MH_HEARTBEAT_TIMEOUT_MS".to_string(), raw.to_string());
            let config = Config::from_vars(&vars).expect(raw);
            assert_eq!(config.mh_heartbeat().interval_ms(), interval_ms, "N={raw}");
        }
    }

    /// ADR-0039 §5: the TTL is accepted at exactly its bounds and refused one
    /// past either bound, or unparseable, with the key named; the refresh
    /// interval is the one derivation (TTL/3).
    #[test]
    fn media_dial_token_ttl_bounds_and_derived_refresh() {
        for (raw, ttl, refresh) in [("60", 60, 20), ("900", 900, 300), ("120", 120, 40)] {
            let mut vars = base_vars();
            vars.insert(
                "MC_MEDIA_DIAL_TOKEN_TTL_SECONDS".to_string(),
                raw.to_string(),
            );
            let config = Config::from_vars(&vars).expect(raw);
            let timing = config.media_dial();
            assert_eq!(
                timing.ttl(),
                std::time::Duration::from_secs(ttl),
                "ttl={raw}"
            );
            assert_eq!(
                timing.refresh_interval(),
                std::time::Duration::from_secs(refresh),
                "ttl={raw}"
            );
        }
        for raw in ["59", "901", "abc", "", "-1", "300.5"] {
            let mut vars = base_vars();
            vars.insert(
                "MC_MEDIA_DIAL_TOKEN_TTL_SECONDS".to_string(),
                raw.to_string(),
            );
            match Config::from_vars(&vars) {
                Err(ConfigError::InvalidValue(msg)) => assert!(
                    msg.contains("MC_MEDIA_DIAL_TOKEN_TTL_SECONDS") && msg.contains("60..=900"),
                    "{raw}: the refusal names the key and range: {msg}"
                ),
                other => panic!("{raw}: expected InvalidValue, got {other:?}"),
            }
        }
    }

    /// Story 4 MC-C: both replacement keys are accepted at their bounds and
    /// refused one past either bound (or unparseable) with the key named; a
    /// backoff cap below the minimum interval refuses boot.
    #[test]
    fn mh_replacement_bounds_and_cap_not_below_minimum() {
        for (min, max) in [("100", "100"), ("60000", "300000"), ("1000", "30000")] {
            let mut vars = base_vars();
            vars.insert(
                "MC_MH_REPLACEMENT_MIN_INTERVAL_MS".to_string(),
                min.to_string(),
            );
            vars.insert(
                "MC_MH_REPLACEMENT_BACKOFF_MAX_MS".to_string(),
                max.to_string(),
            );
            let config = Config::from_vars(&vars).expect(min);
            let timing = config.mh_replacement();
            assert_eq!(timing.min_interval().as_millis().to_string(), min);
            assert_eq!(timing.backoff_max().as_millis().to_string(), max);
        }
        for (key, raw) in [
            ("MC_MH_REPLACEMENT_MIN_INTERVAL_MS", "99"),
            ("MC_MH_REPLACEMENT_MIN_INTERVAL_MS", "60001"),
            ("MC_MH_REPLACEMENT_MIN_INTERVAL_MS", "abc"),
            ("MC_MH_REPLACEMENT_BACKOFF_MAX_MS", "300001"),
            ("MC_MH_REPLACEMENT_BACKOFF_MAX_MS", "999"),
            ("MC_MH_REPLACEMENT_BACKOFF_MAX_MS", ""),
        ] {
            let mut vars = base_vars();
            vars.insert(key.to_string(), raw.to_string());
            match Config::from_vars(&vars) {
                Err(ConfigError::InvalidValue(msg)) => {
                    assert!(msg.contains(key), "{key}={raw}: names the key: {msg}");
                }
                other => panic!("{key}={raw}: expected InvalidValue, got {other:?}"),
            }
        }
    }

    /// Story 4 MC-F: `MC_PLANNED_TRANSFER_MARGIN_MS` is accepted at both
    /// bounds (the consts AND the literal values the task names) and refused
    /// one past either, at zero, and unparseable — with the key named. Absent
    /// is covered by the required-keys test above.
    #[test]
    fn planned_transfer_margin_bounds() {
        assert_eq!(MIN_PLANNED_TRANSFER_MARGIN_MS, 1_000);
        assert_eq!(MAX_PLANNED_TRANSFER_MARGIN_MS, 30_000);
        for ms in [
            MIN_PLANNED_TRANSFER_MARGIN_MS,
            5_000,
            MAX_PLANNED_TRANSFER_MARGIN_MS,
        ] {
            let mut vars = base_vars();
            vars.insert("MC_PLANNED_TRANSFER_MARGIN_MS".to_string(), ms.to_string());
            let config = Config::from_vars(&vars).expect("in range");
            assert_eq!(
                config.planned_transfer().margin(),
                std::time::Duration::from_millis(u64::from(ms))
            );
        }
        for raw in [
            (MIN_PLANNED_TRANSFER_MARGIN_MS - 1).to_string(),
            (MAX_PLANNED_TRANSFER_MARGIN_MS + 1).to_string(),
            "999".to_string(),
            "30001".to_string(),
            "0".to_string(),
            String::new(),
            "abc".to_string(),
        ] {
            let mut vars = base_vars();
            vars.insert("MC_PLANNED_TRANSFER_MARGIN_MS".to_string(), raw.clone());
            match Config::from_vars(&vars) {
                Err(ConfigError::InvalidValue(msg)) => assert!(
                    msg.contains("MC_PLANNED_TRANSFER_MARGIN_MS"),
                    "{raw}: names the key: {msg}"
                ),
                other => panic!("{raw:?}: expected InvalidValue, got {other:?}"),
            }
        }
    }

    /// Story 4 MC-E: the disagreement fraction is accepted in `(0, 1]` (1.0
    /// and the shipped 0.5 included) and refused at 0, -0, below, above 1,
    /// NaN, infinities, an underflow to 0, empty and unparseable — with the
    /// key named; the minimum is accepted at 1 and its max. The values reach
    /// the threshold unchanged.
    #[test]
    fn client_loss_disagreement_bounds() {
        for (fraction, min) in [("1.0", "1"), ("0.5", "3"), ("0.6", "1000")] {
            let mut vars = base_vars();
            vars.insert(
                "MC_CLIENT_LOSS_DISAGREEMENT_FRACTION".to_string(),
                fraction.to_string(),
            );
            vars.insert(
                "MC_CLIENT_LOSS_DISAGREEMENT_MIN_CLIENTS".to_string(),
                min.to_string(),
            );
            let t = Config::from_vars(&vars)
                .expect("in range")
                .client_loss_disagreement();
            assert_eq!(t.fraction().get(), fraction.parse::<f64>().unwrap());
            assert_eq!(t.min_clients().get(), min.parse::<u32>().unwrap());
        }
        for raw in [
            "0", "0.0", "-0.0", "-0.5", "1.0001", "2", "NaN", "nan", "inf", "-inf", "1e-400", "",
            "half",
        ] {
            let mut vars = base_vars();
            vars.insert(
                "MC_CLIENT_LOSS_DISAGREEMENT_FRACTION".to_string(),
                raw.to_string(),
            );
            match Config::from_vars(&vars) {
                Err(ConfigError::InvalidValue(msg)) => assert!(
                    msg.contains("MC_CLIENT_LOSS_DISAGREEMENT_FRACTION"),
                    "{raw}: names the key: {msg}"
                ),
                other => panic!("{raw:?}: expected InvalidValue, got {other:?}"),
            }
        }
        for raw in ["0", "-1", "1001", "", "3.5", "abc"] {
            let mut vars = base_vars();
            vars.insert(
                "MC_CLIENT_LOSS_DISAGREEMENT_MIN_CLIENTS".to_string(),
                raw.to_string(),
            );
            match Config::from_vars(&vars) {
                Err(ConfigError::InvalidValue(msg)) => assert!(
                    msg.contains("MC_CLIENT_LOSS_DISAGREEMENT_MIN_CLIENTS"),
                    "{raw}: names the key: {msg}"
                ),
                other => panic!("{raw:?}: expected InvalidValue, got {other:?}"),
            }
        }
    }
}

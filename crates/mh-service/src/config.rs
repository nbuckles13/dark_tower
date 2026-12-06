//! Media Handler configuration.
//!
//! Configuration is loaded from environment variables. All sensitive
//! fields are redacted in Debug output.
//!
//! ## OAuth Configuration (ADR-0003)
//!
//! MH uses OAuth 2.0 client credentials for authenticating to GC via AC.
//! Required environment variables:
//! - `AC_ENDPOINT`: Authentication Controller endpoint (e.g., `http://localhost:8082`)
//! - `AC_CLIENT_ASSERTION_PATH`: this pod's service account token, its credential to AC

use std::collections::HashMap;
use std::env;
use std::fmt;
use std::time::Duration;
use thiserror::Error;

// Bind addresses, region and the GC URL are REQUIRED (meeting-end safety P2,
// uniform across services): no Rust default, a base `config.env` value and a
// hard ref, so a missing key refuses boot instead of a pod that starts, passes
// readiness and talks to nothing.

// `MH_MAX_STREAMS` is RETIRED (story 2 R-19). There is no read, no default and
// no `Config` field: the value MH advertises to GC in `RegisterMhRequest
// .max_streams` is the DERIVED stream ceiling ([`EgressAdmission::stream_ceiling`]),
// the same field admission enforces and `mh_media_egress_stream_ceiling`
// publishes. The ConfigMap key and both `configMapKeyRef`s survive one deploy
// for `kubectl rollout undo` safety; their removal is scheduled in
// `docs/TODO.md` §Media Path Obligations ("Delete the retired `MH_MAX_STREAMS`").
//
// `media_handlers.max_streams DEFAULT 1000` in the GC schema
// (`migrations/20260124000001_mh_registry.sql`) is an INTENTIONALLY RETAINED,
// UNREACHABLE default: register always binds the derived ceiling, and GC's
// register upsert overwrites the column (`max_streams = EXCLUDED.max_streams`),
// so no row ever keeps 1000. It is not a second encoding of anything MH uses
// and must not be "reconciled" with the ceiling.

/// Default MH instance ID prefix.
pub const DEFAULT_MH_ID_PREFIX: &str = "mh";

/// The largest `MH_MEDIA_DIAL_CLOCK_SKEW_SECONDS` MH boots with (ADR-0039 §5:
/// the skew is "small, about 30 s"; the story bounds it at 60). Inclusive. The
/// one home of the bound: the parse and its message both read it.
pub const MAX_MEDIA_DIAL_CLOCK_SKEW_SECONDS: u64 = 60;

/// `MH_MEDIA_DIAL_CLOCK_SKEW_SECONDS` range, inclusive. 0 is allowed (exact
/// clocks); above the ceiling refuses to boot. Skew is never the fix for clock
/// drift — NTP is.
pub const MEDIA_DIAL_CLOCK_SKEW_SECONDS_RANGE: (u64, u64) = (0, MAX_MEDIA_DIAL_CLOCK_SKEW_SECONDS);

/// `MH_MEETING_OWNER_SILENCE_TIMEOUT_SECONDS` range, inclusive (ADR-0039 §6,
/// user ruling 2026-10-31; story 4 R-11). REQUIRED; outside refuses to boot.
///
/// MH releases a meeting whose OWNING MC has not communicated for this long
/// (`crate::session::owner_silence`). The floor is what makes that safe, and
/// it is checked by the const-assert below rather than per registration (lead
/// ruling): MC's N is at most [`common::config::MH_HEARTBEAT_TIMEOUT_CEILING_MS`]
/// (30 s), so MC's heartbeat interval (N/3) is at most 10 s, and 300 s is at
/// least 30 such intervals — an MC that cannot reach MH for that long has
/// long since declared it dead and moved off.
pub const MEETING_OWNER_SILENCE_TIMEOUT_SECONDS_RANGE: (u64, u64) = (300, 3600);

/// How many of MC's largest heartbeat intervals the owner-silence floor must
/// span (the relationship above, as a number the const-assert reads).
pub const OWNER_SILENCE_MIN_HEARTBEAT_INTERVALS: u64 = 30;

const _: () = assert!(
    MEETING_OWNER_SILENCE_TIMEOUT_SECONDS_RANGE.0 * 1_000
        >= OWNER_SILENCE_MIN_HEARTBEAT_INTERVALS
            * (common::config::MH_HEARTBEAT_TIMEOUT_CEILING_MS as u64 / 3),
    "the owner-silence floor must span >= 30 of MC's largest heartbeat intervals \
     (common::config::MH_HEARTBEAT_TIMEOUT_CEILING_MS / 3)"
);

/// The largest `MH_MAX_PENDING_CONNECTIONS_PER_PARTICIPANT` MH boots with.
/// OUR choice: ADR-0039 §5 says only "a small configured value". 16 still
/// bounds the MH→MC binding-RPC amplification one `(meeting, sub)` can cause,
/// and sits far above the SDK's one live dial per handler ref plus one
/// overlapping redial (the shipped value is 2).
pub const MAX_PENDING_CONNECTIONS_PER_PARTICIPANT_CEILING: u64 = 16;

/// `MH_MAX_PENDING_CONNECTIONS_PER_PARTICIPANT` range, inclusive. 0 refuses to
/// boot: it would decline every dial.
pub const PENDING_CONNECTIONS_PER_PARTICIPANT_RANGE: (u64, u64) =
    (1, MAX_PENDING_CONNECTIONS_PER_PARTICIPANT_CEILING);

// =============================================================================
// Forwarding-policy bounds (ADR-0036 §8 control plane)
// =============================================================================
//
// `RegisterMeetingRequest` carries two unbounded repeated fields. Unbounded
// repeated fields on a control-plane message are an allocation surface, so
// `internal.proto::EgressStream.candidate_sources` requires MH to reject a
// registration exceeding the configured bounds **before building any routing
// table**. `grpc::mh_service` checks them before anything that iterates,
// including duplicate detection — a `HashSet` sized by the attacker-controlled
// repeated field is the allocation the bound exists to prevent, merely moved
// earlier than the routing table.
//
// EVERY BOUND HERE IS RESOURCE EXHAUSTION, NEVER CAPACITY. None is advertised
// to GC and none participates in placement. The capacity figure is the derived
// egress STREAM ceiling ([`EgressAdmission`], below), a different control with a
// different remedy.
//
// All four are REQUIRED reads (story 2 R-22) with no code default: their
// ConfigMap entries in `infra/services/mh-service/config.env` are the single
// home for the numbers, and a required read is what gives `dt-guard env-config`
// rule-1 coverage (it keys on `ConfigError::MissingEnvVar` literals, which a
// defaulted read never emits). Each also has a hard code-level CEILING, because
// a `> 0` check alone lets a fat-fingered value silently re-open the surface the
// bound exists to close, and it would read as configured-on-purpose forever.
// The ceilings live in code, not in a manifest, so the guarantee holds in every
// environment including those with no ConfigMap.

/// Shared consequence clause for the two PRE-ALLOCATION §8 bounds, which fail
/// the same way: both size work done against a caller-controlled repeated field
/// before any routing table exists. One home, because two copies of an
/// operator-facing sentence are what drift.
const PRE_ALLOCATION_CONSEQUENCE: &str =
    "the bound sizes work done against a caller-controlled repeated field before any routing \
     table is built";

/// Hard ceiling for `MH_MAX_EGRESS_STREAMS_PER_MEETING` (per-meeting bound on
/// `RegisterMeetingRequest.egress_streams`).
///
/// 4096 (story 3; was 8192) so that it does not exceed
/// [`MAX_SOURCE_STREAMS_PER_MEETING_CEILING`]: load refuses a source-stream
/// bound below the egress bound, so an egress value above the source ceiling
/// could never be paired with a legal source value — a configuration no
/// operator could fix. The deployed value is far below either.
pub const MAX_EGRESS_STREAMS_PER_MEETING_CEILING: usize = 4_096;

/// Hard ceiling for `MH_MAX_SOURCE_STREAMS_PER_MEETING` (per-meeting bound on
/// `RegisterMeetingRequest.source_streams`, story 3).
///
/// A fat-finger bound on the KEY, on the same footing as the §8 ceilings: a
/// `> 0` check alone would let a copy-pasted huge value silently turn this
/// PRE-ALLOCATION guard back into an attacker-sized allocation.
pub const MAX_SOURCE_STREAMS_PER_MEETING_CEILING: usize = 4_096;

// The pairing tripwire: load refuses `MH_MAX_SOURCE_STREAMS_PER_MEETING <
// MH_MAX_EGRESS_STREAMS_PER_MEETING`
// ([`ConfigError::SourceStreamBoundBelowEgressBound`]), so a source ceiling
// BELOW the egress ceiling would make some egress value MH accepts impossible
// to pair with a legal source value. This fires on the edit that raises one
// ceiling without the other.
const _: () = assert!(
    MAX_SOURCE_STREAMS_PER_MEETING_CEILING >= MAX_EGRESS_STREAMS_PER_MEETING_CEILING,
    "the source-stream ceiling must admit every source value the egress ceiling can require"
);

/// Hard ceiling for `MH_MAX_CANDIDATE_SOURCES_PER_EGRESS` (per-egress-stream
/// bound on `EgressStream.candidate_sources`).
///
/// The field is repeated because audio selection among many speakers must be
/// additive (ADR-0036 §7); story 2 pins exactly one candidate per stream.
pub const MAX_CANDIDATE_SOURCES_PER_EGRESS_CEILING: usize = 256;

/// Hard ceiling for `MH_MAX_TOTAL_EGRESS_EDGES`, the aggregate bound on egress
/// edges across **all** meetings.
///
/// This docstring is the surviving home of the reasoning that previously sat on
/// the deleted `DEFAULT_MAX_TOTAL_EGRESS_EDGES` (moved intact when the read
/// became required, story 2 task 8); `infra/services/mh-service/config.env`
/// and `docs/TODO.md` §Media Path Obligations cite it.
///
/// It also bounds the derived egress stream ceiling from above: MH refuses to
/// start when the ceiling exceeds the configured `MH_MAX_TOTAL_EGRESS_EDGES`
/// ([`ConfigError::EgressStreamCeilingExceedsEdgeBound`]), and this ceiling is
/// asserted below `i32::MAX` because GC stores the advertised value in an
/// `INTEGER` column.
///
/// The two per-meeting bounds above bound *one* meeting; `SessionState` caps
/// no meeting count, so without this the total is per-meeting-bound x
/// unbounded meetings. Before this story a registration entry was three short
/// strings and an `Instant` — an uncapped map of cheap things. This story hangs
/// a routing table off each entry, which is what makes the aggregate MH's
/// problem rather than an inherited one.
///
/// The configured value is sized FAR above expected peak — single-digit
/// *concurrent* meetings in this deployment — so that no plausible
/// instantaneous load approaches it.
///
/// # What this actually bounds: a floor that ratchets unless teardown arrives
///
/// **An ENDED meeting's edges are released only by `EndMeeting`** (story 2
/// R-20): the registering MC's call removes the meeting's routes through
/// `RoutingTable::remove`, which returns its edges to this total. Otherwise
/// headroom is freed only when a still-**live** meeting re-asserts a smaller
/// policy — the per-meeting subtraction makes 5 edges shrinking to 4 install
/// and drop the total by one.
///
/// So the floor still ratchets for every meeting whose MC never COMPLETES
/// `EndMeeting`: an MC that crashes or is killed mid-teardown, whose
/// `EndMeeting` exhausts its retries or reaches an MH predating the RPC, or
/// that is rolled back to a build predating teardown (`docs/TODO.md`, "A
/// meeting whose MC never sends `EndMeeting` is never reclaimed"). That
/// portion is unreclaimable until the pod restarts and rises at the rate such
/// meetings end. "Reaching this means a bug, a leak, or a hostile MC, never
/// growth" was false as first written and is still false for those meetings:
/// uncalled teardown IS a growth path, and a future reader sizing this key
/// would trust the promise.
///
/// The pod degrades **toward** the bound rather than falling off a cliff, which
/// is harder to diagnose than a cliff would be. Already-installed meetings
/// re-assert at an equal generation and short-circuit to `Applied` *before* the
/// cap is tested, so they keep reporting healthy; what fails is every
/// registration that would ADD an edge — a new meeting, or an existing healthy
/// meeting admitting a new participant. Onset is intermittent, clearing when
/// some unrelated meeting happens to shrink or end, and worsening with uptime.
/// Meanwhile `RegisterMeeting` still answers `accepted: true` and GC keeps
/// placing meetings here, because these bounds are resource guards and are
/// deliberately not advertised. Symptom, discriminator and remedy are in
/// `docs/runbooks/mh-incident-response.md` Scenario 27; the never-called
/// residual is tracked in `docs/TODO.md` §Media Path Obligations.
///
/// **Raising the configured value is not the remedy.** It buys time proportional to the
/// rate unreleased meetings accumulate and changes nothing else, because the
/// ceiling is consumed by them at whatever rate they end — independent of
/// concurrent load. Doubling the number doubles time-to-onset and fixes
/// nothing.
///
/// Does NOT bound the number of registered meetings: an empty `egress_streams`
/// set is legal and meaningful, so near-free meetings never trip this. That
/// converse gap is closed by its own bound, `MH_MAX_REGISTERED_MEETINGS`
/// ([`MAX_REGISTERED_MEETINGS_CEILING`]).
pub const MAX_TOTAL_EGRESS_EDGES_CEILING: usize = 1_048_576;

// GC persists the advertised ceiling in `media_handlers.max_streams INTEGER`.
// The derived ceiling is bounded by the configured edge bound, which is bounded
// by this constant — so this assertion is what makes the advertised value
// representable at GC by construction rather than by luck.
const _: () = assert!(
    MAX_TOTAL_EGRESS_EDGES_CEILING as u64 <= i32::MAX as u64,
    "the edge-bound ceiling must fit GC's INTEGER max_streams column"
);

/// Hard ceiling for `MH_MAX_REGISTERED_MEETINGS`, the bound on how many meetings
/// this handler holds registered at once (story 2 R-21).
///
/// A RESOURCE-EXHAUSTION guard, never a capacity figure, and never advertised
/// to GC. It exists because the egress-edge bound is structurally blind to
/// EMPTY meetings: `internal.proto` makes an empty `egress_streams` set legal
/// and meaningful ("forward nothing"), so arbitrarily many near-free
/// registrations would never trip `MH_MAX_TOTAL_EGRESS_EDGES`. `EndMeeting`
/// (R-20) reclaims ended meetings, but it bounds nothing a caller that never
/// ends its meetings creates.
///
/// This ceiling is the fat-finger bound on the KEY, on the same footing as the
/// four §8 ceilings above: a `> 0` check alone would let a copy-pasted value
/// silently disarm the guard. 8x the deployed value; a registration is a
/// length-capped `MeetingRegistration` plus an `Arc<MeetingRoutes>`, so even at
/// the ceiling the map is tens of MB.
///
/// ITS NUMERIC EQUALITY WITH THE DEPLOYED `MH_MAX_TOTAL_EGRESS_EDGES` VALUE IS
/// ACCIDENTAL. Different units — meetings here, egress edges there — and
/// different remedies. Do not fold the two into one constant because they
/// print the same.
///
/// Zero is refused by the shared `parse_bounded` path: a configured 0 would
/// deny every registration while the handler reports healthy.
pub const MAX_REGISTERED_MEETINGS_CEILING: usize = 65_536;

/// ADVISORY lower bound for `MH_MAX_REGISTERED_MEETINGS`: below this MH logs a
/// WARN at startup (it still boots — the value is legal, just implausible).
///
/// Not a refuse-boot floor: a small deployment may genuinely want a small cap.
/// A WARN rather than the INFO the egress-ceiling nudge uses, because that
/// nudge fires on the deployed placeholder by design, whereas this one fires
/// only when someone has lowered a value deployed at 8192 — the cap is
/// cumulative across uptime until reclamation is fenced (see
/// `infra/services/mh-service/config.env`), so a low value is a
/// registration outage waiting for uptime.
pub const REGISTERED_MEETINGS_ADVISORY_MIN: usize = 100;

/// Hard ceiling for `MH_POLICY_APPLY_TIMEOUT_MS` (10 seconds), the bound on
/// awaiting the session actor's config-apply reply.
///
/// The apply is asynchronous relative to the RPC response (ADR-0036 §8), so
/// that await must be bounded: a wedged actor must produce a truthful stale
/// `applied_generation` with `outcome=apply_failed`, never a hung RPC.
///
/// Above ADR-0036 §8's <=10s re-assert cadence the await outlives the interval
/// that would have retried it, so a longer value cannot help and can only pile
/// up in-flight calls.
pub const MAX_POLICY_APPLY_TIMEOUT_MS: u64 = 10_000;

// =============================================================================
// Egress-budget admission (story 2 R-19, R-23; ADR-0036 §11 "Admission control
// is keyed on egress bandwidth, not connection count")
// =============================================================================
//
// A CAPACITY figure — unlike every bound in the section above, which is a
// resource guard. Four REQUIRED keys (`MH_EGRESS_BUDGET_BPS`,
// `MH_STREAM_COST_AUDIO_BPS`, `MH_STREAM_COST_VIDEO_BPS`,
// `MH_EGRESS_REJECTION_RATIO_THRESHOLD`) derive ONE value, the egress STREAM
// ceiling, which is simultaneously:
//   - what MH enforces at stream admission (`session::admission`, hard);
//   - what MH advertises to GC in `RegisterMhRequest.max_streams` (GC's
//     placement filter reads it unchanged and stays SOFT);
//   - what `mh_media_egress_stream_ceiling` publishes;
//   - what the startup log reports.
// All four read [`EgressAdmission::stream_ceiling`], never a re-derivation.
//
// A STREAM ceiling, never a "subscriber ceiling": since story 2 a subscriber
// holds N slots, so one subscriber is N streams.
//
// BITS ON THE KEY, BYTES EVERYWHERE ELSE — a deliberate single conversion. The
// keys are bits per second (the unit operators size links in); MH converts
// ONCE, in `from_vars`, upstream of the enforcement/gauge fork, so nothing
// downstream of load sees bits and `mh_media_egress_budget_bytes_per_second`
// is in bytes (ADR-0011's throughput rule). Both roundings fail CLOSED: the
// budget floors (`bits / 8`) and each cost ceils (`bits.div_ceil(8)`), so the
// conversion can only ever admit FEWER streams than an exact one would. The raw
// bit values are retained on [`EgressAdmission`] for the provenance log line
// ONLY.

/// Egress streams for a meeting of `participants` who each hold
/// `audio_slots` audio and `video_slots` video receive slots, all filled:
/// `P x (N + M)` (story 3; each subscriber's N audio plus M video slots are
/// one egress stream each).
///
/// ANCHOR (DRY): the same formula, in the same shape and with the same
/// parameter meaning, is `required_edges(p, n, m)` in
/// `crates/env-tests/tests/01_mh_deployment_config.rs`, and the Kind budget
/// patch (`infra/kubernetes/overlays/kind/services/mh-service/
/// configmap-egress-budget-patch.yaml`) states it in prose. They cannot share a
/// home: env-tests links no service crate (ADR-0028 black-box layering). The
/// env-test compares the published `mh_media_egress_stream_ceiling_recommended_min`
/// against its own `required_edges` of the same demo constants, so the
/// agreement is CHECKED, not merely anchored.
#[must_use]
pub const fn demo_streams(participants: u64, audio_slots: u64, video_slots: u64) -> u64 {
    participants * (audio_slots + video_slots)
}

/// REFUSE-BOOT floor on the derived egress stream ceiling.
///
/// Requirement: the smallest meeting story 2 defines — two participants, each
/// hearing the other (one audio slot, no video) — must be admissible. A
/// ceiling of 0 is caught loudly elsewhere (GC rejects a zero `max_streams` at
/// register); a ceiling of exactly 1 passes every other validation, boots,
/// gets placed, and then rejects nearly everything it is handed — the
/// black-hole-reporting-healthy shape.
///
/// **A code constant, not a config knob, and never to be lowered to quiet a
/// refusing pod.** The remedy for a refusal is a real `MH_EGRESS_BUDGET_BPS`.
///
/// **Must never merge with [`EGRESS_STREAM_CEILING_RECOMMENDED_MIN`].** They are
/// two different consequences: below THIS, MH refuses to start; below THAT, MH
/// boots, serves and nudges. A deliberately small deployment below the
/// recommended minimum must boot. Asserted below and in the unit tests.
pub const MIN_EGRESS_STREAM_CEILING: u64 = demo_streams(2, 1, 0);

/// Participants in the demo meeting the advisory minimum is sized for (story
/// 3: P = 6, i.e. N + 1 with N = 5).
const DEMO_PARTICIPANTS: u64 = 6;
/// Audio receive slots each demo participant fills (N = 5: everyone else).
const DEMO_AUDIO_SLOTS: u64 = 5;
/// Video receive slots each demo participant fills (M = 4, MC's default video
/// slot cap).
const DEMO_VIDEO_SLOTS: u64 = 4;

/// ADVISORY recommended minimum for the derived egress stream ceiling.
///
/// Requirement: one full see-and-hear meeting at the story-3 demo size
/// (`P x (N + M)` = 6 x (5 + 4)) fits on one handler. It is the same anchor
/// the Kind budget is sized against, so one requirement drives both (see
/// [`demo_streams`] for the sibling encodings).
///
/// **Advisory only.** Nothing enforces or alerts on it — a placeholder budget is
/// a configuration state, not an incident. Below it MH boots, serves, and emits
/// a distinct INFO "configure me" nudge naming `MH_EGRESS_BUDGET_BPS` at
/// startup; it is published as `mh_media_egress_stream_ceiling_recommended_min`
/// (suffix descriptive, deliberately not `_threshold`) for the dashboard
/// comparison and the runbook's first triage step. Never an alert input.
pub const EGRESS_STREAM_CEILING_RECOMMENDED_MIN: u64 =
    demo_streams(DEMO_PARTICIPANTS, DEMO_AUDIO_SLOTS, DEMO_VIDEO_SLOTS);

const _: () = assert!(
    MIN_EGRESS_STREAM_CEILING < EGRESS_STREAM_CEILING_RECOMMENDED_MIN,
    "the refuse-boot floor and the advisory recommended minimum must never merge"
);

// -----------------------------------------------------------------------------
// Derived per-stream egress costs (story 3 R-24; ADR-0036 §11 "derive rather
// than guard")
// -----------------------------------------------------------------------------
//
// cost = MAX_BITRATE_BPS + per-frame overhead bits x FRAME_RATE_HZ, for audio
// and video, from the shared `media-codec-profile`
// (`infra/services/media-codec-profile/profile.env`). The overhead is derived
// from `media-protocol` size constants, never a literal. NO HEADROOM KNOB.
//
// INTERIM: this bitrate-derived model is replaced by the adaptive-capacity
// story (docs/decisions/adr-0036-media-flow.md, "Addendum — Planned Story
// Arc", "Adaptive capacity"). Do not tune it as if it were the long-term
// design.

/// Non-payload bytes on every audio frame: the `SFrame` object's own overhead,
/// the v3 header without the extension region ([`NOMINAL_HEADER_BYTES`]: the
/// 14-byte publisher prefix, the wrapped transmit key, the extension-length
/// field and the relay region), and the Ed25519 signature.
///
/// The ONE enumeration of a frame's non-payload regions in this crate:
/// [`NOMINAL_AUDIO_FRAME_BYTES`] (the datagram-buffer sizing input) is built on
/// it, and both derived costs read it, so a header-layout change moves the
/// buffer sizing and both costs together.
///
/// The wrapped transmit key is unconditional because ADR-0036 §4 carries one
/// on EVERY audio frame. The extension region is excluded (an audio frame
/// carries none; the salience TLV is the video selector input, and at most a
/// few bytes — bitrate-dominated).
pub const AUDIO_FRAME_OVERHEAD_BYTES: usize = media_protocol::frame::SFRAME_OBJECT_OVERHEAD_BYTES
    + NOMINAL_HEADER_BYTES
    + media_protocol::frame::SIGNATURE_SIZE;

/// Non-payload bytes on a video frame: [`AUDIO_FRAME_OVERHEAD_BYTES`] without
/// the wrapped transmit key, which video carries only on the first N frames
/// after a key change (ADR-0036 §4 amendment) and so amortises to zero at the
/// frame rate. The extension region is excluded as for audio — at most a few
/// bytes per frame against a bitrate of hundreds of kbps (bitrate-dominated).
pub const VIDEO_FRAME_OVERHEAD_BYTES: usize =
    AUDIO_FRAME_OVERHEAD_BYTES - media_protocol::frame::WRAPPED_TRANSMIT_KEY_SIZE;

/// Derived per-stream egress cost in BITS per second:
/// `max_bitrate_bps + overhead_bytes x 8 x frame_rate_hz`.
///
/// `None` on overflow (refused at load as an out-of-range profile value, never
/// wrapped into a small cost that would over-admit).
#[must_use]
pub const fn derived_stream_cost_bps(
    max_bitrate_bps: u64,
    frame_rate_hz: u64,
    overhead_bytes: usize,
) -> Option<u64> {
    let overhead = overhead_bytes as u64;
    let Some(per_frame_bits) = overhead.checked_mul(8) else {
        return None;
    };
    let Some(overhead_bps) = per_frame_bits.checked_mul(frame_rate_hz) else {
        return None;
    };
    max_bitrate_bps.checked_add(overhead_bps)
}

/// The audio frame rate MH's compiled datagram buffer is sized for:
/// `1000 / AUDIO_FRAME_DURATION_MS` (50 Hz at 20 ms frames). MH refuses to boot
/// if `MEDIA_AUDIO_FRAME_RATE_HZ` differs (ADR-0036 §11 startup-validation
/// fallback): the buffer is sized in frames of this duration at compile time.
pub const REQUIRED_AUDIO_FRAME_RATE_HZ: u64 = 1000 / AUDIO_FRAME_DURATION_MS as u64;

/// The shared `media-codec-profile` values MH reads (story 3 R-23, R-24).
///
/// Required reads, startup-validated. The minimum keyframe interval is NOT
/// read by MH at all: it is MC-only config (`MC_VIDEO_MIN_KEYFRAME_INTERVAL_MS`
/// in `mc-service-config`, not the profile; story 3 amendment 4), and MH's
/// keyframe requests are event-driven with no MH-side interval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaCodecProfile {
    /// `MEDIA_AUDIO_MAX_BITRATE_BPS`, inside the compiled envelope
    /// `SUPPORTED_AUDIO_BITRATE_FLOOR_BPS..=SUPPORTED_AUDIO_BITRATE_CEILING_BPS`.
    pub audio_max_bitrate_bps: u64,
    /// `MEDIA_AUDIO_FRAME_RATE_HZ`, exactly [`REQUIRED_AUDIO_FRAME_RATE_HZ`].
    pub audio_frame_rate_hz: u64,
    /// `MEDIA_VIDEO_MAX_BITRATE_BPS`, non-zero.
    pub video_max_bitrate_bps: u64,
    /// `MEDIA_VIDEO_FRAME_RATE_HZ`, non-zero.
    pub video_frame_rate_hz: u64,
}

// =============================================================================
// QUIC transport parameters (ADR-0036 §1)
// =============================================================================
//
// PROVENANCE MATTERS AND IS NOT VISIBLE FROM THE STARTUP LOG LINE. `main`'s
// "Configuration loaded successfully" event prints the effective value of every
// setting below, but it cannot say *where* a value came from. There are three
// states, not two, and an operator who wants to change something needs to know
// which one they are in:
//
//   1. ENV-DRIVEN, REQUIRED  — parsed in `from_vars`, supplied by
//      `infra/services/mh-service/config.env` (or, for the termination
//      grace, by the kustomize `replacements:` block writing each instance's
//      own pod spec into its own env). Change the manifest; no release needed.
//   2. COMPILE-TIME CONSTANT — everything in THIS section. Changing one is a
//      code change and a release. They are constants rather than keys because
//      each is either a wire/format invariant, a unit-conversion assumption, or
//      a bound whose correct value is not an operator's decision.
//   3. quinn's own defaults — everything NOT named here or in
//      `build_transport_config`. ADR-0036 §1's complaint is precisely that
//      "the default being adequate is not the same as the default being
//      chosen", so the set in state 3 should only ever shrink.
//
// The env-driven values live on `QuicTransportParams`; the compile-time ones
// live here, deliberately in one place so the distinction is legible at a
// glance rather than reconstructed by grepping `from_vars`.

/// Nominal Opus bitrate assumed when converting the datagram send buffer from
/// frames to bytes.
///
/// # This is a SIZING ASSUMPTION, not knowledge of the media
///
/// MH is opaque to encodings (ADR-0036 §7): it never inspects a payload, never
/// decrypts, and has no codec dependency. This constant exists for exactly one
/// reason — ADR-0036 §1 mandates that the datagram send buffer be *expressed
/// and documented in frames of audio*, while `quinn::TransportConfig` takes
/// bytes. It is a unit conversion and nothing else. Nothing on any forwarding
/// path may read it.
///
/// # Why the SDK's FLOOR, and not its ceiling
///
/// **MH sizes this against the LOWEST bitrate the SDK may emit, not the
/// highest.** This is counter-intuitive and it was got backwards twice during
/// this change's review, so it is stated as a rule rather than left to be
/// re-derived:
///
/// `datagram_send_buffer_size` is a **latency ceiling**, not a capacity
/// guarantee. ADR-0036 §1's complaint about quinn's 1 MiB default is that it
/// holds *too much* — "≈93 seconds of queued audio ... before the oldest is
/// silently discarded. A realtime path must prefer loss to unbounded latency."
/// Frames held equals `buffer_bytes / actual_frame_bytes`, so held latency is
/// maximised by the **smallest** real frame. Sizing at the top of the SDK's
/// range would loosen the bound on exactly the traffic §1's own worked example
/// describes:
///
/// | sized at | traffic at 32 kbps | traffic at 48 kbps |
/// |---|---|---|
/// | 32 kbps (240 B) | 32 frames, 640 ms | 27 frames, 540 ms |
/// | 48 kbps (280 B) | **37 frames, 740 ms** | 32 frames, 640 ms |
///
/// So: if the SDK's bitrate **floor** ever drops below this value, this
/// constant must drop with it. A rise in the SDK's *ceiling* does not affect
/// it. Story task 19 lands the SDK encoder config (a configured VBR range,
/// 32–48 kbps); this is deliberately **not** an `ANCHOR (DRY):` on it, because
/// MH and the SDK do not hold one value — they stand in an inequality, and an
/// anchor would claim a lock that cannot be checked. See `docs/TODO.md`.
///
/// # What the operator-facing budget actually means at each end of the range
///
/// `MH_DATAGRAM_BUFFER_AUDIO_FRAMES = 32` therefore means **32 frames (640 ms)
/// at the 32 kbps floor and ≥27 frames (~540 ms) at the 48 kbps ceiling** — a
/// budget that holds *at most* what it says at every bitrate in the range,
/// rather than a point value that is exactly true only at one end. Stated as
/// both endpoints because no single frame count is true across a range, and a
/// budget that lies at one end is the residue this whole derivation exists to
/// remove.
///
/// Sourced from ADR-0036 §3's worked figure, "an 80-byte Opus frame
/// (32 kbps, 20 ms)".
pub const NOMINAL_AUDIO_BITRATE_BPS: usize = SUPPORTED_AUDIO_BITRATE_FLOOR_BPS;

/// Bottom of the audio bitrate range MH must cover (story task 19's configured
/// VBR range is 32–48 kbps). **This is the sizing input**, per the
/// latency-ceiling argument on [`NOMINAL_AUDIO_BITRATE_BPS`].
const SUPPORTED_AUDIO_BITRATE_FLOOR_BPS: usize = 32_000;

/// Top of the audio bitrate range MH must cover. Present so the range is
/// visible and so the compile-time pin below it has something to be
/// wrong against — deliberately **not** the sizing input.
const SUPPORTED_AUDIO_BITRATE_CEILING_BPS: usize = 48_000;

/// Compile-time pin: the buffer must be sized at the bitrate range's **floor**.
///
/// This exists because sizing it at the *ceiling* is the mistake that was
/// actually made — proposed, ruled for, and reversed — during this change's
/// review, by three readers who had each read ADR-0036 §1's row. A byte-level
/// assertion cannot catch it: 32 × 240 = 7,680 and 32 × 280 = 8,960 both look
/// like plausible buffer sizes. What separates them is *held frames at the
/// smallest real frame* — 32 versus 37 — i.e. whether the latency ceiling holds.
///
/// So the assertion is written so that its failure mode reads "NOMINAL got
/// sized at the ceiling", not merely "a number changed".
const _: () = assert!(
    NOMINAL_AUDIO_BITRATE_BPS <= SUPPORTED_AUDIO_BITRATE_FLOOR_BPS
        && SUPPORTED_AUDIO_BITRATE_FLOOR_BPS <= SUPPORTED_AUDIO_BITRATE_CEILING_BPS,
    "NOMINAL_AUDIO_BITRATE_BPS must be the FLOOR of the supported bitrate range, not its ceiling: \
     the datagram send buffer is a latency ceiling, so worst-case queued frames are set by the \
     SMALLEST frame (ADR-0036 §1, prefer loss to unbounded latency)"
);

/// Audio frame duration assumed by the frames↔bytes conversion, in
/// milliseconds (ADR-0036 §1, §5: one Opus frame per datagram, 20 ms frames).
pub const AUDIO_FRAME_DURATION_MS: usize = 20;

/// Nominal Opus payload for one 20 ms frame, in bytes.
///
/// Derived, not typed: `bitrate_bps × duration_ms / (8 bits × 1000 ms)`.
pub const NOMINAL_OPUS_PAYLOAD_BYTES: usize =
    NOMINAL_AUDIO_BITRATE_BPS * AUDIO_FRAME_DURATION_MS / (8 * 1000);

/// Non-payload bytes on a nominal v3 audio frame: the whole header **except**
/// the extension region, which a nominal audio frame does not carry.
///
/// Every term is imported from `media-protocol`; the only thing enumerated here
/// is *which regions are present*, and the compile-time pin below it
/// pins that enumeration against the crate's own composition so a frame-header
/// layout change breaks the build instead of silently resizing a live buffer.
///
/// The extension region is excluded because the TLV registry's salience entry
/// is the ADR-0036 §7 *video* selector input; an audio frame carries no
/// extension. The two-byte extension **length** field is present regardless —
/// `media_protocol::codec` requires it even when the region is empty.
const NOMINAL_HEADER_BYTES: usize = media_protocol::frame::PUBLISHER_FIXED_PREFIX_SIZE
    + media_protocol::frame::WRAPPED_TRANSMIT_KEY_SIZE
    + media_protocol::frame::EXT_LENGTH_FIELD_SIZE
    + media_protocol::frame::RELAY_REGION_SIZE;

/// Compile-time pin: [`NOMINAL_HEADER_BYTES`] must equal `media-protocol`'s own
/// maximum header composition minus the extension region.
///
/// The duplicated knowledge is **the set of regions a v3 header is made of**,
/// not their widths — the widths are imported above and track automatically. A
/// sixth region added to the frame header would update `MAX_HEADER_BYTES` and silently
/// miss the local enumeration, which would under-size the datagram buffer *and*
/// feed a stale premise into the egress-queue-binds-first startup validation.
/// Same idiom as the `media_protocol` width pins in [`crate::routing`].
const _: () = assert!(
    NOMINAL_HEADER_BYTES
        == media_protocol::frame::MAX_HEADER_BYTES - media_protocol::frame::MAX_EXT_BYTES,
    "the frame header gained or lost a region: NOMINAL_HEADER_BYTES must track MAX_HEADER_BYTES"
);

/// Full on-wire size of one nominal v3 audio frame, in bytes.
///
/// Nominal Opus payload + the `SFrame` object's own overhead + the v3 header
/// (14-byte publisher prefix, wrapped transmit key, extension-length field, relay
/// region) + the trailing Ed25519 signature. Every term but the payload comes
/// from `media-protocol`.
///
/// The wrapped transmit key is unconditional here because ADR-0036 §4 carries a
/// wrapped key on **every** audio frame, not just the first of a group.
///
/// # This is NOT `media_protocol::frame::MAX_PAYLOAD_BYTES`, and the two can never converge
///
/// They differ in *kind*, not merely in value. `MAX_PAYLOAD_BYTES` is a
/// **wire-format** constant — its own docstring says "a wire-format constant,
/// not an operational knob" — enforced before any allocation, and it is the
/// ADR-0036 §2 ingress denial-of-service guard. This is an **operational
/// sizing input with no enforcement role whatsoever**. Two constants, two jobs.
/// Using `MAX_PAYLOAD_BYTES` here would give a 32 MiB per-connection send
/// buffer and defeat §1's prefer-loss-to-latency purpose by four orders of
/// magnitude; using the bare Opus payload would undersize it ~2.9×.
///
/// # Convention: NOMINAL case, in contrast to [`MIN_DATAGRAM_RECEIVE_BUFFER_BYTES`]
///
/// This constant and the datagram-receive floor derive from overlapping
/// `media-protocol` components under **opposite** conventions, which a reader
/// cannot detect from either one alone:
///
/// - **`NOMINAL_AUDIO_FRAME_BYTES` (here): nominal case**, excluding the
///   extension region. It must reflect the *typical* frame — a conservative
///   error merely wastes buffer.
/// - **`MIN_DATAGRAM_RECEIVE_BUFFER_BYTES`: maximum case**, using
///   `MAX_HEADER_BYTES` (extensions included) and Opus's packet cap. It must
///   clear the *largest frame the codec can legitimately emit* — a permissive
///   error silently breaks a real publisher.
///
/// Opposite directions of harm, hence opposite conventions. Do not unify them.
///
/// # Relationship to ADR-0036 §1's "~225-byte on-wire audio frame"
///
/// §1 quotes ~225 B and computes quinn's 1 MiB default as ≈93 s of queued
/// audio. This constant sums the tree's own size components and lands at 240 B
/// (so the same default is ≈87.4 s; header v3's 4-byte `gop_counter` is part
/// of that sum). The ADR's figure is written with a `~` and
/// is an approximation of this same derivation, not a competing number — the
/// chain is one chain (§3's "80-byte Opus frame (32 kbps, 20 ms)" is the
/// payload term here). Recorded so the 15-byte delta reads as rounding rather
/// than as a defect in either place.
pub const NOMINAL_AUDIO_FRAME_BYTES: usize =
    NOMINAL_OPUS_PAYLOAD_BYTES + AUDIO_FRAME_OVERHEAD_BYTES;

/// Bound on MH's own application-level per-connection egress queue, in frames.
///
/// ADR-0036 §1: "The application-level egress queue bound must trip **before**
/// the transport ceiling, so back-pressure is observable in our code rather
/// than inside quinn." quinn's overflow behaviour on the datagram send buffer
/// is to silently evict the oldest datagram, which emits a trace and nothing
/// countable; MH's own queue refusal is countable by construction. That
/// ordering is enforced at startup — see [`ConfigError::EgressQueueDoesNotBindFirst`].
///
/// A compile-time constant rather than an env var: no manifest supplies it, and
/// a newly-required variable with no manifest is a deploy-time `CrashLoop`.
/// `infra/services/mh-service/config.env` documents this value to operators
/// as the bound `MH_DATAGRAM_BUFFER_AUDIO_FRAMES` must sit strictly above.
///
/// The queue itself lands with the forward path (story task 16). This value is
/// live today as the left-hand side of that startup validation.
pub const EGRESS_QUEUE_FRAMES: usize = 8;

/// Bound on MH's own per-connection **ingress** datagram queue, in frames.
///
/// ADR-0036 §11's ingress denial-of-service caps: "a bounded datagram queue
/// with drop-oldest". Same ring type as the egress queue
/// ([`crate::media::queue::BoundedDropOldest`]) with the opposite direction, so
/// the two are one structure used twice rather than two hand-rolled rings.
///
/// A compile-time constant for the same reason [`EGRESS_QUEUE_FRAMES`] is: no
/// manifest supplies it, and a newly-*required* env var with no manifest key is
/// a deploy-time `CrashLoop`. It is deliberately **not** shared with
/// [`EGRESS_QUEUE_FRAMES`]: the egress bound is fixed by the ADR-0036 §1
/// ordering relationship against `MH_DATAGRAM_BUFFER_AUDIO_FRAMES` and is
/// startup-validated ([`ConfigError::EgressQueueDoesNotBindFirst`]), while this
/// one answers a different question — how much scheduling jitter between the
/// receive loop and the forward loop MH absorbs before shedding. Collapsing
/// them into one constant would make the §1 validation start constraining a
/// value it has nothing to say about.
///
/// Sized as one 20 ms audio frame per queued slot: 16 frames is ~320 ms of
/// ingest backlog, which is far beyond any healthy scheduling gap and still a
/// latency ceiling rather than a buffer.
pub const INGRESS_QUEUE_FRAMES: usize = 16;

/// Upper bound on the random delay inserted before closing a connection whose
/// media session was declined because **MC was unreachable**, in milliseconds.
///
/// # A herd control, not a timeout — deleting it looks free and is not
///
/// `NotifyParticipantConnected` is a blocking precondition for a media session,
/// so an MC outage closes every connecting client. Every one of them reconnects,
/// and they arrive in a wave: a synchronized reconnect herd against the service
/// that is already the bottleneck. This spreads the arrival edge of that wave.
///
/// **It applies to the MC-unreachable arm ONLY.** The other decline arms are
/// MC's *answer* — MC is reachable and said no — where retrying is pointless
/// and an immediate, terminal close is correct. Jitter there would be latency
/// with no benefit.
///
/// **Jitter is not the fix, and must not be read as one.** It acts on the wave's
/// *phase*; what bounds its *rate* is (a) the MC client's existing ~48 s retry
/// budget, which functions as an accidental rate limiter and is deliberately NOT
/// shortened (`docs/runbooks/mh-deployment.md`), and (b) a client that can tell
/// a retryable close from a terminal one and back off. MH now sends that
/// distinction (`MC_UNAVAILABLE`, ADR-0039 §7); the client acts on it from story
/// task C1. Shortening the retry budget before that client half lands converts
/// a contained outage into a herd; the two are one decision.
pub const MC_UNAVAILABLE_CLOSE_JITTER_MAX_MS: u64 = 2_000;

/// How long MH waits, after sending a WebTransport session close with a code
/// (ADR-0039 §7), for the peer to react before it closes QUIC itself.
///
/// # Why one second
///
/// The capsule is a single small frame; a peer that received it reacts within
/// about one round trip, and the wait ends as soon as it does. The bound only
/// matters for a peer that never reacts (or a capsule lost under heavy loss),
/// and for that peer it is pure cost: the session keeps its `MH_MAX_CONNECTIONS`
/// slot until the wait ends, on every coded close — across an `EndMeeting`
/// fan-out, and on top of the ~48 s MC-unavailable hold during an MC outage. One
/// second is several generous RTTs and still small against those. A capsule
/// still unacknowledged at the bound is discarded by the QUIC close and the
/// client sees transport loss, which it handles safely.
///
/// Compile-time, not config (no new key): it is a protocol-mechanics bound, and
/// it must stay strictly below [`SHUTDOWN_MARGIN_SECONDS`] so the first coded
/// close under SIGTERM (MH-3's drain-deadline shed) cannot push past grace —
/// asserted below.
pub const CLOSE_SESSION_LINGER: Duration = Duration::from_secs(1);

/// Maximum queued-audio latency the datagram send buffer may be configured to
/// hold, in milliseconds. Sole input to
/// [`MAX_DATAGRAM_BUFFER_AUDIO_FRAMES_CEILING`].
///
/// Expressed as a latency rather than a frame count because latency is the
/// quantity ADR-0036 §1 actually bounds ("a realtime path must prefer loss to
/// unbounded latency"), so the refusal message can say what it is protecting
/// instead of quoting a number nobody can evaluate.
///
/// 3 s is ~4.7x the deployed operating point of 640 ms — generous room to tune —
/// while remaining far beyond any value a realtime audio path would choose. A
/// configuration at or above it is a typo, not a decision.
pub const MAX_DATAGRAM_BUFFER_LATENCY_MS: usize = 3_000;

/// Hard ceiling for `MH_DATAGRAM_BUFFER_AUDIO_FRAMES`, in frames.
///
/// **Derived, not typed**: `MAX_DATAGRAM_BUFFER_LATENCY_MS / AUDIO_FRAME_DURATION_MS`.
///
/// # Why `> 0` is not enough here, in this file above all
///
/// The rule is already stated for the ADR-0036 §8 bounds in this same module:
/// *"a `> 0` check alone lets a fat-fingered value silently re-open the surface
/// the bound exists to close, and it would read as configured-on-purpose
/// forever."* This variable needs it more than any of those, for three reasons
/// that compound:
///
/// 1. **It multiplies into memory twice.** `frames x NOMINAL_AUDIO_FRAME_BYTES`
///    is a per-connection allocation, then multiplied again by
///    `MH_MAX_CONNECTIONS`. A two-zero typo (`3200`) is ~377 MB against a 1 Gi
///    limit and **boots clean, reporting healthy**; a three-zero typo (`32000`)
///    is ~3.8 GB and triggers an `OOMKill` — which is `SIGKILL`, and therefore
///    voids the drain window derived in this same file. That second-order chain
///    is the one [`CONNECTION_RECEIVE_WINDOW_BYTES`] flags as easy to miss.
/// 2. **The multiply wraps silently in release.** The workspace sets no
///    `overflow-checks` in `[profile.release]`, so a value at or above
///    `usize::MAX / NOMINAL_AUDIO_FRAME_BYTES` yields an arbitrary *small*
///    buffer with no error at all.
/// 3. **The sharpest reason does not need a typo to be large.** quinn's
///    unchosen 1 MiB default is ~4,443 frames, i.e. ~89 s of queued audio. Any
///    configured value above that is **strictly worse than the default this
///    task exists to replace** — and the egress-queue validation alone would
///    accept it. A validation that permits configuring a state worse than the
///    thing it was written to eliminate is not a bound.
pub const MAX_DATAGRAM_BUFFER_AUDIO_FRAMES_CEILING: usize =
    MAX_DATAGRAM_BUFFER_LATENCY_MS / AUDIO_FRAME_DURATION_MS;

/// quinn's own default `max_concurrent_uni_streams`
/// (`quinn-proto-0.11.17/src/config/transport.rs`, `100u32.into()`).
///
/// Named rather than inlined because it is the *reason* for the ceiling below,
/// not merely its value.
pub const QUINN_DEFAULT_MAX_CONCURRENT_UNI_STREAMS: u32 = 100;

/// Hard ceiling for `MH_MAX_CONCURRENT_UNI_STREAMS`.
///
/// **Derived from the declaration's own purpose rather than chosen.**
/// ADR-0036 §1 requires this bound be declared because "a bound has to be
/// declared to be assertable and the default being adequate is not the same as
/// the default being chosen", and
/// `infra/services/mh-service/config.env` justifies the deployed `64` as
/// "sitting below quinn's unchosen default of 100, so the ceiling is
/// demonstrably ours".
///
/// Above quinn's default the declaration stops tightening anything: MH would be
/// *loosening* a limit it went to the trouble of declaring, and the stated
/// justification for declaring it would be false. Equal to the default is still
/// a choice and is allowed; above it is not a tuning decision.
pub const MAX_CONCURRENT_UNI_STREAMS_CEILING: u32 = QUINN_DEFAULT_MAX_CONCURRENT_UNI_STREAMS;

/// `MH_MAX_IDLE_TIMEOUT_MS` range, inclusive: MH's QUIC `max_idle_timeout`
/// (ADR-0039 §7, story 4 R-21). REQUIRED; outside refuses to boot.
///
/// The idle timeout is how a client notices a SILENTLY dead MH: with no
/// app-level keepalive, `WebTransport.closed` fires once nothing has arrived
/// for this long. It is sized ≈ MC's heartbeat timeout N
/// (`MC_MH_HEARTBEAT_TIMEOUT_MS`), because the client-loss evidence MC
/// counts at a Dead declaration is interpretable only when the two are about
/// equal (ADR-0039 §8; both are published as config gauges).
///
/// - **Cap** = the largest legal N
///   ([`common::config::MH_HEARTBEAT_TIMEOUT_CEILING_MS`]): "≈ N" never needs
///   more, and an unbounded value would let dead peers hold connection and
///   egress state indefinitely. It is also the retired compile-time constant
///   (30 s), so no deployment is pushed past the old behaviour.
/// - **Floor** = 1 s, our choice (the ADR says only "about 3-6 s"): below it
///   a single RTT spike would idle out healthy sessions. Zero is out of range
///   on purpose — in QUIC a zero idle timeout means NONE.
///
/// Validated together with `MH_KEEPALIVE_INTERVAL_MS` by
/// [`MIN_KEEPALIVE_TO_IDLE_RATIO`].
pub const MAX_IDLE_TIMEOUT_MS_RANGE: (u64, u64) = (
    1_000,
    common::config::MH_HEARTBEAT_TIMEOUT_CEILING_MS as u64,
);

/// Minimum ratio of `MH_MAX_IDLE_TIMEOUT_MS` to `MH_KEEPALIVE_INTERVAL_MS` —
/// i.e. how many keepalives must fit inside one idle timeout.
///
/// At 3, a single lost keepalive still leaves two more before the peer times
/// out. At 2 a single loss sits at the edge of the timeout. Enforced at startup
/// by [`ConfigError::KeepaliveTooLarge`].
///
/// # The deployed pair sits EXACTLY on this boundary — there is no margin here
///
/// `infra/services/mh-service/config.env` ships `MH_MAX_IDLE_TIMEOUT_MS=6000`
/// and `MH_KEEPALIVE_INTERVAL_MS=2000`: 6000 / 3 = **exactly 2000**. The check
/// is `>`, so the shipped pair passes with **zero headroom** — a chosen 1:3
/// ratio is what boundary-exact looks like — which makes the two KEYS a **live
/// wall, not a margin**: lowering the idle timeout, or raising this ratio,
/// without lowering the keepalive in the same change **sends every MH into
/// `CrashLoopBackOff`**. The keepalive also moves the browser's first-redial
/// floor (`MH_KEEPALIVE_FLOOR_MS`, guard-pinned equal). A unit test parses the
/// real `config.env` so a broken pair fails at Layer 4, not at deploy.
pub const MIN_KEEPALIVE_TO_IDLE_RATIO: u64 = 3;

/// Connection-level receive window, in bytes.
///
/// # This is an admission bound, and without it `MH_MAX_CONNECTIONS` is theatre
///
/// quinn-proto leaves `receive_window` at `VarInt::MAX` — unbounded — and
/// ADR-0036's Context records that MH has no `accept_uni` loop, so incoming
/// stream data is never read and the windows fill and stay filled: the worst
/// case is the *ordinary* case, not a tail. Undeclared, the per-connection
/// adversarial receive ceiling is ~206 MB against this pod's 1 Gi limit, i.e.
/// roughly five hostile connections rather than the configured 500. Lowering
/// the connection count would not have fixed it; declaring flow control does.
///
/// Second-order consequence, because it is the one that is easy to miss: an
/// `OOMKill` is `SIGKILL` and bypasses `terminationGracePeriodSeconds` entirely,
/// so an undeclared receive window voids the drain window derived in this same
/// file under exactly the adversarial condition where it would matter most.
///
/// # Corrected arithmetic — THIS SUPERSEDES the `MH_MAX_CONNECTIONS` memory comment in `infra/services/mh-service/config.env`
///
/// That comment states the declared receive side drops the ceiling to
/// "~263 KB". It has **two independent defects, pointing in opposite
/// directions**, stated separately rather than netted so that whoever revisits
/// memory headroom (story 2's egress-budget work) does not inherit a figure
/// that is right by coincidence:
///
/// 1. **`stream_receive_window` was double-counted.** It is bounded *by* the
///    connection receive window, not additive to it, so the connection window
///    is the only stream-side term.
/// 2. **`crypto_buffer_size` was omitted.** quinn defaults it to 16 KiB and MH
///    does not declare it (handshake-scoped, not named by ADR-0036 §1, and
///    16 KiB × 500 ≈ 8 MB is immaterial against 1 Gi — so it stays inherited,
///    but it is part of the ceiling and belongs in the arithmetic).
///
/// Corrected per-connection ceiling with the values in this file:
/// `256 KiB (receive_window) + 2 KiB (datagram_receive_buffer_size)` = **~264 KB**,
/// or **~281 KB** including the inherited 16 KiB crypto buffer. At
/// `MH_MAX_CONNECTIONS = 500` that is ~132 MB (~13%) or ~140 MB (~13.7%) of the
/// pod's 1 Gi limit. The `ConfigMap`'s *conclusion* — that 500 is memory-derived
/// at roughly 13% of the limit — survives both figures unchanged, which is why
/// that file was left alone rather than amended for a tilde-qualified delta.
/// **Where the two disagree, this docstring is correct.**
///
/// **Third term, and the only OPERATOR-TUNABLE one: the datagram SEND buffer.**
/// `MH_DATAGRAM_BUFFER_AUDIO_FRAMES x NOMINAL_AUDIO_FRAME_BYTES` is also a
/// per-connection allocation ceiling — at the deployed 32 frames, 7,680 B, which
/// is ~3% of the ~264 KB above and does not move the ~13% conclusion. It is
/// listed anyway, and listed last, precisely because it is the term an operator
/// can change: a ledger that omits the only tunable term cannot show whoever
/// inherits it (story 2's egress-budget work) the effect of the one value they
/// are able to move. That is the same defect this docstring exists to correct in
/// `config.env` — an incomplete base someone else re-derives from — and
/// omitting it here while correcting it there would be the narrower version of
/// the same mistake. Bounded above by
/// [`MAX_DATAGRAM_BUFFER_AUDIO_FRAMES_CEILING`], so its worst case is
/// `150 x 240 B` = ~36 KB per connection, ~18 MB across 500.
///
/// **Superseded as the memory statement (story 3 MH-A2).** The per-connection
/// terms are now summed ONCE, executably, by [`per_connection_memory_bound_bytes`]
/// — which adds the declared [`CONNECTION_SEND_WINDOW_BYTES`] (512 KiB, the
/// dominant term) to the receive window, datagram receive buffer and datagram
/// send buffer above — and the whole pod is checked at boot by
/// [`check_pod_memory`] against `MH_POD_MEMORY_LIMIT_BYTES`. The ledger above
/// is kept for its reasoning; the "~13%" conclusion no longer holds. With the
/// send term, `MH_MAX_CONNECTIONS = 500` uses ~400 MB of the 537 MB the check
/// allows at a 1 GiB limit, so `MH_MAX_CONNECTIONS` has roughly 1.3x headroom
/// before MH refuses to boot — that, not the old 13%, is now the binding
/// constraint on raising it.
pub const CONNECTION_RECEIVE_WINDOW_BYTES: u32 = 256 * 1024;

/// Connection-level SEND window, in bytes: the most stream data quinn holds
/// written-but-unacknowledged per connection (`TransportConfig::send_window`).
///
/// # Declared, because undeclared it sat UNDER the backlog cap
///
/// quinn defaults it to `8 x STREAM_RWND` = 10 MB per connection. With
/// stream-per-group video egress (story 3 MH-A2) that is where a slow
/// subscriber's data would pile up: MH's own per-destination backlog
/// (`MH_EGRESS_STREAM_BACKLOG_BYTES`) only fills once `write_all` stops
/// accepting, so with 10 MB beneath it the cap would never trip and the boot
/// memory check would certify nothing (~5 GB across 500 connections against a
/// 1 GiB pod). ADR-0036 §1: "a bound has to be declared to be assertable".
///
/// # Its throughput consequence
///
/// It caps unacknowledged egress per connection at 512 KiB per RTT — about
/// 21 Mbit/s at 200 ms, ~42 Mbit/s at 100 ms. The worst-case per-subscriber
/// downlink is `video slots x MEDIA_VIDEO_MAX_BITRATE_BPS + audio`: at story 3's
/// defaults (4 video slots x 800 kbit/s + 8 x 48 kbit/s audio) ~3.6 Mbit/s,
/// comfortably inside. Whoever raises the video bitrate or the slot cap must
/// check this line: it is in the path, and datagram audio does not draw on it.
pub const CONNECTION_SEND_WINDOW_BYTES: u32 = 512 * 1024;

/// The fraction of `MH_POD_MEMORY_LIMIT_BYTES` the bounded media buffers may
/// claim at boot, as `(numerator, denominator)`: one half.
///
/// The other half is deliberate slack for everything the check does not
/// enumerate: the process itself (tokio, TLS, gRPC, the routing snapshot),
/// allocator fragmentation, quinn's per-connection state and inherited 16 KiB
/// crypto buffer, MH's bounded datagram queues, and the receive-buffer
/// RETENTION overhang. That last one, stated as a figure: a payload chunk held
/// uncopied pins its quinn receive batch (up to ~64 GRO segments x ~1.5 KB =
/// ~96 KB), and `crate::media::downlink` holds at most one such chunk per
/// downlink, two downlinks per edge — so 2 x stream ceiling x ~96 KB: ~19 MB at
/// Kind's ceiling of ~99, ~2.3 MB at the base ceiling of 12. The ingress
/// "chunk in flight" is bounded the same way: 64 streams x one chunk x one
/// batch per connection is a TRANSIENT (the chunk is forwarded or copied
/// before the next read). Both sit well inside the half.
pub const MEMORY_CHECK_FRACTION: (u64, u64) = (1, 2);

/// Bounds for `MH_STREAM_OPENS_PER_CONNECTION_PER_SEC` (story 3 R-23).
pub const STREAM_OPENS_PER_SEC_RANGE: (u64, u64) = (1, 100);
/// Bounds for `MH_EGRESS_STREAM_BACKLOG_BYTES` (story 3 R-23).
pub const EGRESS_STREAM_BACKLOG_BYTES_RANGE: (u64, u64) = (16_384, 4_194_304);
/// The largest per-destination backlog any configuration can hold — the
/// never-binding value for tests that are not about the stream path. Derived
/// from the range: one source of truth.
#[expect(
    clippy::cast_possible_truncation,
    reason = "4 MiB fits usize on every supported (>= 32-bit) target"
)]
pub const MAX_EGRESS_STREAM_BACKLOG_BYTES: usize = EGRESS_STREAM_BACKLOG_BYTES_RANGE.1 as usize;

/// How much real memory one byte of charged backlog can occupy: 2.
///
/// `crate::media::downlink` charges the bytes it queues. Headers are exact
/// allocations and uncopied chunks are bounded separately (one per downlink,
/// see [`MEMORY_CHECK_FRACTION`]); the coalescing buffer a backlogged
/// destination copies into is a `BytesMut`, whose growth doubles capacity, so
/// it can hold at most 2x the bytes charged against it before the writer takes
/// it whole. The boot memory check multiplies the backlog term by this factor
/// so it asserts the real worst case, not the charge.
pub const BACKLOG_ALLOCATION_FACTOR: u64 = 2;
/// Bounds for `MH_STREAM_MID_FRAME_STALL_MS` (story 3 R-23).
pub const STREAM_MID_FRAME_STALL_MS_RANGE: (u64, u64) = (100, 10_000);

/// The stream-path limits MH enforces (story 3 R-21, R-23), all REQUIRED reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamPathLimits {
    /// `MH_STREAM_OPENS_PER_CONNECTION_PER_SEC`: the per-publisher-connection
    /// token bucket's rate and burst, enforced at accept.
    pub opens_per_connection_per_sec: u32,
    /// `MH_EGRESS_STREAM_BACKLOG_BYTES`: each destination's backlog cap.
    pub egress_stream_backlog_bytes: usize,
    /// `MH_STREAM_MID_FRAME_STALL_MS`: how long a publisher may sit mid-frame
    /// with no progress before MH resets downstream.
    pub mid_frame_stall: Duration,
}

/// The per-connection memory MH's declared buffers can claim, in bytes — the
/// ONE executable home of that ledger: connection receive window + datagram
/// receive buffer + connection SEND window + the operator-tunable datagram send
/// buffer.
#[must_use]
pub fn per_connection_memory_bound_bytes(quic: &QuicTransportParams) -> u64 {
    u64::from(CONNECTION_RECEIVE_WINDOW_BYTES)
        .saturating_add(DATAGRAM_RECEIVE_BUFFER_BYTES as u64)
        .saturating_add(u64::from(CONNECTION_SEND_WINDOW_BYTES))
        .saturating_add(quic.datagram_send_buffer_bytes as u64)
}

/// The boot memory check's figures, logged at startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryBudget {
    /// `MH_POD_MEMORY_LIMIT_BYTES` as read (downward API).
    pub limit_bytes: u64,
    /// `limit x MEMORY_CHECK_FRACTION`.
    pub allowed_bytes: u64,
    /// `backlog x BACKLOG_ALLOCATION_FACTOR x stream ceiling`.
    pub backlog_term_bytes: u64,
    /// `per-connection bound x MH_MAX_CONNECTIONS`.
    pub connection_term_bytes: u64,
    /// The per-connection bound.
    pub per_connection_bytes: u64,
    /// The two terms summed.
    pub required_bytes: u64,
}

impl MemoryBudget {
    /// What is left of the allowed share.
    #[must_use]
    pub const fn headroom_bytes(&self) -> u64 {
        self.allowed_bytes.saturating_sub(self.required_bytes)
    }
}

/// The boot memory check (story 3 R-21): MH refuses to start when
/// `backlog x BACKLOG_ALLOCATION_FACTOR x derived stream ceiling +
/// per-connection bound x MH_MAX_CONNECTIONS` exceeds [`MEMORY_CHECK_FRACTION`]
/// of the pod memory limit, so backlog exhaustion is a counted reset, never an
/// out-of-memory kill.
///
/// The multiplier is the DERIVED stream ceiling because that is what admission
/// enforces (`session::SessionManagerActor`: `projected_total_edges >
/// stream_ceiling` refuses the apply), and because the backlog is per
/// DESTINATION — shared by an edge's at most two live downlinks — so an edge
/// can never hold more than one cap. All arithmetic is checked; an overflow
/// refuses to boot.
///
/// # Errors
///
/// [`ConfigError::PodMemoryCheckFailed`] naming every figure and lever.
pub fn check_pod_memory(
    backlog_bytes: usize,
    stream_ceiling: u32,
    per_connection_bytes: u64,
    max_connections: usize,
    limit_bytes: u64,
) -> Result<MemoryBudget, ConfigError> {
    let (numerator, denominator) = MEMORY_CHECK_FRACTION;
    let backlog_term = (backlog_bytes as u64)
        .checked_mul(BACKLOG_ALLOCATION_FACTOR)
        .and_then(|b| b.checked_mul(u64::from(stream_ceiling)));
    let connection_term = per_connection_bytes.checked_mul(max_connections as u64);
    let required = backlog_term
        .zip(connection_term)
        .and_then(|(a, b)| a.checked_add(b));
    let allowed = limit_bytes
        .checked_mul(numerator)
        .map(|scaled| scaled / denominator);
    let fail = || ConfigError::PodMemoryCheckFailed {
        limit_bytes,
        fraction_numerator: numerator,
        fraction_denominator: denominator,
        allowed_bytes: allowed.unwrap_or(0),
        backlog_bytes: backlog_bytes as u64,
        stream_ceiling: u64::from(stream_ceiling),
        per_connection_bytes,
        max_connections: max_connections as u64,
        required: required.map_or_else(|| "overflows u64".to_string(), |r| r.to_string()),
    };
    match (backlog_term, connection_term, required, allowed) {
        (Some(backlog_term), Some(connection_term), Some(required), Some(allowed))
            if required <= allowed =>
        {
            Ok(MemoryBudget {
                limit_bytes,
                allowed_bytes: allowed,
                backlog_term_bytes: backlog_term,
                connection_term_bytes: connection_term,
                per_connection_bytes,
                required_bytes: required,
            })
        }
        _ => Err(fail()),
    }
}

/// Per-stream receive window, in bytes.
///
/// Bounded by [`CONNECTION_RECEIVE_WINDOW_BYTES`] and therefore **not additive
/// to it** — see the corrected arithmetic there. Sized well below the
/// connection window so that no single stream can consume the whole of it.
pub const STREAM_RECEIVE_WINDOW_BYTES: u32 = 64 * 1024;

/// Maximum Opus packet size for one frame, in bytes (RFC 6716 §3.4).
///
/// Used only to compute [`MIN_DATAGRAM_RECEIVE_BUFFER_BYTES`]. This is the
/// *codec's own* cap, not a bitrate assumption, and it is why that floor is far
/// above [`NOMINAL_AUDIO_FRAME_BYTES`].
const MAX_OPUS_PACKET_BYTES: usize = 1275;

/// Bytes of encapsulation between an application datagram payload and the QUIC
/// DATAGRAM frame that `max_datagram_frame_size` actually bounds.
///
/// Two things sit in between: the QUIC DATAGRAM frame header (type byte plus a
/// length varint in the length-prefixed variant) and the HTTP/3 WebTransport
/// session-id varint that `wtransport` prepends when writing a datagram. 8 B
/// covers a 3 B frame header and a 4 B session-id varint with a byte to spare.
///
/// Without this term the floor below would assert that the *payload* fits the
/// advertised budget, which is a marginally weaker claim than the one it looks
/// like it is making — it would pass for a value that fails on the wire.
const DATAGRAM_ENCAPSULATION_OVERHEAD_BYTES: usize = 8;

/// Smallest [`DATAGRAM_RECEIVE_BUFFER_BYTES`] that can carry the largest
/// **legitimate** audio datagram, including encapsulation.
///
/// MAXIMUM case throughout — see the convention note on
/// [`NOMINAL_AUDIO_FRAME_BYTES`]. Uses `MAX_HEADER_BYTES` (extension region
/// included) and Opus's packet cap, because this floor must clear the largest
/// frame the codec can legitimately emit.
const MIN_DATAGRAM_RECEIVE_BUFFER_BYTES: usize = MAX_OPUS_PACKET_BYTES
    + media_protocol::frame::MAX_HEADER_BYTES
    + media_protocol::frame::SFRAME_OBJECT_OVERHEAD_BYTES
    + media_protocol::frame::SIGNATURE_SIZE
    + DATAGRAM_ENCAPSULATION_OVERHEAD_BYTES;

/// Ingress datagram buffer, in bytes. Explicit and non-`None` by requirement.
///
/// # Two jobs, and the second one is wire-visible
///
/// 1. It bounds the queue of received datagrams awaiting a read — the
///    ADR-0036 §11 "bounded datagram queue with drop-oldest" ingress cap.
/// 2. quinn **re-uses this same field to advertise `max_datagram_frame_size`**
///    (`min(value, u16::MAX)`), so it is also the largest datagram any peer may
///    send MH. Setting it to `None` would leave datagrams un-negotiated
///    entirely and the media path would not exist.
///
/// # Deliberately NOT derived from `MH_DATAGRAM_BUFFER_AUDIO_FRAMES`
///
/// The send and receive directions have opposing sizing pressures. The send
/// buffer is a latency ceiling and wants to be *small*; this one must be at
/// least [`MIN_DATAGRAM_RECEIVE_BUFFER_BYTES`] or it silently refuses
/// legitimate traffic. Collapsing them would couple a wire-visible negotiated
/// limit to an operator-tunable latency budget.
///
/// # Shrinking this is a client-observable protocol change whose failure MH cannot see
///
/// Below the floor, a client's `send_datagram` fails `TooLarge` **on the
/// client**. MH receives nothing, so no MH counter fires and no MH log line is
/// written: one publisher goes silent with no signal on the side that owns the
/// number. That asymmetry is why the floor is a compile-time assertion rather
/// than a comment — reason from [`MIN_DATAGRAM_RECEIVE_BUFFER_BYTES`], never
/// from a multiple of [`NOMINAL_AUDIO_FRAME_BYTES`]. A ratio argument invites
/// "half of this is still several times the nominal frame, so it is fine",
/// which is true and also below the floor.
pub const DATAGRAM_RECEIVE_BUFFER_BYTES: usize = 2 * 1024;

/// Compile-time pin: the ingress datagram buffer must clear the largest
/// legitimate audio datagram. See [`DATAGRAM_RECEIVE_BUFFER_BYTES`].
const _: () = assert!(
    DATAGRAM_RECEIVE_BUFFER_BYTES >= MIN_DATAGRAM_RECEIVE_BUFFER_BYTES,
    "DATAGRAM_RECEIVE_BUFFER_BYTES is below the largest legitimate audio datagram; peers would \
     silently fail to send, and MH could not observe it"
);

// =============================================================================
// Shutdown drain window (ADR-0039 §7: MH DRAINS on SIGTERM, reversing ADR-0036
// §11's shed-on-restart; ADR-0036 already carries the reversal note)
// =============================================================================

/// The planned drain for a termination grace (ADR-0039 §7): `grace − margin`,
/// no cap. THE derivation — `Config::from_vars` and every test that needs the
/// deployed window call this; nobody re-does the subtraction. Saturating, so a
/// grace at or below the margin yields zero (and is refused at startup).
#[must_use]
pub const fn drain_window_for(grace_seconds: u64) -> Duration {
    Duration::from_secs(grace_seconds.saturating_sub(SHUTDOWN_MARGIN_SECONDS))
}

/// The largest `MH_TERMINATION_GRACE_SECONDS` MH boots with (story 4 MH-3).
///
/// The grace IS the planned-drain budget (`grace − margin`, no cap), so an
/// absurd value would hold a draining pod — still serving, still holding its
/// hostPort slot — for that long, and could overflow the drain deadline's
/// `Instant` arithmetic. One hour is far beyond any drain MC needs to move a
/// handler's meetings (MC's N is at most 30 s) and is OUR choice; above it
/// refuses to start.
pub const MAX_TERMINATION_GRACE_SECONDS: u64 = 3600;

/// Seconds reserved between the end of the drain and `SIGKILL`.
///
/// The drain ([`Config::drain_window`]) is `grace − MARGIN`; this margin is
/// sized against what runs *after* the drain: the drain-deadline shed's coded
/// closes (bounded by [`CLOSE_SESSION_LINGER`], asserted below), the
/// `TokenManager` task abort, and the OpenTelemetry guard's `Drop` flush at the
/// end of `main`. If an OTLP flush blocks, this margin is the only thing
/// between it and the kill.
pub const SHUTDOWN_MARGIN_SECONDS: u64 = 5;

// A coded close's linger must fit inside the shutdown margin (see
// `CLOSE_SESSION_LINGER`).
const _: () = assert!(CLOSE_SESSION_LINGER.as_secs() < SHUTDOWN_MARGIN_SECONDS);

/// Forwarding-policy bounds applied to `RegisterMeeting` (ADR-0036 §8).
///
/// Grouped rather than loose on [`Config`] so the whole set threads into the
/// gRPC service as one value: a handler that received three of four bounds is
/// not a state worth making representable.
///
/// Every field is a RESOURCE-EXHAUSTION bound. None is a capacity figure, none
/// is advertised to GC, none participates in placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PolicyLimits {
    /// Max `egress_streams` in one registration.
    pub max_egress_streams_per_meeting: usize,
    /// Max `candidate_sources` on one egress stream.
    pub max_candidate_sources_per_egress: usize,
    /// Max egress edges across **all** meetings on this handler.
    pub max_total_egress_edges: usize,
    /// Bound on awaiting the session actor's config-apply reply, in ms. Also
    /// bounds the `EndMeeting` release reply — one bound on "how long an RPC
    /// waits for the session actor", never a second literal.
    pub policy_apply_timeout_ms: u64,
    /// Max meetings held registered on this handler at once
    /// (`MH_MAX_REGISTERED_MEETINGS`, story 2 R-21). Refuses only a NEW
    /// meeting id; a re-registration of a held meeting is never refused.
    pub max_registered_meetings: usize,
    /// Max `source_streams` in one registration
    /// (`MH_MAX_SOURCE_STREAMS_PER_MEETING`, story 3). A PRE-ALLOCATION bound
    /// checked before any per-element work, like the two above it. Load
    /// refuses a value below
    /// `max_egress_streams_per_meeting`.
    pub max_source_streams_per_meeting: usize,
}

impl PolicyLimits {
    /// Generous fixture bounds for `src/` unit tests that are not ABOUT a
    /// bound. There is no `Default`: the six keys are required, and a default
    /// would be exactly the second encoding their required-ness removed.
    /// `tests/` binaries use `mh_test_utils::admission::fixture_policy_limits`.
    ///
    /// **These numbers equal the deployed `ConfigMap` values BY HISTORY, NOT BY
    /// REQUIREMENT** — they were the code defaults story 2 task 8 deleted. Any
    /// generous value would do. DO NOT collapse this and the `mh-test-utils`
    /// twin into one shared constant "because they duplicate the ConfigMap":
    /// that resurrects, through the test surface, the very default the
    /// required read removed. (The twin exists because `src/` tests see a
    /// different `mh_service` crate instance through the dev-dependency.)
    #[cfg(test)]
    pub(crate) const fn for_tests() -> Self {
        Self {
            max_egress_streams_per_meeting: 512,
            max_candidate_sources_per_egress: 16,
            max_total_egress_edges: 65_536,
            policy_apply_timeout_ms: 1_000,
            max_registered_meetings: 8_192,
            max_source_streams_per_meeting: 1_024,
        }
    }
}

/// The egress-budget admission chain, converted and derived ONCE at load.
///
/// Grouped, and deliberately NOT on [`PolicyLimits`]: that struct's contract is
/// "resource exhaustion, never capacity", and this is the capacity figure. See
/// the "Egress-budget admission" section at the top of this module.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EgressAdmission {
    /// `MH_EGRESS_BUDGET_BPS` as configured, in BITS per second.
    /// **Log provenance only — do not compute on this field**; every consumer
    /// reads [`Self::budget_bytes_per_second`].
    pub budget_bps: u64,
    /// The DERIVED audio stream cost, in bits (story 3 R-24:
    /// `MEDIA_AUDIO_MAX_BITRATE_BPS` + [`AUDIO_FRAME_OVERHEAD_BYTES`] x 8 x
    /// `MEDIA_AUDIO_FRAME_RATE_HZ`). Log provenance only.
    pub stream_cost_audio_bps: u64,
    /// The DERIVED video stream cost, in bits (`MEDIA_VIDEO_MAX_BITRATE_BPS` +
    /// [`VIDEO_FRAME_OVERHEAD_BYTES`] x 8 x `MEDIA_VIDEO_FRAME_RATE_HZ`). Log
    /// provenance only.
    pub stream_cost_video_bps: u64,
    /// The budget in BYTES per second (`bits / 8`, floored). What
    /// `mh_media_egress_budget_bytes_per_second` publishes.
    pub budget_bytes_per_second: u64,
    /// Audio stream cost in bytes per second (`bits.div_ceil(8)`).
    pub stream_cost_audio_bytes_per_second: u64,
    /// Video stream cost in bytes per second (`bits.div_ceil(8)`).
    pub stream_cost_video_bytes_per_second: u64,
    /// The derived egress STREAM ceiling:
    /// `budget_bytes / max(cost_audio_bytes, cost_video_bytes)`.
    ///
    /// The worst-case cost keeps MH type-blind (ADR-0036 §7): every admitted
    /// stream is costed as the heavier kind. Guaranteed at load to lie in
    /// `MIN_EGRESS_STREAM_CEILING..=MH_MAX_TOTAL_EGRESS_EDGES`. The ONE value
    /// enforced at admission, advertised to GC, published and logged.
    pub stream_ceiling: u32,
    /// `MH_EGRESS_REJECTION_RATIO_THRESHOLD`, in `0.0..=1.0`. Read by the
    /// session actor's threshold log AND published as
    /// `mh_media_stream_admission_rejection_ratio_threshold` — the same field,
    /// so the exhaustion alert is a bare gauge-to-gauge comparison.
    pub rejection_ratio_threshold: f64,
}

impl EgressAdmission {
    /// Whether the derived ceiling is below the ADVISORY recommended minimum —
    /// the condition for the startup "configure me" nudge. Never a refusal.
    #[must_use]
    pub fn below_recommended_min(&self) -> bool {
        u64::from(self.stream_ceiling) < EGRESS_STREAM_CEILING_RECOMMENDED_MIN
    }

    /// Convert, derive and validate the chain. Pure, so the derivation and every
    /// refusal is unit-testable without an environment.
    ///
    /// # Errors
    ///
    /// [`ConfigError::EgressStreamCeilingBelowFloor`] when the ceiling is below
    /// [`MIN_EGRESS_STREAM_CEILING`];
    /// [`ConfigError::EgressStreamCeilingExceedsEdgeBound`] when it exceeds
    /// `max_total_egress_edges`. The costs must already be non-zero (checked by
    /// the caller with `reject_zero`, so the divisor is non-zero by
    /// construction); a zero divisor is nonetheless mapped to an error rather
    /// than a panic.
    pub fn derive(
        budget_bps: u64,
        stream_cost_audio_bps: u64,
        stream_cost_video_bps: u64,
        rejection_ratio_threshold: f64,
        max_total_egress_edges: usize,
    ) -> Result<Self, ConfigError> {
        // Bits -> bytes, ONCE. Both roundings fail closed (fewer streams).
        let budget_bytes_per_second = budget_bps / 8;
        let stream_cost_audio_bytes_per_second = stream_cost_audio_bps.div_ceil(8);
        let stream_cost_video_bytes_per_second = stream_cost_video_bps.div_ceil(8);
        let max_cost_bytes =
            stream_cost_audio_bytes_per_second.max(stream_cost_video_bytes_per_second);
        let ceiling = budget_bytes_per_second
            .checked_div(max_cost_bytes)
            .ok_or_else(|| {
                ConfigError::InvalidValue(
                    "the derived audio and video stream costs must not both be 0".to_string(),
                )
            })?;

        if ceiling < MIN_EGRESS_STREAM_CEILING {
            return Err(ConfigError::EgressStreamCeilingBelowFloor {
                ceiling,
                floor: MIN_EGRESS_STREAM_CEILING,
                budget_bps,
                max_stream_cost_bps: stream_cost_audio_bps.max(stream_cost_video_bps),
            });
        }
        let edge_bound = u64::try_from(max_total_egress_edges).unwrap_or(u64::MAX);
        if ceiling > edge_bound {
            return Err(ConfigError::EgressStreamCeilingExceedsEdgeBound {
                ceiling,
                max_total_egress_edges: edge_bound,
            });
        }
        // Unreachable failure: the ceiling is <= the edge bound, which is <=
        // MAX_TOTAL_EGRESS_EDGES_CEILING (asserted to fit i32, hence u32). Kept
        // as an error, never a truncating `as`.
        let stream_ceiling = u32::try_from(ceiling).map_err(|e| {
            ConfigError::InvalidValue(format!(
                "derived egress stream ceiling {ceiling} does not fit the max_streams wire \
                 field: {e}"
            ))
        })?;

        Ok(Self {
            budget_bps,
            stream_cost_audio_bps,
            stream_cost_video_bps,
            budget_bytes_per_second,
            stream_cost_audio_bytes_per_second,
            stream_cost_video_bytes_per_second,
            stream_ceiling,
            rejection_ratio_threshold,
        })
    }
}

/// Parse one REQUIRED numeric bound whose presence the CALLER has already
/// checked, validating both ends: `1..=ceiling`.
///
/// Takes the resolved `&str`, not the map, and that is load-bearing: the
/// presence check (`ConfigError::MissingEnvVar` with a string-literal key)
/// stays written out at every call site for `dt-guard env-config` — see
/// [`parse_required_number`].
///
/// ONE message family. It is a thin wrapper over the same three helpers the
/// other required integer keys use (`parse_required_number` -> [`reject_zero`]
/// -> [`reject_above`]), so a malformed, zero or over-ceiling value is explained
/// identically whichever key it is — the drift this function's predecessor
/// recorded happening once, when it carried its own message.
///
/// Rejecting rather than clamping is deliberate: a clamped value runs under a
/// bound the operator did not choose and never learns about.
fn parse_bounded(
    key: &str,
    raw: &str,
    ceiling: u64,
    zero_consequence: &str,
    above_consequence: &str,
) -> Result<u64, ConfigError> {
    let parsed: u64 = parse_required_number(key, raw)?;
    reject_zero(key, parsed, zero_consequence)?;
    reject_above(key, parsed, ceiling, above_consequence)?;
    Ok(parsed)
}

/// Narrow a bound already validated by [`parse_bounded`] to `usize`.
///
/// Cannot fail on any supported target (every ceiling is far below
/// `u32::MAX`); an error rather than a truncating `as` regardless.
fn bound_to_usize(key: &str, value: u64) -> Result<usize, ConfigError> {
    usize::try_from(value).map_err(|e| {
        ConfigError::InvalidValue(format!("{key}={value} does not fit this platform: {e}"))
    })
}

/// Parse a ratio in `0.0..=1.0`, preserving the offending text and the parse
/// error. Presence stays at the call site (see [`parse_required_number`]).
///
/// ONE home for the ratio message, shared by `MH_MEDIA_LATENCY_SAMPLE_RATIO`
/// (optional) and `MH_EGRESS_REJECTION_RATIO_THRESHOLD` (required).
///
/// The range check is `!(0.0..=1.0).contains(..)`, NEVER `x < 0.0 || x > 1.0`:
/// `"NaN".parse::<f64>()` SUCCEEDS, and NaN compares false against everything,
/// so the two-sided form accepts it. A NaN threshold would make every
/// comparison false and the exhaustion alert silent forever; the `contains`
/// form rejects NaN and both infinities.
fn parse_unit_ratio(key: &str, raw: &str, consequence: &str) -> Result<f64, ConfigError> {
    let parsed: f64 = raw.trim().parse().map_err(|e| {
        ConfigError::InvalidValue(format!(
            "{key} must be a number in 0.0..=1.0, got '{raw}': {e}"
        ))
    })?;
    if !(0.0..=1.0).contains(&parsed) {
        return Err(ConfigError::InvalidValue(format!(
            "{key} must be in 0.0..=1.0, got {parsed} — {consequence}. Remediation: set {key} \
             in infra/services/mh-service/config.env to a value in 0.0..=1.0"
        )));
    }
    Ok(parsed)
}

/// The QUIC transport parameters MH declares explicitly (ADR-0036 §1).
///
/// Grouped rather than loose on [`Config`] so the whole set threads into the
/// WebTransport server as one value, and so the ENV-DRIVEN half of the
/// transport configuration is visually distinct from the compile-time half that
/// lives as constants at the top of this module.
///
/// Every field here is REQUIRED at load: there is no silent default anywhere in
/// this struct.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuicTransportParams {
    /// Maximum concurrent unidirectional streams a **peer** may have open
    /// toward MH (env `MH_MAX_CONCURRENT_UNI_STREAMS`).
    ///
    /// A QUIC **transport** bound, distinct from any capacity figure. MH
    /// advertises it and quinn enforces it by withholding stream credit, so a
    /// peer at the limit *stalls* rather than MH rejecting — there is no
    /// MH-side rejection metric for it. It does not bound MH's egress; the
    /// subscriber's own advertised limit does.
    pub max_concurrent_uni_streams: u32,

    /// Datagram send buffer, in FRAMES of audio (env
    /// `MH_DATAGRAM_BUFFER_AUDIO_FRAMES`).
    ///
    /// ADR-0036 §1 requires the frame form, because "1 MiB" does not make
    /// ≈89 seconds of queued audio visible while a frame count does. Retained
    /// alongside the derived byte value so the startup log can print **both**
    /// links of the conversion — printing only bytes would hide the conversion
    /// at the moment an operator is debugging it.
    pub datagram_send_buffer_audio_frames: usize,

    /// Datagram send buffer in bytes, converted **once** at config load as
    /// `frames × NOMINAL_AUDIO_FRAME_BYTES`.
    ///
    /// Single-point conversion, upstream of every consumer, so enforcement and
    /// any future gauge cannot disagree about the unit.
    pub datagram_send_buffer_bytes: usize,

    /// QUIC connection-level keepalive, in milliseconds (env
    /// `MH_KEEPALIVE_INTERVAL_MS`).
    ///
    /// This is what refreshes the NAT binding of a **muted** participant, who
    /// by definition sends no media (ADR-0036 §1, §5) — without it an
    /// intermediary can reap the path and unmute is not instantaneous.
    pub keepalive_interval_ms: u64,

    /// QUIC `max_idle_timeout`, in milliseconds (env `MH_MAX_IDLE_TIMEOUT_MS`,
    /// REQUIRED, [`MAX_IDLE_TIMEOUT_MS_RANGE`]). The ONE field
    /// `build_transport_config`, the startup log and the
    /// `mh_media_transport_idle_timeout_seconds` gauge read.
    pub max_idle_timeout_ms: u64,
}

impl QuicTransportParams {
    /// Datagram send buffer expressed as queued audio latency, in
    /// milliseconds — the figure ADR-0036 §1 reasons with.
    #[must_use]
    pub const fn datagram_send_buffer_ms(&self) -> usize {
        self.datagram_send_buffer_audio_frames * AUDIO_FRAME_DURATION_MS
    }

    /// The `max_datagram_frame_size` MH will advertise to peers.
    ///
    /// Derived rather than configured: quinn computes it as
    /// `min(datagram_receive_buffer_size, u16::MAX)`. Exposed so the startup
    /// log can print the negotiated limit an operator would otherwise have to
    /// read quinn's source to learn.
    #[must_use]
    pub const fn max_datagram_frame_size_bytes(&self) -> usize {
        if DATAGRAM_RECEIVE_BUFFER_BYTES < u16::MAX as usize {
            DATAGRAM_RECEIVE_BUFFER_BYTES
        } else {
            u16::MAX as usize
        }
    }
}

/// Parse an already-resolved required value, preserving the offending text and
/// the underlying parse error.
///
/// **This helper deliberately does NOT do the presence check.** `dt-guard
/// env-config` discovers MH's required variables by scanning
/// `crates/mh-service/src/config.rs` for a `MissingEnvVar` construction whose
/// argument is a **string literal** naming the variable (regex at
/// `crates/dt-guard/src/env_config.rs:186`; the file is opened by exact path at
/// `:590`). A `require(vars, "<var>")` helper would erase every one of those
/// literals, and the guard would go blind to all of them **while still printing
/// `STATUS=OK`** — a clean verdict for surface it silently stopped checking. So
/// the `.ok_or_else(...)` presence checks stay written out at every call site,
/// and only the numeric parse — which the guard does not read — is shared.
///
/// Corollary for anyone editing the docs here, learned the direct way while
/// writing them: **the guard scans comments too.** An illustrative
/// `MissingEnvVar` construction written in prose with an upper-case string
/// literal is indistinguishable from a real one, and gets reported as a
/// required variable that no manifest declares. That is the guard being
/// appropriately literal rather than a bug in it — so write the construction in
/// real code only, and describe it in prose without instantiating it. This
/// paragraph is deliberately phrased to obey its own rule.
///
/// Rejects rather than defaults: a malformed value that quietly reverts to a
/// default runs under a bound the operator did not choose and never learns
/// about.
fn parse_required_number<T>(key: &str, raw: &str) -> Result<T, ConfigError>
where
    T: std::str::FromStr,
    <T as std::str::FromStr>::Err: fmt::Display,
{
    raw.trim().parse::<T>().map_err(|e| {
        ConfigError::InvalidValue(format!(
            "{key} must be a positive integer, got '{raw}': {e}"
        ))
    })
}

/// Reject a required numeric bound of zero, naming what zero would silently do.
///
/// Names the `ConfigMap` as the remediation location, which is truthful for
/// every caller: each supplies a key that lives in `mh-service-config`.
///
/// CORRECTED (story 2 task 8): this used to say it was deliberately kept out of
/// the ADR-0036 §8 bounds' path because those keys were "in no manifest
/// today". That premise expired when the §8 keys landed in the `ConfigMap` and
/// their reads became required, so [`parse_bounded`] now calls this too — one
/// message family for every required integer key. It stays separate from
/// [`parse_required_number`] only because a caller may want the parse without
/// the zero check.
fn reject_zero(key: &str, value: u64, consequence: &str) -> Result<(), ConfigError> {
    if value == 0 {
        return Err(ConfigError::InvalidValue(format!(
            "{key} must be greater than 0, got 0 — {consequence}. Remediation: set {key} in \
             infra/services/mh-service/config.env"
        )));
    }
    Ok(())
}

/// Reject a required numeric bound above its hard code-level ceiling, naming
/// the ceiling and what exceeding it would silently cost.
///
/// Mirror of [`reject_zero`] at the other end of the range. Ceilings live in
/// code rather than in a manifest so the guarantee holds in every environment,
/// including those with no `ConfigMap` — the same reasoning the ADR-0036 §8
/// bounds in this module already apply.
fn reject_above(key: &str, value: u64, ceiling: u64, consequence: &str) -> Result<(), ConfigError> {
    if value > ceiling {
        return Err(ConfigError::InvalidValue(format!(
            "{key} must be at most {ceiling}, got {value} — {consequence}. Remediation: lower \
             {key} in infra/services/mh-service/config.env to {ceiling} or less"
        )));
    }
    Ok(())
}

/// Reject a required numeric bound below its code-level FLOOR, naming the
/// floor and what a smaller value would silently cost. The third member of the
/// [`reject_zero`] / [`reject_above`] message family.
fn reject_below(key: &str, value: u64, floor: u64, consequence: &str) -> Result<(), ConfigError> {
    if value < floor {
        return Err(ConfigError::InvalidValue(format!(
            "{key} must be at least {floor}, got {value} — {consequence}. Remediation: raise \
             {key} in infra/services/mh-service/config.env to {floor} or more"
        )));
    }
    Ok(())
}

/// Parse a required integer in `floor..=ceiling` through the shared message
/// family. Presence stays at the call site (the guard-load-bearing
/// `MissingEnvVar` literal).
fn parse_in_range(
    key: &str,
    raw: &str,
    (floor, ceiling): (u64, u64),
    below_consequence: &str,
    above_consequence: &str,
) -> Result<u64, ConfigError> {
    let parsed: u64 = parse_required_number(key, raw)?;
    reject_below(key, parsed, floor, below_consequence)?;
    reject_above(key, parsed, ceiling, above_consequence)?;
    Ok(parsed)
}

/// Media Handler configuration.
///
/// Loaded from environment variables. Every behaviour and topology key is
/// REQUIRED (no code defaults); only identity (`MH_HANDLER_ID`) and the
/// telemetry export switch (`OTEL_ENABLED`, `OTLP_ENDPOINT`) have an unset
/// meaning.
/// Sensitive fields are redacted in Debug output.
#[derive(Clone)]
pub struct Config {
    /// gRPC server bind address for MC→MH communication (default: "0.0.0.0:50053").
    pub grpc_bind_address: String,

    /// Health endpoint bind address (default: "0.0.0.0:8083").
    pub health_bind_address: String,

    /// WebTransport server bind address (default: "0.0.0.0:4434").
    pub webtransport_bind_address: String,

    /// Deployment region identifier (e.g., "us-east-1").
    pub region: String,

    /// URL to Global Controller for registration.
    pub gc_grpc_url: String,

    /// Unique identifier for this MH instance.
    pub handler_id: String,

    /// Authentication Controller endpoint for OAuth token acquisition.
    pub ac_endpoint: String,

    /// Path of this pod's projected Kubernetes service account token (audience
    /// `ac-service`), which it presents to AC as its client assertion
    /// (ADR-0041 §3). REQUIRED. There is no client id or secret: the kubelet
    /// issues and rotates the token, and the file is re-read on every refresh.
    pub ac_client_assertion_path: String,

    /// Path to TLS certificate file (PEM) for WebTransport server.
    pub tls_cert_path: String,

    /// Path to TLS private key file (PEM) for WebTransport server.
    pub tls_key_path: String,

    /// Advertised gRPC address for GC registration.
    /// This is the address GC uses to reach this MH pod (e.g., `https://10.244.0.5:50053`;
    /// TLS only, ADR-0041).
    /// Required environment variable: `MH_GRPC_ADVERTISE_ADDRESS`.
    pub grpc_advertise_address: String,

    /// Advertised WebTransport address for GC registration.
    /// This is the address GC uses to reach this MH pod (e.g., `https://10.244.0.5:4434`).
    /// Required environment variable: `MH_WEBTRANSPORT_ADVERTISE_ADDRESS`.
    pub webtransport_advertise_address: String,

    /// AC JWKS endpoint URL for JWT validation.
    /// Required environment variable: `AC_JWKS_URL`.
    pub ac_jwks_url: String,

    /// The internal CA bundle this service verifies internal servers against
    /// (ADR-0041): the mounted `internal-ca-bundle` `ConfigMap`'s `ca-bundle.pem`.
    /// REQUIRED.
    pub internal_ca_bundle_path: String,

    /// The server certificate MH presents on its gRPC and health/metrics
    /// listeners (ADR-0041):
    /// the mounted `mh-service-internal-tls` Secret's `tls.crt`. REQUIRED —
    /// there is no plaintext listener. (Not the WebTransport certificate,
    /// which browsers pin: that is `tls_cert_path`.)
    pub internal_tls_cert_path: String,

    /// Its private key (`tls.key`). REQUIRED.
    pub internal_tls_key_path: String,

    /// The DNS name every MC gRPC endpoint MH dials must present a certificate
    /// for (ADR-0041 §2). MC endpoints arrive in `RegisterMeeting`; the name is
    /// what makes an endpoint an MC. REQUIRED.
    pub mc_grpc_tls_name: String,

    /// How often the mounted internal TLS files are checked for a renewal
    /// (ADR-0041 §2). REQUIRED.
    pub internal_tls_reload_interval: std::time::Duration,

    /// `media_dial` `exp`/`iat` clock-skew tolerance (env
    /// `MH_MEDIA_DIAL_CLOCK_SKEW_SECONDS`, REQUIRED, 0..=60; ADR-0039 §5).
    pub media_dial_clock_skew_seconds: u64,

    /// Connections awaiting MC's bind answer allowed per `(meeting, sub)` (env
    /// `MH_MAX_PENDING_CONNECTIONS_PER_PARTICIPANT`, REQUIRED, 1..=16;
    /// ADR-0039 §5). The excess is closed `DECLINED`.
    pub max_pending_connections_per_participant: usize,

    /// Accept-time resource-exhaustion guard: the maximum number of concurrent
    /// WebTransport connections MH will accept (env `MH_MAX_CONNECTIONS`,
    /// REQUIRED).
    ///
    /// **Never a capacity figure, and never advertised to GC.** That is the
    /// derived egress stream ceiling ([`Self::egress_admission`]), a different
    /// quantity enforced at stream admission and advertised as `max_streams`.
    /// This one is enforced by mh-service itself, in
    /// [`crate::webtransport::server`], before allocating handler resources —
    /// unchanged by the ADR-0036 §1 work; only its provenance and its label
    /// changed.
    ///
    /// It sits far above expected peak, so rejections attributed to it mean a
    /// connection flood or a connection leak, **not** demand that has outgrown
    /// the deployment. Scaling out is the wrong response; find the source.
    ///
    /// Required rather than defaulted because its previous 10,000 code default
    /// was in no manifest, was chosen by nobody, and — being a default — was
    /// invisible to `dt-guard env-config`, whose check 1 keys on
    /// `ConfigError::MissingEnvVar` reads. The bound only becomes memory-derived
    /// once the receive-side flow control at the top of this module is
    /// declared; see [`CONNECTION_RECEIVE_WINDOW_BYTES`] for the arithmetic.
    pub max_connections: usize,

    /// Explicit QUIC transport parameters (ADR-0036 §1). All REQUIRED.
    pub quic_transport: QuicTransportParams,

    /// Stream-path limits (story 3 R-21, R-23). All REQUIRED.
    pub stream_path: StreamPathLimits,

    /// The boot memory check's figures (story 3 R-21), computed from
    /// `MH_POD_MEMORY_LIMIT_BYTES` (REQUIRED, downward API, no default and no
    /// cgroup fallback). Construction fails when the check fails.
    pub memory_budget: MemoryBudget,

    /// Pod termination grace period in seconds (env
    /// `MH_TERMINATION_GRACE_SECONDS`, REQUIRED).
    ///
    /// **Derived at build time, never hand-typed.** The kustomize
    /// `replacements:` block in `infra/services/mh-service/kustomization.yaml`
    /// writes each instance's own
    /// `spec.template.spec.terminationGracePeriodSeconds` into that instance's
    /// own env, so the two cannot drift. The literal in the deployment file is
    /// a `"0"` sentinel; a pod reading `0` means the replacement did not run
    /// (someone used `kubectl apply -f` instead of `apply -k`) and MH refuses to
    /// start rather than draining for a window nobody chose.
    pub termination_grace_seconds: u64,

    /// The planned drain on SIGTERM (ADR-0039 §7), derived ONCE at load as
    /// `grace − SHUTDOWN_MARGIN_SECONDS`. The drain deadline is the signal
    /// instant plus this (`crate::drain`); nothing recomputes it, and the
    /// heartbeat's `drain_remaining_ms` is read from that one deadline.
    ///
    /// The grace IS the drain budget: raising `terminationGracePeriodSeconds`
    /// lengthens every drain (and how long a terminating pod holds its hostPort
    /// slot).
    pub drain_window: std::time::Duration,

    /// Owner-silence release timeout (env
    /// `MH_MEETING_OWNER_SILENCE_TIMEOUT_SECONDS`, REQUIRED,
    /// [`MEETING_OWNER_SILENCE_TIMEOUT_SECONDS_RANGE`]). The ONE field the
    /// session actor's timer and the config gauge read.
    pub meeting_owner_silence_timeout: std::time::Duration,

    /// Forwarding-policy bounds for the ADR-0036 §8 control plane.
    pub policy_limits: PolicyLimits,

    /// The egress-budget admission chain (story 2 R-19): budget, costs, the
    /// derived stream ceiling and the rejection-ratio threshold.
    pub egress_admission: EgressAdmission,

    /// The shared `media-codec-profile` values MH reads (story 3), from which
    /// both per-stream egress costs are derived.
    pub media_codec_profile: MediaCodecProfile,

    /// Retired keys (two-deploy retirement, step 1) that are still SET in this
    /// process's environment and that this image IGNORES. Present on purpose
    /// during step 1; `main` logs it at INFO, naming the keys and never their
    /// values, so nobody tunes a key believing it still applies.
    pub retired_keys_present: Vec<&'static str>,

    /// Fraction of forwarded frames whose latency is observed into
    /// `mh_media_forward_latency_seconds` (env
    /// `MH_MEDIA_LATENCY_SAMPLE_RATIO`, REQUIRED, checked to `0.0..=1.0`;
    /// the base value is 0.01 — ADR-0036 §11 "timestamp always, observe one
    /// in N": the clock read is taken on every frame, the histogram
    /// observation is the expensive part).
    ///
    /// **ONE field, TWO readers, and that is the point.** The sampler
    /// ([`crate::media::sampler`]) draws against it, and
    /// `mh_media_latency_sample_ratio` publishes this same field once at setup.
    /// A published ratio computed separately from the one the sampler reads is
    /// a gauge that lies exactly when it matters — ADR-0036 §11's
    /// derive-rather-than-guard rule, applied to a two-line temptation.
    ///
    /// **Not [`Self::otel_sample_rate`].** That is TRACE head-sampling and is
    /// validated by `init_otel`; this is media-path histogram sampling. The two
    /// have different owners, different consumers and different failure modes,
    /// and collapsing them would put the media path's leak posture behind a
    /// tracing knob.
    ///
    /// REQUIRED since meeting-end safety P2 (2026-11-15): its former
    /// optional-with-default carve-out existed only so the image could roll
    /// back alone, and rollback compatibility is not protected.
    pub media_latency_sample_ratio: f64,

    /// Whether to initialize the OpenTelemetry SDK (R-55). Default `false`.
    /// When `true`, `main` calls `init_otel` (eager collector probe, fail-hard
    /// at init) and composes the tracing-opentelemetry layer; when `false`, no
    /// `OTel` layer is added and no collector probe occurs. Enablement is this
    /// explicit boolean, NOT presence of `otel_endpoint`.
    pub otel_enabled: bool,
    /// OTLP-gRPC collector endpoint (env `OTLP_ENDPOINT`). Only consumed when
    /// `otel_enabled` is `true`; must be a parseable `http(s)://host:port` URL.
    pub otel_endpoint: String,
    /// Head-sampling ratio in `[0.0, 1.0]` (env `OTEL_SAMPLE_RATE`, REQUIRED). `init_otel`
    /// is the authoritative validator and re-checks this bound at startup.
    pub otel_sample_rate: f64,
    /// Deployment environment for the `deployment.environment` `OTel` resource
    /// attribute (env `DEPLOYMENT_ENVIRONMENT`, ADR-0011). REQUIRED (no default).
    pub environment: String,
}

/// Custom Debug implementation that redacts sensitive fields.
impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("grpc_bind_address", &self.grpc_bind_address)
            .field("health_bind_address", &self.health_bind_address)
            .field("webtransport_bind_address", &self.webtransport_bind_address)
            .field("region", &self.region)
            .field("gc_grpc_url", &self.gc_grpc_url)
            .field("handler_id", &self.handler_id)
            .field("ac_endpoint", &self.ac_endpoint)
            .field("ac_client_assertion_path", &self.ac_client_assertion_path)
            .field("tls_cert_path", &self.tls_cert_path)
            .field("tls_key_path", &self.tls_key_path)
            .field("grpc_advertise_address", &self.grpc_advertise_address)
            .field(
                "webtransport_advertise_address",
                &self.webtransport_advertise_address,
            )
            .field("ac_jwks_url", &self.ac_jwks_url)
            .field("internal_ca_bundle_path", &self.internal_ca_bundle_path)
            .field("internal_tls_cert_path", &self.internal_tls_cert_path)
            .field("internal_tls_key_path", &self.internal_tls_key_path)
            .field("mc_grpc_tls_name", &self.mc_grpc_tls_name)
            .field(
                "internal_tls_reload_interval",
                &self.internal_tls_reload_interval,
            )
            .field(
                "media_dial_clock_skew_seconds",
                &self.media_dial_clock_skew_seconds,
            )
            .field(
                "max_pending_connections_per_participant",
                &self.max_pending_connections_per_participant,
            )
            .field("max_connections", &self.max_connections)
            .field("quic_transport", &self.quic_transport)
            .field("stream_path", &self.stream_path)
            .field("memory_budget", &self.memory_budget)
            .field("termination_grace_seconds", &self.termination_grace_seconds)
            .field("drain_window", &self.drain_window)
            .field(
                "meeting_owner_silence_timeout",
                &self.meeting_owner_silence_timeout,
            )
            .field("policy_limits", &self.policy_limits)
            .field("egress_admission", &self.egress_admission)
            .field("media_codec_profile", &self.media_codec_profile)
            .field("retired_keys_present", &self.retired_keys_present)
            .field(
                "media_latency_sample_ratio",
                &self.media_latency_sample_ratio,
            )
            .field("otel_enabled", &self.otel_enabled)
            .field("otel_endpoint", &self.otel_endpoint)
            .field("otel_sample_rate", &self.otel_sample_rate)
            .field("environment", &self.environment)
            .finish()
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("Missing required environment variable: {0}")]
    MissingEnvVar(String),

    #[error("Invalid configuration value: {0}")]
    InvalidValue(String),

    #[error("Plaintext internal URL: {0}")]
    PlaintextInternalUrl(String),

    #[error("Invalid OTel configuration: {0}")]
    InvalidOtelConfig(String),

    // -------------------------------------------------------------------------
    // ADR-0036 §1 startup validations.
    //
    // Each is a DISTINCT fielded variant rather than another `InvalidValue`
    // string, and that is a deliberate observability decision rather than a
    // style one. `main` loads configuration BEFORE initialising the tracing
    // subscriber (the OTel layer needs the endpoint from config, and the
    // subscriber can only be `init`ed once), so a rejected configuration
    // produces no structured event at all — only the default `Debug`-to-stderr
    // dump of this error. The variant IS the entire operator-facing surface.
    //
    // Each message therefore names the invariant, the offending value, the
    // bound it was compared against, AND the remediation location — which
    // ConfigMap key or which pod-spec field to change. The refusal line is the
    // runbook, because in a CrashLoop it is all the operator gets.
    // -------------------------------------------------------------------------
    /// MH's own egress queue bound does not trip before the transport ceiling.
    #[error(
        "MH_DATAGRAM_BUFFER_AUDIO_FRAMES={datagram_buffer_audio_frames} must be strictly greater \
         than the application egress queue bound ({egress_queue_frames} frames): ADR-0036 §1 \
         requires MH's own queue to trip FIRST so back-pressure is countable in MH's code rather \
         than silently discarded inside quinn. Remediation: raise \
         MH_DATAGRAM_BUFFER_AUDIO_FRAMES in infra/services/mh-service/config.env above \
         {egress_queue_frames}"
    )]
    EgressQueueDoesNotBindFirst {
        /// The compile-time application-level egress queue bound, in frames.
        egress_queue_frames: usize,
        /// The configured transport datagram send buffer, in frames.
        datagram_buffer_audio_frames: usize,
    },

    /// The termination grace leaves no room for the shutdown margin.
    #[error(
        "MH_TERMINATION_GRACE_SECONDS={grace_seconds} must be strictly greater than the shutdown \
         margin ({margin_seconds}s) reserved for TokenManager teardown and the OpenTelemetry \
         flush. A value of 0 means the kustomize replacement did not run — the checked-in literal \
         is a sentinel. Remediation: deploy with `kubectl apply -k`, not `apply -f`, and check \
         spec.template.spec.terminationGracePeriodSeconds in \
         infra/services/mh-service/deployment.yaml"
    )]
    TerminationGraceTooSmall {
        /// The configured termination grace, in seconds.
        grace_seconds: u64,
        /// The compile-time shutdown margin, in seconds.
        margin_seconds: u64,
    },

    /// The derived egress stream ceiling is below the refuse-boot floor.
    ///
    /// This message carries its remedy inline because it is all `kubectl logs
    /// --previous` shows on a `CrashLoopBackOff`; the runbook home is the
    /// "Both pods `CrashLoop` immediately after apply" section of
    /// `docs/runbooks/mh-deployment.md` (and its "Config-failure triage"
    /// section for the other two startup signals).
    #[error(
        "Derived egress STREAM ceiling {ceiling} is below the refuse-boot floor of {floor} \
         (two participants hearing each other). ceiling = MH_EGRESS_BUDGET_BPS \
         ({budget_bps} bit/s) / max(derived audio cost, derived video cost) \
         ({max_stream_cost_bps} bit/s; each MEDIA_*_MAX_BITRATE_BPS plus per-frame overhead x \
         MEDIA_*_FRAME_RATE_HZ from the shared media-codec-profile), converted to bytes and \
         floored. A handler this small \
         would boot, be placed by GC, and then reject nearly every stream. Remediation: RAISE \
         MH_EGRESS_BUDGET_BPS in infra/services/mh-service/config.env. NEVER lower the \
         floor (a code constant) to quiet this refusal"
    )]
    EgressStreamCeilingBelowFloor {
        /// The derived ceiling.
        ceiling: u64,
        /// The refuse-boot floor (`MIN_EGRESS_STREAM_CEILING`).
        floor: u64,
        /// `MH_EGRESS_BUDGET_BPS` as configured, in bits per second.
        budget_bps: u64,
        /// The larger of the two per-stream costs, in bits per second.
        max_stream_cost_bps: u64,
    },

    /// The derived egress stream ceiling exceeds the aggregate edge bound that
    /// backstops it.
    #[error(
        "Derived egress STREAM ceiling {ceiling} exceeds MH_MAX_TOTAL_EGRESS_EDGES \
         ({max_total_egress_edges}). The resource-exhaustion guard must sit at or above the \
         capacity it backstops: otherwise GC is advertised a capacity MH refuses at the \
         resource guard. Remediation: raise MH_MAX_TOTAL_EGRESS_EDGES to at least {ceiling}, or \
         lower MH_EGRESS_BUDGET_BPS, in infra/services/mh-service/config.env"
    )]
    EgressStreamCeilingExceedsEdgeBound {
        /// The derived ceiling.
        ceiling: u64,
        /// The configured `MH_MAX_TOTAL_EGRESS_EDGES`.
        max_total_egress_edges: u64,
    },

    /// The boot memory check failed (story 3 R-21; [`check_pod_memory`]).
    #[error(
        "Pod memory check failed: refusing to start. Bounded media buffers need {required} B \
         but only {allowed_bytes} B are allowed ({fraction_numerator}/{fraction_denominator} of \
         MH_POD_MEMORY_LIMIT_BYTES={limit_bytes}). Terms: egress backlog \
         MH_EGRESS_STREAM_BACKLOG_BYTES={backlog_bytes} x allocation factor 2 x derived egress \
         stream ceiling \
         {stream_ceiling} (from MH_EGRESS_BUDGET_BPS and the media-codec-profile costs); plus \
         per-connection buffers {per_connection_bytes} B (receive window + datagram receive \
         buffer + send window + datagram send buffer from MH_DATAGRAM_BUFFER_AUDIO_FRAMES) x \
         MH_MAX_CONNECTIONS={max_connections}. Levers: raise resources.limits.memory in the MH \
         deployment, or lower MH_EGRESS_BUDGET_BPS, MH_EGRESS_STREAM_BACKLOG_BYTES or \
         MH_MAX_CONNECTIONS in infra/services/mh-service/config.env"
    )]
    PodMemoryCheckFailed {
        /// `MH_POD_MEMORY_LIMIT_BYTES`.
        limit_bytes: u64,
        /// Fraction numerator.
        fraction_numerator: u64,
        /// Fraction denominator.
        fraction_denominator: u64,
        /// `limit x fraction` (0 if that overflowed).
        allowed_bytes: u64,
        /// `MH_EGRESS_STREAM_BACKLOG_BYTES`.
        backlog_bytes: u64,
        /// The derived egress stream ceiling.
        stream_ceiling: u64,
        /// [`per_connection_memory_bound_bytes`].
        per_connection_bytes: u64,
        /// `MH_MAX_CONNECTIONS`.
        max_connections: u64,
        /// The requirement, or "overflows u64".
        required: String,
    },

    /// The source-stream bound is below the egress-stream bound (story 3;
    /// the floor is carried over from the retired muted-source bound).
    ///
    /// Configured below it, a large registration can be rejected WHOLE — that
    /// meeting loses every edge — and the symptom is a rejected registration.
    /// Refused at boot so the inversion is a loud crash, never a runtime
    /// outage. A floor only: it does not guarantee a legitimate registration
    /// fits (see `infra/services/mh-service/config.env` for the sizing).
    #[error(
        "MH_MAX_SOURCE_STREAMS_PER_MEETING ({sources}) is below MH_MAX_EGRESS_STREAMS_PER_MEETING \
         ({egress}). The source-stream bound must be AT LEAST the egress bound. Remediation: \
         raise MH_MAX_SOURCE_STREAMS_PER_MEETING to at least {egress}, or lower \
         MH_MAX_EGRESS_STREAMS_PER_MEETING, in infra/services/mh-service/config.env"
    )]
    SourceStreamBoundBelowEgressBound {
        /// The configured `MH_MAX_SOURCE_STREAMS_PER_MEETING`.
        sources: u64,
        /// The configured `MH_MAX_EGRESS_STREAMS_PER_MEETING`.
        egress: u64,
    },

    /// `MEDIA_AUDIO_MAX_BITRATE_BPS` is outside the bitrate envelope MH's
    /// datagram send buffer is sized for at compile time.
    #[error(
        "MEDIA_AUDIO_MAX_BITRATE_BPS={value} is outside MH's compiled audio bitrate envelope \
         {floor}..={ceiling}: the datagram send buffer is sized in frames at compile time \
         against that range (ADR-0036 §1/§11), so MH refuses to boot rather than run a latency \
         ceiling it did not choose. The key is in the SHARED media-codec-profile ConfigMap \
         (infra/services/media-codec-profile/profile.env), which every MH and MC pod reads: \
         remediation is to REVERT that ConfigMap (a change rolls MC and MH together), or ship \
         an MH build whose envelope covers the new value"
    )]
    AudioBitrateOutsideEnvelope {
        /// The configured value.
        value: u64,
        /// The compiled floor (`SUPPORTED_AUDIO_BITRATE_FLOOR_BPS`).
        floor: u64,
        /// The compiled ceiling (`SUPPORTED_AUDIO_BITRATE_CEILING_BPS`).
        ceiling: u64,
    },

    /// `MEDIA_AUDIO_FRAME_RATE_HZ` does not match the frame duration MH's
    /// datagram send buffer is sized in.
    #[error(
        "MEDIA_AUDIO_FRAME_RATE_HZ={value} must equal {required} (1000 / AUDIO_FRAME_DURATION_MS \
         = 1000 / {frame_duration_ms}): MH sizes its datagram send buffer in frames of that \
         duration at compile time (ADR-0036 §1/§11). The key is in the SHARED \
         media-codec-profile ConfigMap (infra/services/media-codec-profile/profile.env), which \
         every MH and MC pod reads: remediation is to REVERT that ConfigMap (a change rolls MC \
         and MH together)"
    )]
    AudioFrameRateMismatch {
        /// The configured value.
        value: u64,
        /// The only accepted value.
        required: u64,
        /// The compiled audio frame duration, in milliseconds.
        frame_duration_ms: u64,
    },

    /// The keepalive interval is too close to the idle timeout.
    ///
    /// Scope limit, stated so nobody reads this validation as a wire-level
    /// guarantee: it checks the ratio against **MH's own declared**
    /// `max_idle_timeout` only. Per RFC 9000 §10.1 the effective idle timeout is
    /// `min(local, peer)`, so a client advertising a shorter timeout can still
    /// be reaped despite a fully conforming MH keepalive. Not exploitable
    /// against MH — the client harms only itself — but a client-side reap is not
    /// excluded by this check passing.
    #[error(
        "MH_KEEPALIVE_INTERVAL_MS={keepalive_ms} is too large: keepalive must be at most \
         MH_MAX_IDLE_TIMEOUT_MS / {min_ratio} = {max_allowed_ms}ms (idle timeout {idle_timeout_ms}ms), \
         so a single lost keepalive still leaves margin before the peer times out. Remediation: \
         lower MH_KEEPALIVE_INTERVAL_MS in infra/services/mh-service/config.env to \
         {max_allowed_ms} or less (and MH_KEEPALIVE_FLOOR_MS in clientConfig.ts with it)"
    )]
    KeepaliveTooLarge {
        /// The configured keepalive interval, in milliseconds.
        keepalive_ms: u64,
        /// MH's declared `max_idle_timeout`, in milliseconds.
        idle_timeout_ms: u64,
        /// Minimum number of keepalives that must fit in one idle timeout.
        min_ratio: u64,
        /// The largest keepalive the ratio permits, in milliseconds.
        max_allowed_ms: u64,
    },
}

/// Keys this image no longer reads. Setting one is IGNORED and logged at
/// startup, so a stale override is visible rather than silently inert.
///
/// Two kinds share the list:
/// - the story-3 keys, kept in the `ConfigMap` (with `optional: true` refs) for
///   the two-deploy retirement — the previous image reads them as REQUIRED, so
///   deleting them before the rollback floor passes this image would
///   crash-loop a rollback (scheduled removal: `docs/TODO.md` §Media Path
///   Obligations, "Delete the story-3 retired config keys");
/// - `MH_REGISTER_MEETING_TIMEOUT_SECONDS` (story 4 MH-1, deleted with the
///   pending-before-registration path, ADR-0039 §3): it was optional with a
///   code default and never in the `ConfigMap`, so there is nothing to keep for
///   a rollback; it is listed only to flag an operator override.
pub const RETIRED_KEYS: [&str; 4] = [
    "MH_STREAM_COST_AUDIO_BPS",
    "MH_STREAM_COST_VIDEO_BPS",
    "MH_MAX_MUTED_SOURCES_PER_MEETING",
    "MH_REGISTER_MEETING_TIMEOUT_SECONDS",
];

/// Read and validate the shared `media-codec-profile` (story 3 R-23).
///
/// The key literals stay at each `MissingEnvVar` construction: `dt-guard
/// env-config` rule 1 keys on them.
fn parse_media_codec_profile(
    vars: &HashMap<String, String>,
) -> Result<MediaCodecProfile, ConfigError> {
    let audio_max_bitrate_bps: u64 = parse_required_number(
        "MEDIA_AUDIO_MAX_BITRATE_BPS",
        vars.get("MEDIA_AUDIO_MAX_BITRATE_BPS")
            .ok_or_else(|| ConfigError::MissingEnvVar("MEDIA_AUDIO_MAX_BITRATE_BPS".to_string()))?,
    )?;
    let audio_frame_rate_hz: u64 = parse_required_number(
        "MEDIA_AUDIO_FRAME_RATE_HZ",
        vars.get("MEDIA_AUDIO_FRAME_RATE_HZ")
            .ok_or_else(|| ConfigError::MissingEnvVar("MEDIA_AUDIO_FRAME_RATE_HZ".to_string()))?,
    )?;
    let video_max_bitrate_bps: u64 = parse_required_number(
        "MEDIA_VIDEO_MAX_BITRATE_BPS",
        vars.get("MEDIA_VIDEO_MAX_BITRATE_BPS")
            .ok_or_else(|| ConfigError::MissingEnvVar("MEDIA_VIDEO_MAX_BITRATE_BPS".to_string()))?,
    )?;
    let video_frame_rate_hz: u64 = parse_required_number(
        "MEDIA_VIDEO_FRAME_RATE_HZ",
        vars.get("MEDIA_VIDEO_FRAME_RATE_HZ")
            .ok_or_else(|| ConfigError::MissingEnvVar("MEDIA_VIDEO_FRAME_RATE_HZ".to_string()))?,
    )?;

    // The audio envelope MH's datagram send buffer is sized for at compile
    // time (ADR-0036 §11 startup-validation fallback).
    let floor = SUPPORTED_AUDIO_BITRATE_FLOOR_BPS as u64;
    let ceiling = SUPPORTED_AUDIO_BITRATE_CEILING_BPS as u64;
    if !(floor..=ceiling).contains(&audio_max_bitrate_bps) {
        return Err(ConfigError::AudioBitrateOutsideEnvelope {
            value: audio_max_bitrate_bps,
            floor,
            ceiling,
        });
    }
    if audio_frame_rate_hz != REQUIRED_AUDIO_FRAME_RATE_HZ {
        return Err(ConfigError::AudioFrameRateMismatch {
            value: audio_frame_rate_hz,
            required: REQUIRED_AUDIO_FRAME_RATE_HZ,
            frame_duration_ms: AUDIO_FRAME_DURATION_MS as u64,
        });
    }
    reject_zero(
        "MEDIA_VIDEO_MAX_BITRATE_BPS",
        video_max_bitrate_bps,
        "the derived video stream cost would ignore the bitrate MC directs (shared \
         media-codec-profile: revert that ConfigMap, it rolls MC and MH together)",
    )?;
    reject_zero(
        "MEDIA_VIDEO_FRAME_RATE_HZ",
        video_frame_rate_hz,
        "the derived video stream cost would ignore per-frame overhead (shared \
         media-codec-profile: revert that ConfigMap, it rolls MC and MH together)",
    )?;

    Ok(MediaCodecProfile {
        audio_max_bitrate_bps,
        audio_frame_rate_hz,
        video_max_bitrate_bps,
        video_frame_rate_hz,
    })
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
        // What this service registers for its peers to dial is checked here
        // by the SAME rule they apply on receipt (`https`, a canonical IP
        // literal, an address a peer can be at), so a value they would refuse
        // stops startup instead of leaving a pod that looks alive and never
        // registers.
        common::tls::require_peer_endpoint(
            "MH_GRPC_ADVERTISE_ADDRESS",
            &self.grpc_advertise_address,
            common::tls::LoopbackPeers::Refused,
        )
        .map_err(ConfigError::PlaintextInternalUrl)?;
        Ok(())
    }

    /// Load configuration from environment variables.
    ///
    /// # Errors
    ///
    /// Returns `ConfigError::MissingEnvVar` if a required variable is missing.
    /// Returns `ConfigError::InvalidValue` if a value is invalid.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_vars(&env::vars().collect())
    }

    /// Load configuration from a `HashMap` (for testing).
    ///
    /// # Errors
    ///
    /// Returns `ConfigError::MissingEnvVar` if a required variable is missing.
    /// Returns `ConfigError::InvalidValue` if a value is invalid.
    #[expect(
        clippy::too_many_lines,
        reason = "Sequential env var parsing; splitting would obscure config loading flow"
    )]
    pub fn from_vars(vars: &HashMap<String, String>) -> Result<Self, ConfigError> {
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

        let tls_cert_path = vars
            .get("MH_TLS_CERT_PATH")
            .ok_or_else(|| ConfigError::MissingEnvVar("MH_TLS_CERT_PATH".to_string()))?
            .clone();

        let tls_key_path = vars
            .get("MH_TLS_KEY_PATH")
            .ok_or_else(|| ConfigError::MissingEnvVar("MH_TLS_KEY_PATH".to_string()))?
            .clone();

        // Validate TLS cert and key files exist at startup (fail-fast)
        if !std::path::Path::new(&tls_cert_path).exists() {
            return Err(ConfigError::InvalidValue(format!(
                "MH_TLS_CERT_PATH file does not exist: {tls_cert_path}"
            )));
        }
        if !std::path::Path::new(&tls_key_path).exists() {
            return Err(ConfigError::InvalidValue(format!(
                "MH_TLS_KEY_PATH file does not exist: {tls_key_path}"
            )));
        }

        let grpc_advertise_address = vars
            .get("MH_GRPC_ADVERTISE_ADDRESS")
            .ok_or_else(|| ConfigError::MissingEnvVar("MH_GRPC_ADVERTISE_ADDRESS".to_string()))?
            .clone();

        let webtransport_advertise_address = vars
            .get("MH_WEBTRANSPORT_ADVERTISE_ADDRESS")
            .ok_or_else(|| {
                ConfigError::MissingEnvVar("MH_WEBTRANSPORT_ADVERTISE_ADDRESS".to_string())
            })?
            .clone();

        let grpc_bind_address = vars
            .get("MH_GRPC_BIND_ADDRESS")
            .ok_or_else(|| ConfigError::MissingEnvVar("MH_GRPC_BIND_ADDRESS".to_string()))?
            .clone();
        let health_bind_address = vars
            .get("MH_HEALTH_BIND_ADDRESS")
            .ok_or_else(|| ConfigError::MissingEnvVar("MH_HEALTH_BIND_ADDRESS".to_string()))?
            .clone();
        let webtransport_bind_address = vars
            .get("MH_WEBTRANSPORT_BIND_ADDRESS")
            .ok_or_else(|| ConfigError::MissingEnvVar("MH_WEBTRANSPORT_BIND_ADDRESS".to_string()))?
            .clone();
        let region = vars
            .get("MH_REGION")
            .ok_or_else(|| ConfigError::MissingEnvVar("MH_REGION".to_string()))?
            .clone();
        let gc_grpc_url = vars
            .get("GC_GRPC_URL")
            .ok_or_else(|| ConfigError::MissingEnvVar("GC_GRPC_URL".to_string()))?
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
        let mc_grpc_tls_name = vars
            .get("MC_GRPC_TLS_NAME")
            .ok_or_else(|| ConfigError::MissingEnvVar("MC_GRPC_TLS_NAME".to_string()))?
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

        // ---------------------------------------------------------------------
        // `media_dial` admission (story 4 MH-1, ADR-0039 §5). REQUIRED; out of
        // range refuses, never clamps.
        // ---------------------------------------------------------------------
        let media_dial_clock_skew_seconds = parse_in_range(
            "MH_MEDIA_DIAL_CLOCK_SKEW_SECONDS",
            vars.get("MH_MEDIA_DIAL_CLOCK_SKEW_SECONDS")
                .ok_or_else(|| {
                    ConfigError::MissingEnvVar("MH_MEDIA_DIAL_CLOCK_SKEW_SECONDS".to_string())
                })?,
            MEDIA_DIAL_CLOCK_SKEW_SECONDS_RANGE,
            "unreachable (the floor is 0)",
            "media_dial tokens would stay usable that long past expiry; fix clock drift with \
             NTP, never by raising the skew (set it in infra/services/mh-service/config.env)",
        )?;
        let max_pending_connections_per_participant = parse_in_range(
            "MH_MAX_PENDING_CONNECTIONS_PER_PARTICIPANT",
            vars.get("MH_MAX_PENDING_CONNECTIONS_PER_PARTICIPANT")
                .ok_or_else(|| {
                    ConfigError::MissingEnvVar(
                        "MH_MAX_PENDING_CONNECTIONS_PER_PARTICIPANT".to_string(),
                    )
                })?,
            PENDING_CONNECTIONS_PER_PARTICIPANT_RANGE,
            "every client dial would be declined (set it in \
             infra/services/mh-service/config.env)",
            "one participant could amplify MH->MC binding RPCs that far (ADR-0039 §5 asks for a \
             small value; set it in infra/services/mh-service/config.env)",
        )?;
        let max_pending_connections_per_participant = bound_to_usize(
            "MH_MAX_PENDING_CONNECTIONS_PER_PARTICIPANT",
            max_pending_connections_per_participant,
        )?;

        // ---------------------------------------------------------------------
        // ADR-0036 §1 explicit QUIC transport parameters, plus the termination
        // grace that drives the shutdown drain. ALL REQUIRED — no silent
        // defaults, so `dt-guard env-config` check 1 sees every one of them and
        // a missing manifest key is a loud refusal rather than an unchosen
        // value that runs forever.
        //
        // The `ConfigError::MissingEnvVar("...")` literals below are
        // guard-load-bearing; see `parse_required_number`.
        // ---------------------------------------------------------------------
        let max_connections: usize = parse_required_number(
            "MH_MAX_CONNECTIONS",
            vars.get("MH_MAX_CONNECTIONS")
                .ok_or_else(|| ConfigError::MissingEnvVar("MH_MAX_CONNECTIONS".to_string()))?,
        )?;
        reject_zero(
            "MH_MAX_CONNECTIONS",
            max_connections as u64,
            "MH would refuse every WebTransport connection at accept",
        )?;

        let max_concurrent_uni_streams: u32 = parse_required_number(
            "MH_MAX_CONCURRENT_UNI_STREAMS",
            vars.get("MH_MAX_CONCURRENT_UNI_STREAMS").ok_or_else(|| {
                ConfigError::MissingEnvVar("MH_MAX_CONCURRENT_UNI_STREAMS".to_string())
            })?,
        )?;
        reject_zero(
            "MH_MAX_CONCURRENT_UNI_STREAMS",
            u64::from(max_concurrent_uni_streams),
            "peers could never open a unidirectional stream to MH",
        )?;
        reject_above(
            "MH_MAX_CONCURRENT_UNI_STREAMS",
            u64::from(max_concurrent_uni_streams),
            u64::from(MAX_CONCURRENT_UNI_STREAMS_CEILING),
            "above quinn's own default the declaration stops tightening anything — MH would be \
             loosening a limit it declared in order to be tighter than the default (ADR-0036 §1)",
        )?;

        let datagram_send_buffer_audio_frames: usize = parse_required_number(
            "MH_DATAGRAM_BUFFER_AUDIO_FRAMES",
            vars.get("MH_DATAGRAM_BUFFER_AUDIO_FRAMES").ok_or_else(|| {
                ConfigError::MissingEnvVar("MH_DATAGRAM_BUFFER_AUDIO_FRAMES".to_string())
            })?,
        )?;

        let keepalive_interval_ms: u64 = parse_required_number(
            "MH_KEEPALIVE_INTERVAL_MS",
            vars.get("MH_KEEPALIVE_INTERVAL_MS").ok_or_else(|| {
                ConfigError::MissingEnvVar("MH_KEEPALIVE_INTERVAL_MS".to_string())
            })?,
        )?;
        // Zero is not "no keepalive configured" — in quinn a zero/absent
        // keep_alive_interval means DISABLED, so a fat-fingered 0 silently
        // stops refreshing the NAT binding of every muted participant and
        // reads as configured-on-purpose forever.
        reject_zero(
            "MH_KEEPALIVE_INTERVAL_MS",
            keepalive_interval_ms,
            "in QUIC a zero keepalive means DISABLED, which silently stops refreshing the NAT \
             binding of every muted participant (ADR-0036 §1, §5)",
        )?;

        let max_idle_timeout_ms = parse_in_range(
            "MH_MAX_IDLE_TIMEOUT_MS",
            vars.get("MH_MAX_IDLE_TIMEOUT_MS")
                .ok_or_else(|| ConfigError::MissingEnvVar("MH_MAX_IDLE_TIMEOUT_MS".to_string()))?,
            MAX_IDLE_TIMEOUT_MS_RANGE,
            "a healthy client would be idled out by a single RTT spike (and 0 means NO idle \
             timeout in QUIC); size it near MC_MH_HEARTBEAT_TIMEOUT_MS in \
             infra/services/mh-service/config.env",
            "it is sized near MC's heartbeat timeout N, which cannot exceed this; a longer idle \
             timeout only delays noticing a dead peer (set it in \
             infra/services/mh-service/config.env)",
        )?;

        let meeting_owner_silence_timeout_seconds = parse_in_range(
            "MH_MEETING_OWNER_SILENCE_TIMEOUT_SECONDS",
            vars.get("MH_MEETING_OWNER_SILENCE_TIMEOUT_SECONDS")
                .ok_or_else(|| {
                    ConfigError::MissingEnvVar(
                        "MH_MEETING_OWNER_SILENCE_TIMEOUT_SECONDS".to_string(),
                    )
                })?,
            MEETING_OWNER_SILENCE_TIMEOUT_SECONDS_RANGE,
            "a meeting could be released while its MC is merely slow; the floor spans 30 of \
             MC's largest heartbeat intervals (set it in infra/services/mh-service/config.env)",
            "capacity held by a meeting no MC owns (e.g. after an MC restart) would be reclaimed \
             only after this long (set it in infra/services/mh-service/config.env)",
        )?;
        let meeting_owner_silence_timeout =
            std::time::Duration::from_secs(meeting_owner_silence_timeout_seconds);

        let termination_grace_seconds: u64 = parse_required_number(
            "MH_TERMINATION_GRACE_SECONDS",
            vars.get("MH_TERMINATION_GRACE_SECONDS").ok_or_else(|| {
                ConfigError::MissingEnvVar("MH_TERMINATION_GRACE_SECONDS".to_string())
            })?,
        )?;

        // --- Startup validations. Each fails loudly with its own variant. ---

        // Upper end of the datagram-buffer range. Checked BEFORE the
        // frames -> bytes multiply below, which wraps silently in release
        // (`[profile.release]` sets no `overflow-checks`) and would otherwise
        // turn an absurd value into an arbitrary small buffer with no error.
        reject_above(
            "MH_DATAGRAM_BUFFER_AUDIO_FRAMES",
            datagram_send_buffer_audio_frames as u64,
            MAX_DATAGRAM_BUFFER_AUDIO_FRAMES_CEILING as u64,
            &format!(
                "the datagram send buffer is a LATENCY ceiling, and this would queue up to {}ms \
                 of audio per connection against a {MAX_DATAGRAM_BUFFER_LATENCY_MS}ms maximum \
                 (ADR-0036 §1: prefer loss to unbounded latency). It is also a per-connection \
                 allocation multiplied by MH_MAX_CONNECTIONS",
                datagram_send_buffer_audio_frames.saturating_mul(AUDIO_FRAME_DURATION_MS)
            ),
        )?;

        // V1 (ADR-0036 §1): MH's own queue must trip before quinn's buffer.
        if datagram_send_buffer_audio_frames <= EGRESS_QUEUE_FRAMES {
            return Err(ConfigError::EgressQueueDoesNotBindFirst {
                egress_queue_frames: EGRESS_QUEUE_FRAMES,
                datagram_buffer_audio_frames: datagram_send_buffer_audio_frames,
            });
        }

        // V2: the grace must leave room for the margin. This runs BEFORE the
        // drain is computed, so the subtraction below is already known safe;
        // the `saturating_sub` there is belt-and-braces on an unsigned type
        // where the failure mode would be an effectively infinite drain.
        if termination_grace_seconds <= SHUTDOWN_MARGIN_SECONDS {
            return Err(ConfigError::TerminationGraceTooSmall {
                grace_seconds: termination_grace_seconds,
                margin_seconds: SHUTDOWN_MARGIN_SECONDS,
            });
        }
        // V2b: and it must not be absurd — it is the drain budget.
        if termination_grace_seconds > MAX_TERMINATION_GRACE_SECONDS {
            return Err(ConfigError::InvalidValue(format!(
                "MH_TERMINATION_GRACE_SECONDS must be at most {MAX_TERMINATION_GRACE_SECONDS}, got \
                 {termination_grace_seconds} — it is the planned-drain budget (grace − \
                 {SHUTDOWN_MARGIN_SECONDS} s), so a draining MH would keep serving and hold its \
                 hostPort slot that long. Remediation: lower terminationGracePeriodSeconds in \
                 infra/services/mh-service/deployment.yaml (the env value is derived from it)"
            )));
        }

        // V3: a keepalive is only effective if it arrives well before the peer
        // times out. See `ConfigError::KeepaliveTooLarge` for the scope limit.
        let max_allowed_keepalive_ms = max_idle_timeout_ms / MIN_KEEPALIVE_TO_IDLE_RATIO;
        if keepalive_interval_ms > max_allowed_keepalive_ms {
            return Err(ConfigError::KeepaliveTooLarge {
                keepalive_ms: keepalive_interval_ms,
                idle_timeout_ms: max_idle_timeout_ms,
                min_ratio: MIN_KEEPALIVE_TO_IDLE_RATIO,
                max_allowed_ms: max_allowed_keepalive_ms,
            });
        }

        // Frames -> bytes, converted ONCE, upstream of every consumer.
        let quic_transport = QuicTransportParams {
            max_concurrent_uni_streams,
            datagram_send_buffer_audio_frames,
            datagram_send_buffer_bytes: datagram_send_buffer_audio_frames
                * NOMINAL_AUDIO_FRAME_BYTES,
            keepalive_interval_ms,
            max_idle_timeout_ms,
        };

        // The planned drain (ADR-0039 §7): the whole grace minus the margin,
        // derived once. V2 above already refused `grace <= margin`; the
        // `saturating_sub` is belt-and-braces on an unsigned type.
        let drain_window = drain_window_for(termination_grace_seconds);

        // ADR-0036 §8 policy bounds — REQUIRED (story 2 R-22), no code
        // default: the ConfigMap is the single home. `parse_bounded` does the
        // rest with the one message family every required integer key shares.
        //
        // THE RULE, and it is the whole rule: `MissingEnvVar(` and its string
        // literal must stay on the SAME LINE. `dt-guard env-config` discovers
        // MH's required variables by matching that construction in this file
        // (`crates/dt-guard/src/env_config.rs`), and it cannot match across a
        // line break between the two. The surrounding `.ok_or_else(...)` chain
        // may wrap freely — and does, below.
        //
        // That is why each raw value is bound at STATEMENT level rather than
        // nested inside the `parse_bounded(...)` call: nesting pushed two of
        // these past rustfmt's width, the formatter broke the line at exactly
        // that point, and the guard went blind to those two keys WHILE STILL
        // PRINTING STATUS=OK. The construction is deliberately not written out
        // in this comment — the guard reads comments too, so an illustrative
        // one is reported as a required variable no manifest declares. A unit
        // test in this module applies the guard's requirement to this file, so
        // a future re-wrap fails there rather than silently.
        let raw_max_egress_streams =
            vars.get("MH_MAX_EGRESS_STREAMS_PER_MEETING")
                .ok_or_else(|| {
                    ConfigError::MissingEnvVar("MH_MAX_EGRESS_STREAMS_PER_MEETING".to_string())
                })?;
        let raw_max_candidate_sources = vars
            .get("MH_MAX_CANDIDATE_SOURCES_PER_EGRESS")
            .ok_or_else(|| {
                ConfigError::MissingEnvVar("MH_MAX_CANDIDATE_SOURCES_PER_EGRESS".to_string())
            })?;
        let raw_max_total_edges = vars
            .get("MH_MAX_TOTAL_EGRESS_EDGES")
            .ok_or_else(|| ConfigError::MissingEnvVar("MH_MAX_TOTAL_EGRESS_EDGES".to_string()))?;
        let raw_policy_apply_timeout = vars
            .get("MH_POLICY_APPLY_TIMEOUT_MS")
            .ok_or_else(|| ConfigError::MissingEnvVar("MH_POLICY_APPLY_TIMEOUT_MS".to_string()))?;
        let raw_max_registered_meetings = vars
            .get("MH_MAX_REGISTERED_MEETINGS")
            .ok_or_else(|| ConfigError::MissingEnvVar("MH_MAX_REGISTERED_MEETINGS".to_string()))?;
        let raw_max_source_streams =
            vars.get("MH_MAX_SOURCE_STREAMS_PER_MEETING")
                .ok_or_else(|| {
                    ConfigError::MissingEnvVar("MH_MAX_SOURCE_STREAMS_PER_MEETING".to_string())
                })?;

        let policy_limits = PolicyLimits {
            max_egress_streams_per_meeting: bound_to_usize(
                "MH_MAX_EGRESS_STREAMS_PER_MEETING",
                parse_bounded(
                    "MH_MAX_EGRESS_STREAMS_PER_MEETING",
                    raw_max_egress_streams,
                    MAX_EGRESS_STREAMS_PER_MEETING_CEILING as u64,
                    "every registration carrying an egress stream would be rejected whole",
                    PRE_ALLOCATION_CONSEQUENCE,
                )?,
            )?,
            max_candidate_sources_per_egress: bound_to_usize(
                "MH_MAX_CANDIDATE_SOURCES_PER_EGRESS",
                parse_bounded(
                    "MH_MAX_CANDIDATE_SOURCES_PER_EGRESS",
                    raw_max_candidate_sources,
                    MAX_CANDIDATE_SOURCES_PER_EGRESS_CEILING as u64,
                    "every egress stream naming a source would be rejected",
                    PRE_ALLOCATION_CONSEQUENCE,
                )?,
            )?,
            max_total_egress_edges: bound_to_usize(
                "MH_MAX_TOTAL_EGRESS_EDGES",
                parse_bounded(
                    "MH_MAX_TOTAL_EGRESS_EDGES",
                    raw_max_total_edges,
                    MAX_TOTAL_EGRESS_EDGES_CEILING as u64,
                    "no registration carrying an egress edge could ever install",
                    "the aggregate bound would stop bounding the handler's routing memory",
                )?,
            )?,
            policy_apply_timeout_ms: parse_bounded(
                "MH_POLICY_APPLY_TIMEOUT_MS",
                raw_policy_apply_timeout,
                MAX_POLICY_APPLY_TIMEOUT_MS,
                "every policy apply would time out before the actor could answer",
                "above ADR-0036 §8's <=10 s re-assert cadence the await outlives the retry \
                 that would supersede it",
            )?,
            max_registered_meetings: bound_to_usize(
                "MH_MAX_REGISTERED_MEETINGS",
                parse_bounded(
                    "MH_MAX_REGISTERED_MEETINGS",
                    raw_max_registered_meetings,
                    MAX_REGISTERED_MEETINGS_CEILING as u64,
                    "every new meeting registration would be refused while the handler reports \
                     healthy",
                    "the guard would stop bounding the handler's registration map",
                )?,
            )?,
            max_source_streams_per_meeting: bound_to_usize(
                "MH_MAX_SOURCE_STREAMS_PER_MEETING",
                parse_bounded(
                    "MH_MAX_SOURCE_STREAMS_PER_MEETING",
                    raw_max_source_streams,
                    MAX_SOURCE_STREAMS_PER_MEETING_CEILING as u64,
                    "every registration declaring a source stream would be rejected whole",
                    PRE_ALLOCATION_CONSEQUENCE,
                )?,
            )?,
        };
        // Cross-key relation (carried over from the retired muted-source
        // bound): refuse to boot rather than reject large snapshots whole at
        // runtime. A floor, not a sizing guarantee — see config.env.
        if policy_limits.max_source_streams_per_meeting
            < policy_limits.max_egress_streams_per_meeting
        {
            return Err(ConfigError::SourceStreamBoundBelowEgressBound {
                sources: policy_limits.max_source_streams_per_meeting as u64,
                egress: policy_limits.max_egress_streams_per_meeting as u64,
            });
        }

        // Egress-budget admission chain (story 2 R-19, R-23) — four REQUIRED
        // keys; see the module-level "Egress-budget admission" section. Costs
        // refuse zero HERE, so the derivation's divisor is non-zero by
        // construction.
        let egress_budget_bps: u64 = parse_required_number(
            "MH_EGRESS_BUDGET_BPS",
            vars.get("MH_EGRESS_BUDGET_BPS")
                .ok_or_else(|| ConfigError::MissingEnvVar("MH_EGRESS_BUDGET_BPS".to_string()))?,
        )?;
        reject_zero(
            "MH_EGRESS_BUDGET_BPS",
            egress_budget_bps,
            "the derived stream ceiling would be 0 and MH would admit no stream at all",
        )?;
        // The shared media-codec-profile (story 3 R-23, R-24): four REQUIRED
        // reads, from which both per-stream costs are DERIVED (the retired
        // `MH_STREAM_COST_*` keys are no longer read; see `retired_keys_present`).
        let media_codec_profile = parse_media_codec_profile(vars)?;
        let stream_cost_audio_bps = derived_stream_cost_bps(
            media_codec_profile.audio_max_bitrate_bps,
            media_codec_profile.audio_frame_rate_hz,
            AUDIO_FRAME_OVERHEAD_BYTES,
        )
        .ok_or_else(|| {
            ConfigError::InvalidValue(
                "the audio stream cost derived from MEDIA_AUDIO_MAX_BITRATE_BPS and \
                 MEDIA_AUDIO_FRAME_RATE_HZ overflows"
                    .to_string(),
            )
        })?;
        let stream_cost_video_bps = derived_stream_cost_bps(
            media_codec_profile.video_max_bitrate_bps,
            media_codec_profile.video_frame_rate_hz,
            VIDEO_FRAME_OVERHEAD_BYTES,
        )
        .ok_or_else(|| {
            ConfigError::InvalidValue(
                "the video stream cost derived from MEDIA_VIDEO_MAX_BITRATE_BPS and \
                 MEDIA_VIDEO_FRAME_RATE_HZ overflows; the shared media-codec-profile ConfigMap \
                 carries an implausible value — revert it (it rolls MC and MH together)"
                    .to_string(),
            )
        })?;
        let rejection_ratio_threshold = parse_unit_ratio(
            "MH_EGRESS_REJECTION_RATIO_THRESHOLD",
            vars.get("MH_EGRESS_REJECTION_RATIO_THRESHOLD")
                .ok_or_else(|| {
                    ConfigError::MissingEnvVar("MH_EGRESS_REJECTION_RATIO_THRESHOLD".to_string())
                })?,
            "a threshold outside the ratio's own range can never be crossed (above 1.0) or is \
             always crossed (below 0.0), and a NaN compares false forever",
        )?;
        let egress_admission = EgressAdmission::derive(
            egress_budget_bps,
            stream_cost_audio_bps,
            stream_cost_video_bps,
            rejection_ratio_threshold,
            policy_limits.max_total_egress_edges,
        )?;

        // ---------------------------------------------------------------------
        // Story 3 R-21/R-23 stream-path limits and the boot memory check. ALL
        // REQUIRED (the story-2 R-23 precedent: a required read is what
        // `dt-guard env-config` check 1 sees; the shipped values live in the
        // ConfigMap INF-A landed). Out of range refuses, never clamps.
        // ---------------------------------------------------------------------
        let stream_opens = parse_in_range(
            "MH_STREAM_OPENS_PER_CONNECTION_PER_SEC",
            vars.get("MH_STREAM_OPENS_PER_CONNECTION_PER_SEC")
                .ok_or_else(|| {
                    ConfigError::MissingEnvVar("MH_STREAM_OPENS_PER_CONNECTION_PER_SEC".to_string())
                })?,
            STREAM_OPENS_PER_SEC_RANGE,
            "a publisher could never open a video group stream",
            "a connection could churn group streams faster than any keyframe cadence needs, \
             which is the stream-open flood this cap exists to bound (ADR-0036 §11)",
        )?;
        let backlog_bytes = parse_in_range(
            "MH_EGRESS_STREAM_BACKLOG_BYTES",
            vars.get("MH_EGRESS_STREAM_BACKLOG_BYTES").ok_or_else(|| {
                ConfigError::MissingEnvVar("MH_EGRESS_STREAM_BACKLOG_BYTES".to_string())
            })?,
            EGRESS_STREAM_BACKLOG_BYTES_RANGE,
            "a single keyframe would overflow it and every subscriber would be reset at every \
             group start",
            "each destination could pin that much memory, multiplied by the stream ceiling",
        )?;
        let stall_ms = parse_in_range(
            "MH_STREAM_MID_FRAME_STALL_MS",
            vars.get("MH_STREAM_MID_FRAME_STALL_MS").ok_or_else(|| {
                ConfigError::MissingEnvVar("MH_STREAM_MID_FRAME_STALL_MS".to_string())
            })?,
            STREAM_MID_FRAME_STALL_MS_RANGE,
            "ordinary network jitter would reset healthy publishers mid-frame",
            "a stalled publisher would hold every subscriber's group open that long",
        )?;
        let stream_path = StreamPathLimits {
            opens_per_connection_per_sec: u32::try_from(stream_opens).map_err(|e| {
                ConfigError::InvalidValue(format!(
                    "MH_STREAM_OPENS_PER_CONNECTION_PER_SEC={stream_opens}: {e}"
                ))
            })?,
            egress_stream_backlog_bytes: bound_to_usize(
                "MH_EGRESS_STREAM_BACKLOG_BYTES",
                backlog_bytes,
            )?,
            mid_frame_stall: Duration::from_millis(stall_ms),
        };
        let pod_memory_limit_bytes: u64 = parse_required_number(
            "MH_POD_MEMORY_LIMIT_BYTES",
            vars.get("MH_POD_MEMORY_LIMIT_BYTES").ok_or_else(|| {
                ConfigError::MissingEnvVar("MH_POD_MEMORY_LIMIT_BYTES".to_string())
            })?,
        )?;
        reject_zero(
            "MH_POD_MEMORY_LIMIT_BYTES",
            pod_memory_limit_bytes,
            "the downward-API limit is missing or the container declares no \
             resources.limits.memory, so the memory check would certify nothing",
        )?;
        let memory_budget = check_pod_memory(
            stream_path.egress_stream_backlog_bytes,
            egress_admission.stream_ceiling,
            per_connection_memory_bound_bytes(&quic_transport),
            max_connections,
            pod_memory_limit_bytes,
        )?;

        // ADR-0036 §11 media latency sampling. REQUIRED plus a hard range
        // check: above 1 silently means "observe everything" (a per-frame
        // histogram write on the hot path), below 0 silently means "observe
        // nothing".
        let media_latency_sample_ratio = parse_unit_ratio(
            "MH_MEDIA_LATENCY_SAMPLE_RATIO",
            vars.get("MH_MEDIA_LATENCY_SAMPLE_RATIO").ok_or_else(|| {
                ConfigError::MissingEnvVar("MH_MEDIA_LATENCY_SAMPLE_RATIO".to_string())
            })?,
            "above 1.0 observes every frame on the per-frame path and below 0.0 \
             observes none, which reads as a healthy quiet path",
        )?;

        // R-55: OpenTelemetry SDK configuration.
        // Enablement is an explicit boolean (OTEL_ENABLED), NOT presence of the
        // endpoint — so a populated OTLP_ENDPOINT with OTEL_ENABLED unset/false
        // stays OFF (init_otel is never called and no layer is composed).
        let otel_enabled = if let Some(value_str) = vars.get("OTEL_ENABLED") {
            match value_str.trim().to_ascii_lowercase().as_str() {
                "true" => true,
                "false" => false,
                _ => {
                    return Err(ConfigError::InvalidOtelConfig(format!(
                        "OTEL_ENABLED must be 'true' or 'false', got '{value_str}'"
                    )))
                }
            }
        } else {
            false
        };

        // Endpoint reuses the existing OTLP_ENDPOINT key (task #28 ruling).
        let otel_endpoint = vars.get("OTLP_ENDPOINT").cloned().unwrap_or_default();

        // Sample rate: PARSE-ONLY (team-lead FREEZE 2026-06-25, option X). The
        // `[0.0, 1.0]` bound has a SINGLE owner — `init_otel`
        // (common/observability/otel.rs) — which re-validates it at startup on
        // the enabled path (fail-hard at init). We do NOT duplicate the range
        // check here. Non-numeric still fails fast at load. An out-of-range
        // value is accepted at config load and only hard-fails at `init_otel`
        // when `otel_enabled=true` — intended.
        let otel_sample_rate = {
            let value_str = vars
                .get("OTEL_SAMPLE_RATE")
                .ok_or_else(|| ConfigError::MissingEnvVar("OTEL_SAMPLE_RATE".to_string()))?;
            value_str.parse::<f64>().map_err(|e| {
                ConfigError::InvalidOtelConfig(format!(
                    "OTEL_SAMPLE_RATE must be a number, got '{value_str}': {e}"
                ))
            })?
        };

        let environment = vars
            .get("DEPLOYMENT_ENVIRONMENT")
            .ok_or_else(|| ConfigError::MissingEnvVar("DEPLOYMENT_ENVIRONMENT".to_string()))?
            .clone();

        // When OTel is enabled the endpoint is required: fail fast with a clear
        // message rather than letting init_otel reject an empty/unparseable URL.
        if otel_enabled && otel_endpoint.trim().is_empty() {
            return Err(ConfigError::InvalidOtelConfig(
                "OTEL_ENABLED=true requires a non-empty OTLP_ENDPOINT".to_string(),
            ));
        }

        // Generate MH instance ID
        let handler_id = vars.get("MH_HANDLER_ID").cloned().unwrap_or_else(|| {
            let hostname = std::env::var("HOSTNAME").unwrap_or_else(|_| "unknown".to_string());
            let uuid_suffix = uuid::Uuid::new_v4().to_string();
            let short_suffix = uuid_suffix.get(..8).unwrap_or("00000000");
            format!("{DEFAULT_MH_ID_PREFIX}-{hostname}-{short_suffix}")
        });

        Ok(Config {
            grpc_bind_address,
            health_bind_address,
            webtransport_bind_address,
            region,
            gc_grpc_url,
            handler_id,
            ac_endpoint,
            ac_client_assertion_path,
            tls_cert_path,
            tls_key_path,
            grpc_advertise_address,
            webtransport_advertise_address,
            ac_jwks_url,
            internal_ca_bundle_path,
            internal_tls_cert_path,
            internal_tls_key_path,
            mc_grpc_tls_name,
            internal_tls_reload_interval,
            media_dial_clock_skew_seconds,
            max_pending_connections_per_participant,
            max_connections,
            quic_transport,
            stream_path,
            memory_budget,
            media_codec_profile,
            retired_keys_present: RETIRED_KEYS
                .iter()
                .copied()
                .filter(|key| vars.contains_key(*key))
                .collect(),
            termination_grace_seconds,
            drain_window,
            meeting_owner_silence_timeout,
            policy_limits,
            egress_admission,
            media_latency_sample_ratio,
            otel_enabled,
            otel_endpoint,
            otel_sample_rate,
            environment,
        })
    }

    /// Build the [`common::observability::otel::OtelConfig`] for `init_otel`,
    /// or `None` when `OTel` is disabled. Encodes the R-55 gating: `main` calls
    /// `init_otel` (and composes the layer) iff this returns `Some` — so the
    /// default-off path performs no collector probe and adds no `OTel` layer.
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
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    // OTel sample-rate assertions compare a parsed f64 against the exact
    // literal it was parsed from (the `OTEL_SAMPLE_RATE` value in the test
    // var set, mirroring config.env) — not a computed/accumulated float where precision loss could
    // hide a bug, so exact equality is the correct check here.
    clippy::float_cmp
)]
mod tests {
    use super::*;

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
            "MH_GRPC_ADVERTISE_ADDRESS".to_string(),
            "https://10.0.0.5:5005".to_string(),
        );
        let config = Config::from_vars(&vars).expect("config");
        config.require_tls_internal_urls().expect("https passes");

        // The advertised gRPC address is what peers dial: they refuse a host
        // name, a loopback address or a non-canonical spelling, so this
        // service refuses to start with one.
        for refused in [
            "https://mh-service.dark-tower:50052",
            "https://localhost:50052",
            "https://127.0.0.1:50052",
            "https://10.0.0.5:50052/",
        ] {
            let mut bad = vars.clone();
            bad.insert("MH_GRPC_ADVERTISE_ADDRESS".to_string(), refused.to_string());
            let err = Config::from_vars(&bad)
                .expect("loads")
                .require_tls_internal_urls()
                .expect_err(refused);
            assert!(
                err.to_string().contains("MH_GRPC_ADVERTISE_ADDRESS"),
                "{err}"
            );
        }

        for key in [
            "AC_ENDPOINT",
            "AC_JWKS_URL",
            "GC_GRPC_URL",
            "MH_GRPC_ADVERTISE_ADDRESS",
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

    #[expect(
        clippy::too_many_lines,
        reason = "one literal row per required key; splitting would hide the complete set"
    )]
    fn base_vars() -> HashMap<String, String> {
        HashMap::from([
            (
                "AC_ENDPOINT".to_string(),
                "http://localhost:8082".to_string(),
            ),
            (
                "AC_CLIENT_ASSERTION_PATH".to_string(),
                "/var/run/secrets/ac-service/token".to_string(),
            ),
            ("MH_TLS_CERT_PATH".to_string(), "/dev/null".to_string()),
            ("MH_TLS_KEY_PATH".to_string(), "/dev/null".to_string()),
            (
                "MH_GRPC_ADVERTISE_ADDRESS".to_string(),
                "https://localhost:50053".to_string(),
            ),
            (
                "MH_WEBTRANSPORT_ADVERTISE_ADDRESS".to_string(),
                "https://localhost:4434".to_string(),
            ),
            (
                "AC_JWKS_URL".to_string(),
                "http://localhost:8082/.well-known/jwks.json".to_string(),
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
                "MC_GRPC_TLS_NAME".to_string(),
                "mc-service.dark-tower.svc.cluster.local".to_string(),
            ),
            (
                "INTERNAL_TLS_RELOAD_INTERVAL_SECONDS".to_string(),
                "30".to_string(),
            ),
            // meeting-end-safety P2: REQUIRED topology/behaviour keys (no
            // Rust default); the base config.env's values.
            (
                "MH_GRPC_BIND_ADDRESS".to_string(),
                "0.0.0.0:50053".to_string(),
            ),
            (
                "MH_HEALTH_BIND_ADDRESS".to_string(),
                "0.0.0.0:8083".to_string(),
            ),
            (
                "MH_WEBTRANSPORT_BIND_ADDRESS".to_string(),
                "0.0.0.0:4434".to_string(),
            ),
            ("MH_REGION".to_string(), "us-east-1".to_string()),
            (
                "GC_GRPC_URL".to_string(),
                "http://localhost:50051".to_string(),
            ),
            (
                "MH_MEDIA_LATENCY_SAMPLE_RATIO".to_string(),
                "0.01".to_string(),
            ),
            ("OTEL_SAMPLE_RATE".to_string(), "1.0".to_string()),
            (
                "DEPLOYMENT_ENVIRONMENT".to_string(),
                "development".to_string(),
            ),
            // ADR-0036 §1 transport parameters, all REQUIRED. Values are the
            // DEPLOYED ones from `infra/services/mh-service/config.env`, so
            // a manifest/code divergence shows up here rather than only in a
            // cluster: a test fixture that invented its own numbers would keep
            // passing while production CrashLooped.
            (
                "MH_MAX_CONCURRENT_UNI_STREAMS".to_string(),
                "64".to_string(),
            ),
            (
                "MH_DATAGRAM_BUFFER_AUDIO_FRAMES".to_string(),
                "32".to_string(),
            ),
            ("MH_KEEPALIVE_INTERVAL_MS".to_string(), "2000".to_string()),
            ("MH_MAX_IDLE_TIMEOUT_MS".to_string(), "6000".to_string()),
            (
                "MH_MEETING_OWNER_SILENCE_TIMEOUT_SECONDS".to_string(),
                "900".to_string(),
            ),
            ("MH_MAX_CONNECTIONS".to_string(), "500".to_string()),
            // Kustomize-derived from each pod's own
            // `terminationGracePeriodSeconds`; 35 is what both deployments set.
            ("MH_TERMINATION_GRACE_SECONDS".to_string(), "35".to_string()),
            // ADR-0036 §8 policy bounds, REQUIRED since story 2 R-22. Deployed
            // values from the base ConfigMap, for the same reason as above.
            (
                "MH_MAX_EGRESS_STREAMS_PER_MEETING".to_string(),
                "512".to_string(),
            ),
            (
                "MH_MAX_CANDIDATE_SOURCES_PER_EGRESS".to_string(),
                "16".to_string(),
            ),
            ("MH_MAX_TOTAL_EGRESS_EDGES".to_string(), "65536".to_string()),
            ("MH_POLICY_APPLY_TIMEOUT_MS".to_string(), "1000".to_string()),
            // Registered-meeting cap (story 2 R-21), the deployed value.
            ("MH_MAX_REGISTERED_MEETINGS".to_string(), "8192".to_string()),
            // Source-stream bound (story 3), the deployed value.
            (
                "MH_MAX_SOURCE_STREAMS_PER_MEETING".to_string(),
                "1024".to_string(),
            ),
            // Egress-budget chain (story 2 R-19). The BASE ConfigMap's
            // deliberately unsized placeholder budget — it must boot (above the
            // refuse-boot floor) and nudge (below the recommended minimum).
            ("MH_EGRESS_BUDGET_BPS".to_string(), "10000000".to_string()),
            // The shared media-codec-profile, production defaults from
            // `infra/services/media-codec-profile/profile.env`.
            (
                "MEDIA_AUDIO_MAX_BITRATE_BPS".to_string(),
                "48000".to_string(),
            ),
            ("MEDIA_AUDIO_FRAME_RATE_HZ".to_string(), "50".to_string()),
            (
                "MEDIA_VIDEO_MAX_BITRATE_BPS".to_string(),
                "800000".to_string(),
            ),
            ("MEDIA_VIDEO_FRAME_RATE_HZ".to_string(), "30".to_string()),
            (
                "MH_EGRESS_REJECTION_RATIO_THRESHOLD".to_string(),
                "0.05".to_string(),
            ),
            // Story 3 MH-A2 stream-path keys, deployed values, plus the pod
            // memory limit the deployments declare (1Gi, via the downward API).
            (
                "MH_STREAM_OPENS_PER_CONNECTION_PER_SEC".to_string(),
                "10".to_string(),
            ),
            (
                "MH_EGRESS_STREAM_BACKLOG_BYTES".to_string(),
                "262144".to_string(),
            ),
            (
                "MH_STREAM_MID_FRAME_STALL_MS".to_string(),
                "1000".to_string(),
            ),
            (
                "MH_MEDIA_DIAL_CLOCK_SKEW_SECONDS".to_string(),
                "30".to_string(),
            ),
            (
                "MH_MAX_PENDING_CONNECTIONS_PER_PARTICIPANT".to_string(),
                "2".to_string(),
            ),
            (
                "MH_POD_MEMORY_LIMIT_BYTES".to_string(),
                (1_u64 << 30).to_string(),
            ),
        ])
    }

    /// Every key stories 2 and 3 make REQUIRED: the egress-chain keys, the
    /// §8 bounds, the registered-meeting cap, the source-stream bound and the
    /// four `media-codec-profile` keys. One list, iterated by both the absence
    /// and the malformed-value tests, so neither can cover a subset.
    const STORY2_REQUIRED_KEYS: [&str; 12] = [
        "MH_EGRESS_BUDGET_BPS",
        "MH_EGRESS_REJECTION_RATIO_THRESHOLD",
        "MH_MAX_EGRESS_STREAMS_PER_MEETING",
        "MH_MAX_CANDIDATE_SOURCES_PER_EGRESS",
        "MH_MAX_TOTAL_EGRESS_EDGES",
        "MH_POLICY_APPLY_TIMEOUT_MS",
        "MH_MAX_REGISTERED_MEETINGS",
        "MH_MAX_SOURCE_STREAMS_PER_MEETING",
        "MEDIA_AUDIO_MAX_BITRATE_BPS",
        "MEDIA_AUDIO_FRAME_RATE_HZ",
        "MEDIA_VIDEO_MAX_BITRATE_BPS",
        "MEDIA_VIDEO_FRAME_RATE_HZ",
    ];

    /// Derive with fixed costs and a budget chosen so the ceiling is exactly
    /// `ceiling` (budget = ceiling × the larger cost).
    fn derive_ceiling(ceiling: u64) -> Result<EgressAdmission, ConfigError> {
        EgressAdmission::derive(ceiling * 2_500_000, 90_000, 2_500_000, 0.05, 65_536)
    }

    // =========================================================================
    // ADR-0036 §1: explicit transport parameters, required env vars, and the
    // derived shutdown drain.
    // =========================================================================

    /// Assert that removing `key` from an otherwise-valid environment produces
    /// a `MissingEnvVar` naming exactly that key.
    ///
    /// The var name is checked, not just the variant: a required var that
    /// reports the *wrong* name sends an operator to edit the wrong `ConfigMap`
    /// key, and in a `CrashLoop` this message is the only diagnostic they get
    /// (config load happens before the tracing subscriber exists).
    fn assert_required(key: &str) {
        let mut vars = base_vars();
        vars.remove(key);
        let result = Config::from_vars(&vars);
        match result {
            Err(ConfigError::MissingEnvVar(name)) => assert_eq!(name, key),
            other => panic!("{key} must be REQUIRED; got {other:?}"),
        }
    }

    #[test]
    fn missing_max_concurrent_uni_streams_is_a_loud_refusal() {
        assert_required("MH_MAX_CONCURRENT_UNI_STREAMS");
    }

    #[test]
    fn missing_datagram_buffer_audio_frames_is_a_loud_refusal() {
        assert_required("MH_DATAGRAM_BUFFER_AUDIO_FRAMES");
    }

    #[test]
    fn missing_keepalive_interval_is_a_loud_refusal() {
        assert_required("MH_KEEPALIVE_INTERVAL_MS");
    }

    #[test]
    fn missing_idle_timeout_is_a_loud_refusal() {
        assert_required("MH_MAX_IDLE_TIMEOUT_MS");
    }

    #[test]
    fn missing_owner_silence_timeout_is_a_loud_refusal() {
        // REQUIRED, no code default: 900 lives in config.env only.
        assert_required("MH_MEETING_OWNER_SILENCE_TIMEOUT_SECONDS");
    }

    #[test]
    fn missing_termination_grace_is_a_loud_refusal() {
        assert_required("MH_TERMINATION_GRACE_SECONDS");
    }

    #[test]
    fn missing_max_connections_is_a_loud_refusal() {
        // Regression pin for the R-22 defect: this key was previously absent
        // from every manifest AND silently defaulted to 10,000 in code, so
        // nothing anywhere reported that the live bound was chosen by nobody.
        assert_required("MH_MAX_CONNECTIONS");
    }

    #[test]
    fn a_malformed_value_is_rejected_never_silently_defaulted() {
        // The `unwrap_or(DEFAULT_MAX_CONNECTIONS)` idiom this change deleted
        // swallowed exactly this input. A bound that quietly reverts is a bound
        // nobody can rely on.
        for key in [
            "MH_MAX_CONCURRENT_UNI_STREAMS",
            "MH_DATAGRAM_BUFFER_AUDIO_FRAMES",
            "MH_KEEPALIVE_INTERVAL_MS",
            "MH_MAX_IDLE_TIMEOUT_MS",
            "MH_MEETING_OWNER_SILENCE_TIMEOUT_SECONDS",
            "MH_TERMINATION_GRACE_SECONDS",
            "MH_MAX_CONNECTIONS",
        ] {
            let mut vars = base_vars();
            vars.insert(key.to_string(), "not-a-number".to_string());
            match Config::from_vars(&vars) {
                Err(ConfigError::InvalidValue(msg)) => {
                    assert!(msg.contains(key), "message must name the var: {msg}");
                    // Error Context Preservation: the offending text survives,
                    // so an operator sees WHAT was wrong, not merely that
                    // something was.
                    assert!(
                        msg.contains("not-a-number"),
                        "message must carry the offending value: {msg}"
                    );
                }
                other => panic!("{key}='not-a-number' must be rejected; got {other:?}"),
            }
        }
    }

    // ---- frames -> bytes -----------------------------------------------------

    #[test]
    fn nominal_audio_frame_bytes_is_the_component_sum_not_a_literal() {
        // Deliberately re-derived from `media-protocol`'s exported components
        // rather than compared against 240. A frame-header layout change must break
        // THIS test (and the compile-time header-region pin), not silently
        // resize a live buffer.
        let expected = NOMINAL_OPUS_PAYLOAD_BYTES
            + media_protocol::frame::SFRAME_OBJECT_OVERHEAD_BYTES
            + media_protocol::frame::PUBLISHER_FIXED_PREFIX_SIZE
            + media_protocol::frame::WRAPPED_TRANSMIT_KEY_SIZE
            + media_protocol::frame::EXT_LENGTH_FIELD_SIZE
            + media_protocol::frame::RELAY_REGION_SIZE
            + media_protocol::frame::SIGNATURE_SIZE;
        assert_eq!(NOMINAL_AUDIO_FRAME_BYTES, expected);

        // ...and it is emphatically NOT the §2 ingress DoS ceiling. Two
        // constants, two jobs: conflating them would give a 32 MiB
        // per-connection send buffer.
        const {
            assert!(NOMINAL_AUDIO_FRAME_BYTES < media_protocol::frame::MAX_PAYLOAD_BYTES / 1000);
        }
    }

    #[test]
    fn frames_convert_to_bytes_once_at_load() {
        let mut vars = base_vars();
        vars.insert(
            "MH_DATAGRAM_BUFFER_AUDIO_FRAMES".to_string(),
            "32".to_string(),
        );
        let config = Config::from_vars(&vars).expect("config should load");

        assert_eq!(config.quic_transport.datagram_send_buffer_audio_frames, 32);
        assert_eq!(
            config.quic_transport.datagram_send_buffer_bytes,
            32 * NOMINAL_AUDIO_FRAME_BYTES
        );
        // Both links survive to the log line, and the ms figure is the one
        // ADR-0036 §1 reasons with.
        assert_eq!(
            config.quic_transport.datagram_send_buffer_ms(),
            32 * AUDIO_FRAME_DURATION_MS
        );
    }

    #[test]
    fn the_buffer_holds_at_most_its_budget_across_the_whole_bitrate_range() {
        // THE assertion that would have caught the mistake this change actually
        // made in review: sizing the constant at the bitrate range's CEILING
        // rather than its floor.
        //
        // Byte-level checks are blind to it — 32 x 240 = 7,680 and 32 x 280 =
        // 8,960 are both plausible buffer sizes. What separates them is HELD
        // FRAMES at the smallest real frame, because `datagram_send_buffer_size`
        // is a latency ceiling, not a capacity guarantee (ADR-0036 §1: "prefer
        // loss to unbounded latency"). Held frames = buffer / actual frame, so
        // the worst case is the SMALLEST frame, i.e. the LOWEST bitrate.
        let frames = 32usize;
        let buffer_bytes = frames * NOMINAL_AUDIO_FRAME_BYTES;

        let frame_bytes_at = |bps: usize| {
            bps * AUDIO_FRAME_DURATION_MS / (8 * 1000)
                + (NOMINAL_AUDIO_FRAME_BYTES - NOMINAL_OPUS_PAYLOAD_BYTES)
        };

        for bps in [
            SUPPORTED_AUDIO_BITRATE_FLOOR_BPS,
            SUPPORTED_AUDIO_BITRATE_CEILING_BPS,
        ] {
            let held = buffer_bytes / frame_bytes_at(bps);
            assert!(
                held <= frames,
                "at {bps} bps the buffer holds {held} frames, over the {frames}-frame budget: \
                 NOMINAL_AUDIO_FRAME_BYTES has been sized at the bitrate CEILING instead of the \
                 FLOOR"
            );
        }

        // And the budget is exactly met at the floor — so it is a real bound
        // rather than one satisfied by being pessimistic everywhere.
        assert_eq!(
            buffer_bytes / frame_bytes_at(SUPPORTED_AUDIO_BITRATE_FLOOR_BPS),
            frames
        );
    }

    // ---- hard ceilings (SEC-1) -----------------------------------------------

    #[test]
    fn datagram_buffer_frames_has_a_derived_upper_bound() {
        // A `> 0` check alone would accept every value below. The three that
        // matter, none of which the egress-queue validation alone would catch:
        //   3200  -> ~377 MB across 500 connections, BOOTS CLEAN
        //   32000 -> ~3.8 GB, OOMKill (SIGKILL, which voids the drain window)
        //   >89 s of queued audio -> strictly WORSE than the quinn default this
        //                            whole task exists to replace
        let mut vars = base_vars();
        for absurd in ["3200", "32000", "4444"] {
            vars.insert(
                "MH_DATAGRAM_BUFFER_AUDIO_FRAMES".to_string(),
                absurd.to_string(),
            );
            match Config::from_vars(&vars) {
                Err(ConfigError::InvalidValue(msg)) => {
                    assert!(msg.contains("MH_DATAGRAM_BUFFER_AUDIO_FRAMES"), "{msg}");
                    // The refusal must say what LATENCY it protects, not just
                    // quote a frame count nobody can evaluate.
                    assert!(msg.contains("ms of audio"), "must name the latency: {msg}");
                }
                other => panic!("{absurd} frames must be refused; got {other:?}"),
            }
        }
    }

    #[test]
    fn the_datagram_buffer_ceiling_is_derived_from_a_latency_not_typed() {
        assert_eq!(
            MAX_DATAGRAM_BUFFER_AUDIO_FRAMES_CEILING,
            MAX_DATAGRAM_BUFFER_LATENCY_MS / AUDIO_FRAME_DURATION_MS
        );
        // Boundary: at the ceiling accepted, one above refused.
        let mut vars = base_vars();
        vars.insert(
            "MH_DATAGRAM_BUFFER_AUDIO_FRAMES".to_string(),
            MAX_DATAGRAM_BUFFER_AUDIO_FRAMES_CEILING.to_string(),
        );
        assert!(
            Config::from_vars(&vars).is_ok(),
            "the ceiling itself must load"
        );

        vars.insert(
            "MH_DATAGRAM_BUFFER_AUDIO_FRAMES".to_string(),
            (MAX_DATAGRAM_BUFFER_AUDIO_FRAMES_CEILING + 1).to_string(),
        );
        assert!(matches!(
            Config::from_vars(&vars),
            Err(ConfigError::InvalidValue(_))
        ));
    }

    #[test]
    fn the_ceiling_forbids_configuring_something_worse_than_the_quinn_default() {
        // quinn's unchosen 1 MiB default is ~4,443 frames (~89 s of queued
        // audio). The ceiling must sit well below it, or MH could be configured
        // into a state strictly worse than the default this task replaces.
        let quinn_default_frames = 1_048_576 / NOMINAL_AUDIO_FRAME_BYTES;
        assert!(
            MAX_DATAGRAM_BUFFER_AUDIO_FRAMES_CEILING < quinn_default_frames,
            "ceiling {MAX_DATAGRAM_BUFFER_AUDIO_FRAMES_CEILING} must be below quinn's \
             {quinn_default_frames}-frame default"
        );
    }

    #[test]
    fn uni_streams_may_not_exceed_quinns_own_default() {
        // Above quinn's default the declaration stops tightening anything —
        // MH would be loosening a limit it declared in order to be tighter.
        assert_eq!(
            MAX_CONCURRENT_UNI_STREAMS_CEILING,
            QUINN_DEFAULT_MAX_CONCURRENT_UNI_STREAMS
        );
        let mut vars = base_vars();

        vars.insert(
            "MH_MAX_CONCURRENT_UNI_STREAMS".to_string(),
            MAX_CONCURRENT_UNI_STREAMS_CEILING.to_string(),
        );
        assert!(
            Config::from_vars(&vars).is_ok(),
            "equal to the default is still a CHOICE and must be allowed"
        );

        vars.insert(
            "MH_MAX_CONCURRENT_UNI_STREAMS".to_string(),
            (MAX_CONCURRENT_UNI_STREAMS_CEILING + 1).to_string(),
        );
        match Config::from_vars(&vars) {
            Err(ConfigError::InvalidValue(msg)) => {
                assert!(msg.contains("MH_MAX_CONCURRENT_UNI_STREAMS"), "{msg}");
                assert!(
                    msg.contains("infra/services/mh-service/config.env"),
                    "must name where to fix it: {msg}"
                );
            }
            other => panic!("above quinn's default must be refused; got {other:?}"),
        }
    }

    #[test]
    fn the_deployed_values_sit_inside_every_ceiling() {
        // Guards against a ceiling that would CrashLoop production the moment
        // it landed — the failure mode a hard bound can introduce by itself.
        let config = Config::from_vars(&base_vars()).expect("deployed values must load");
        assert!(
            config.quic_transport.datagram_send_buffer_audio_frames
                <= MAX_DATAGRAM_BUFFER_AUDIO_FRAMES_CEILING
        );
        assert!(
            config.quic_transport.max_concurrent_uni_streams <= MAX_CONCURRENT_UNI_STREAMS_CEILING
        );
    }

    #[test]
    fn all_nine_numeric_vars_explain_a_malformed_value_the_same_way() {
        // F3 regression pin: `parse_bounded` delegates to
        // `parse_required_number`, so required and optional vars cannot drift
        // into explaining the same rejection two different ways — and the §8
        // bounds no longer DISCARD the underlying parse error.
        let mut vars = base_vars();
        vars.insert(
            "MH_MAX_EGRESS_STREAMS_PER_MEETING".to_string(),
            "not-a-number".to_string(),
        );
        match Config::from_vars(&vars) {
            Err(ConfigError::InvalidValue(msg)) => {
                assert!(msg.contains("MH_MAX_EGRESS_STREAMS_PER_MEETING"), "{msg}");
                assert!(msg.contains("not-a-number"), "{msg}");
                assert!(
                    msg.contains("invalid digit"),
                    "the underlying parse error must survive, as it does for required vars: {msg}"
                );
            }
            other => panic!("malformed §8 bound must be rejected; got {other:?}"),
        }
    }

    // ---- startup validations -------------------------------------------------

    #[test]
    fn egress_queue_must_bind_before_the_transport_ceiling() {
        // Boundary on both sides: equal is a refusal (the app queue would trip
        // no earlier than quinn's), one more is accepted.
        let mut vars = base_vars();
        vars.insert(
            "MH_DATAGRAM_BUFFER_AUDIO_FRAMES".to_string(),
            EGRESS_QUEUE_FRAMES.to_string(),
        );
        match Config::from_vars(&vars) {
            Err(ConfigError::EgressQueueDoesNotBindFirst {
                egress_queue_frames,
                datagram_buffer_audio_frames,
            }) => {
                assert_eq!(egress_queue_frames, EGRESS_QUEUE_FRAMES);
                assert_eq!(datagram_buffer_audio_frames, EGRESS_QUEUE_FRAMES);
            }
            other => panic!("equal frames must be refused; got {other:?}"),
        }

        vars.insert(
            "MH_DATAGRAM_BUFFER_AUDIO_FRAMES".to_string(),
            (EGRESS_QUEUE_FRAMES + 1).to_string(),
        );
        assert!(
            Config::from_vars(&vars).is_ok(),
            "one frame above must load"
        );
    }

    #[test]
    fn the_zero_termination_grace_sentinel_refuses_to_start() {
        // `"0"` is what the MH template (`deployment.yaml`) ships as a literal; the
        // kustomize `replacements:` block overwrites it at build time. A pod
        // that actually reads 0 was deployed with `apply -f` instead of
        // `apply -k`, and must refuse rather than drain for an unchosen window.
        let mut vars = base_vars();
        vars.insert("MH_TERMINATION_GRACE_SECONDS".to_string(), "0".to_string());
        match Config::from_vars(&vars) {
            Err(ConfigError::TerminationGraceTooSmall {
                grace_seconds,
                margin_seconds,
            }) => {
                assert_eq!(grace_seconds, 0);
                assert_eq!(margin_seconds, SHUTDOWN_MARGIN_SECONDS);
            }
            other => panic!("the 0 sentinel must be refused; got {other:?}"),
        }
    }

    #[test]
    fn termination_grace_must_exceed_the_shutdown_margin() {
        let mut vars = base_vars();

        // Equal is a refusal: no room at all for teardown before SIGKILL.
        vars.insert(
            "MH_TERMINATION_GRACE_SECONDS".to_string(),
            SHUTDOWN_MARGIN_SECONDS.to_string(),
        );
        assert!(matches!(
            Config::from_vars(&vars),
            Err(ConfigError::TerminationGraceTooSmall { .. })
        ));

        // One second more is accepted, and NOT the stricter
        // `grace > MARGIN + 1`: the invariant is `drain + MARGIN <= grace`,
        // which holds here (1 + 5 = 6). Refusing this would reject a safe
        // configuration.
        vars.insert(
            "MH_TERMINATION_GRACE_SECONDS".to_string(),
            (SHUTDOWN_MARGIN_SECONDS + 1).to_string(),
        );
        assert!(Config::from_vars(&vars).is_ok());
    }

    #[test]
    fn termination_grace_has_a_ceiling() {
        let mut vars = base_vars();
        vars.insert(
            "MH_TERMINATION_GRACE_SECONDS".to_string(),
            MAX_TERMINATION_GRACE_SECONDS.to_string(),
        );
        let config = Config::from_vars(&vars).expect("the ceiling itself is accepted");
        assert_eq!(
            config.drain_window.as_secs(),
            MAX_TERMINATION_GRACE_SECONDS - SHUTDOWN_MARGIN_SECONDS
        );
        vars.insert(
            "MH_TERMINATION_GRACE_SECONDS".to_string(),
            (MAX_TERMINATION_GRACE_SECONDS + 1).to_string(),
        );
        match Config::from_vars(&vars) {
            Err(ConfigError::InvalidValue(msg)) => {
                assert!(msg.contains("MH_TERMINATION_GRACE_SECONDS"), "{msg}");
                assert!(msg.contains("3601"), "names the value: {msg}");
            }
            other => panic!("ceiling + 1 must be refused; got {other:?}"),
        }
    }

    #[test]
    fn a_zero_keepalive_is_refused_because_zero_means_disabled() {
        // In QUIC a zero/absent keepalive means DISABLED, so this would
        // silently stop refreshing the NAT binding of every muted participant
        // and read as configured-on-purpose forever (ADR-0036 §1, §5).
        let mut vars = base_vars();
        vars.insert("MH_KEEPALIVE_INTERVAL_MS".to_string(), "0".to_string());
        match Config::from_vars(&vars) {
            Err(ConfigError::InvalidValue(msg)) => {
                assert!(msg.contains("MH_KEEPALIVE_INTERVAL_MS"), "{msg}");
                assert!(msg.contains("DISABLED"), "must say what zero DOES: {msg}");
            }
            other => panic!("zero keepalive must be refused; got {other:?}"),
        }
    }

    /// Ratio boundary, at a NON-deployed idle value (7500 ms, never the
    /// retired 30 s constant), so the check provably reads the configured key.
    #[test]
    fn keepalive_must_leave_room_for_a_lost_packet_before_the_idle_timeout() {
        let idle_ms: u64 = 7_500;
        let mut vars = base_vars();
        vars.insert("MH_MAX_IDLE_TIMEOUT_MS".to_string(), idle_ms.to_string());

        // idle == 3 x keepalive: accepted (three keepalives fit).
        vars.insert(
            "MH_KEEPALIVE_INTERVAL_MS".to_string(),
            (idle_ms / MIN_KEEPALIVE_TO_IDLE_RATIO).to_string(),
        );
        assert!(Config::from_vars(&vars).is_ok(), "1:3 must be accepted");

        // idle == 3 x keepalive - 1 (keepalive one ms too large): refused.
        let keepalive = idle_ms / MIN_KEEPALIVE_TO_IDLE_RATIO + 1;
        vars.insert(
            "MH_KEEPALIVE_INTERVAL_MS".to_string(),
            keepalive.to_string(),
        );
        match Config::from_vars(&vars) {
            Err(ConfigError::KeepaliveTooLarge {
                keepalive_ms,
                idle_timeout_ms,
                min_ratio,
                max_allowed_ms,
            }) => {
                assert_eq!(keepalive_ms, keepalive);
                assert_eq!(idle_timeout_ms, idle_ms);
                assert_eq!(min_ratio, MIN_KEEPALIVE_TO_IDLE_RATIO);
                // The message must tell the operator the number to type, not
                // just that the one they typed was wrong.
                assert_eq!(max_allowed_ms, idle_ms / MIN_KEEPALIVE_TO_IDLE_RATIO);
            }
            other => panic!("one ms past 1:3 must be refused; got {other:?}"),
        }
    }

    #[test]
    fn the_idle_timeout_is_range_checked_at_both_edges() {
        let (floor, cap) = MAX_IDLE_TIMEOUT_MS_RANGE;
        assert_eq!((floor, cap), (1_000, 30_000), "the documented range");
        for (idle, ok) in [
            (999_u64, false),
            (1_000, true),
            (30_000, true),
            (30_001, false),
            (0, false),
        ] {
            let mut vars = base_vars();
            vars.insert("MH_MAX_IDLE_TIMEOUT_MS".to_string(), idle.to_string());
            // A keepalive that satisfies the ratio at every accepted value, so
            // only the range decides.
            vars.insert(
                "MH_KEEPALIVE_INTERVAL_MS".to_string(),
                (floor / MIN_KEEPALIVE_TO_IDLE_RATIO).to_string(),
            );
            match Config::from_vars(&vars) {
                Ok(config) => {
                    assert!(ok, "{idle} must be refused");
                    assert_eq!(config.quic_transport.max_idle_timeout_ms, idle);
                }
                Err(ConfigError::InvalidValue(msg)) => {
                    assert!(!ok, "{idle} must load: {msg}");
                    assert!(msg.contains("MH_MAX_IDLE_TIMEOUT_MS"), "{msg}");
                    assert!(msg.contains(&idle.to_string()), "names the value: {msg}");
                }
                Err(other) => panic!("{idle}: unexpected {other:?}"),
            }
        }
        let mut vars = base_vars();
        vars.insert("MH_MAX_IDLE_TIMEOUT_MS".to_string(), "6s".to_string());
        assert!(matches!(
            Config::from_vars(&vars),
            Err(ConfigError::InvalidValue(_))
        ));
    }

    #[test]
    fn the_owner_silence_timeout_is_range_checked_at_both_edges() {
        assert_eq!(MEETING_OWNER_SILENCE_TIMEOUT_SECONDS_RANGE, (300, 3600));
        for (secs, ok) in [
            ("299", false),
            ("300", true),
            ("3600", true),
            ("3601", false),
            ("", false),
            ("fifteen", false),
        ] {
            let mut vars = base_vars();
            vars.insert(
                "MH_MEETING_OWNER_SILENCE_TIMEOUT_SECONDS".to_string(),
                secs.to_string(),
            );
            match Config::from_vars(&vars) {
                Ok(config) => {
                    assert!(ok, "{secs:?} must be refused");
                    assert_eq!(
                        config.meeting_owner_silence_timeout.as_secs().to_string(),
                        secs
                    );
                }
                Err(ConfigError::InvalidValue(msg)) => {
                    assert!(!ok, "{secs:?} must load: {msg}");
                    assert!(
                        msg.contains("MH_MEETING_OWNER_SILENCE_TIMEOUT_SECONDS"),
                        "{msg}"
                    );
                }
                Err(other) => panic!("{secs:?}: unexpected {other:?}"),
            }
        }
    }

    /// The real `config.env` files: MH's keepalive/idle pair satisfies the
    /// ratio, and MH's idle timeout EQUALS MC's N (ADR-0039 §7/§8: the
    /// client-loss evidence is interpretable only when the two match; the
    /// deployed relationship is stated once, here and in env-test 01). Reads
    /// the files, so a manifest edit that breaks either fails at Layer 4
    /// rather than as a production `CrashLoopBackOff`.
    #[test]
    fn the_deployed_idle_keepalive_and_n_are_consistent() {
        let mh = env_file(include_str!(
            "../../../infra/services/mh-service/config.env"
        ));
        let mc = env_file(include_str!(
            "../../../infra/services/mc-service/config.env"
        ));
        let key = |file: &HashMap<String, String>, name: &str| -> u64 {
            file.get(name)
                .unwrap_or_else(|| panic!("{name} is defined"))
                .parse()
                .expect("numeric")
        };
        let keepalive = key(&mh, "MH_KEEPALIVE_INTERVAL_MS");
        let idle = key(&mh, "MH_MAX_IDLE_TIMEOUT_MS");
        let n = key(&mc, "MC_MH_HEARTBEAT_TIMEOUT_MS");
        assert_eq!(
            idle, n,
            "MH_MAX_IDLE_TIMEOUT_MS ({idle}) must equal MC_MH_HEARTBEAT_TIMEOUT_MS ({n}): \
             retune both together"
        );
        assert!(
            keepalive * MIN_KEEPALIVE_TO_IDLE_RATIO <= idle,
            "ZERO-HEADROOM BOUNDARY CROSSED: MH_KEEPALIVE_INTERVAL_MS ({keepalive}) x \
             {MIN_KEEPALIVE_TO_IDLE_RATIO} exceeds MH_MAX_IDLE_TIMEOUT_MS ({idle}); every MH \
             would refuse to start. Lower the keepalive (and MH_KEEPALIVE_FLOOR_MS) in the SAME \
             change; do not relax the ratio."
        );
        let owner = key(&mh, "MH_MEETING_OWNER_SILENCE_TIMEOUT_SECONDS");
        let (lo, hi) = MEETING_OWNER_SILENCE_TIMEOUT_SECONDS_RANGE;
        assert!((lo..=hi).contains(&owner), "owner silence {owner} in range");
        // The fixture mirrors the deployed values, so the two cannot drift.
        let base = base_vars();
        for (name, value) in [
            ("MH_KEEPALIVE_INTERVAL_MS", keepalive),
            ("MH_MAX_IDLE_TIMEOUT_MS", idle),
            ("MH_MEETING_OWNER_SILENCE_TIMEOUT_SECONDS", owner),
        ] {
            assert_eq!(base[name], value.to_string(), "base_vars {name}");
        }
    }

    // ---- derived drain window ------------------------------------------------

    #[test]
    fn the_drain_is_the_whole_grace_minus_the_margin_with_no_cap() {
        // grace 35 -> 30 s (the retired settle cap made this 2 s: this is the
        // discriminating case), grace 6 -> 1 s.
        for (grace, drain) in [(35_u64, 30_u64), (6, 1), (120, 115)] {
            let mut vars = base_vars();
            vars.insert(
                "MH_TERMINATION_GRACE_SECONDS".to_string(),
                grace.to_string(),
            );
            let config = Config::from_vars(&vars).expect("valid grace must load");
            assert_eq!(config.termination_grace_seconds, grace);
            assert_eq!(config.drain_window, std::time::Duration::from_secs(drain));
            assert_eq!(drain + SHUTDOWN_MARGIN_SECONDS, grace);
        }
    }

    // ---- negotiated wire limit ----------------------------------------------

    #[test]
    fn the_advertised_max_datagram_frame_size_clears_a_real_audio_frame() {
        let config = Config::from_vars(&base_vars()).expect("config should load");
        // quinn advertises min(receive buffer, u16::MAX).
        assert_eq!(
            config.quic_transport.max_datagram_frame_size_bytes(),
            DATAGRAM_RECEIVE_BUFFER_BYTES
        );
        // The compile-time pin already guarantees the floor; this asserts the
        // consequence an operator cares about, in the direction they think in.
        assert!(config.quic_transport.max_datagram_frame_size_bytes() > NOMINAL_AUDIO_FRAME_BYTES);
    }

    #[test]
    fn test_from_vars_success_with_defaults() {
        let vars = base_vars();

        let config = Config::from_vars(&vars).expect("Config should load successfully");

        assert_eq!(config.grpc_bind_address, "0.0.0.0:50053");
        assert_eq!(config.health_bind_address, "0.0.0.0:8083");
        assert_eq!(config.webtransport_bind_address, "0.0.0.0:4434");
        assert_eq!(config.region, "us-east-1");
        assert_eq!(config.gc_grpc_url, "http://localhost:50051");
        assert!(config.handler_id.starts_with("mh-"));
        assert_eq!(config.ac_endpoint, "http://localhost:8082");
        assert_eq!(
            config.ac_client_assertion_path,
            "/var/run/secrets/ac-service/token"
        );
        assert_eq!(config.grpc_advertise_address, "https://localhost:50053");
        assert_eq!(
            config.webtransport_advertise_address,
            "https://localhost:4434"
        );
        assert_eq!(
            config.ac_jwks_url,
            "http://localhost:8082/.well-known/jwks.json"
        );
        assert_eq!(config.media_dial_clock_skew_seconds, 30);
        assert_eq!(config.max_pending_connections_per_participant, 2);
        // `max_connections` is REQUIRED and has no default to assert; its
        // required-ness is covered by `missing_max_connections_is_a_loud_refusal`.
        assert_eq!(config.max_connections, 500);
    }

    #[test]
    fn test_from_vars_success_with_custom_values() {
        let mut vars = base_vars();
        vars.insert(
            "MH_GRPC_BIND_ADDRESS".to_string(),
            "127.0.0.1:50054".to_string(),
        );
        vars.insert(
            "MH_HEALTH_BIND_ADDRESS".to_string(),
            "127.0.0.1:8084".to_string(),
        );
        vars.insert(
            "MH_WEBTRANSPORT_BIND_ADDRESS".to_string(),
            "127.0.0.1:4435".to_string(),
        );
        vars.insert("MH_REGION".to_string(), "eu-west-1".to_string());
        vars.insert("GC_GRPC_URL".to_string(), "http://gc:50051".to_string());
        // The retired key is IGNORED, never read: setting it changes nothing.
        vars.insert("MH_MAX_STREAMS".to_string(), "500".to_string());
        vars.insert("MH_HANDLER_ID".to_string(), "mh-custom-001".to_string());

        let config = Config::from_vars(&vars).expect("Config should load successfully");

        assert_eq!(config.grpc_bind_address, "127.0.0.1:50054");
        assert_eq!(config.health_bind_address, "127.0.0.1:8084");
        assert_eq!(config.webtransport_bind_address, "127.0.0.1:4435");
        assert_eq!(config.region, "eu-west-1");
        assert_eq!(config.gc_grpc_url, "http://gc:50051");
        assert_eq!(
            config.egress_admission.stream_ceiling, 12,
            "MH_MAX_STREAMS is retired: the advertised ceiling is derived from the budget"
        );
        assert_eq!(config.handler_id, "mh-custom-001");
    }

    #[test]
    fn test_handler_id_custom_value() {
        let mut vars = base_vars();
        vars.insert("MH_HANDLER_ID".to_string(), "mh-us-east-1-001".to_string());

        let config = Config::from_vars(&vars).expect("Config should load successfully");
        assert_eq!(config.handler_id, "mh-us-east-1-001");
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
    fn test_from_vars_missing_tls_cert_path() {
        let mut vars = base_vars();
        vars.remove("MH_TLS_CERT_PATH");

        let result = Config::from_vars(&vars);
        assert!(matches!(result, Err(ConfigError::MissingEnvVar(v)) if v == "MH_TLS_CERT_PATH"));
    }

    #[test]
    fn test_from_vars_missing_tls_key_path() {
        let mut vars = base_vars();
        vars.remove("MH_TLS_KEY_PATH");

        let result = Config::from_vars(&vars);
        assert!(matches!(result, Err(ConfigError::MissingEnvVar(v)) if v == "MH_TLS_KEY_PATH"));
    }

    #[test]
    fn test_from_vars_tls_cert_path_nonexistent() {
        let mut vars = base_vars();
        vars.insert(
            "MH_TLS_CERT_PATH".to_string(),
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
            "MH_TLS_KEY_PATH".to_string(),
            "/nonexistent/key.pem".to_string(),
        );

        let result = Config::from_vars(&vars);
        assert!(
            matches!(result, Err(ConfigError::InvalidValue(msg)) if msg.contains("does not exist"))
        );
    }

    #[test]
    fn test_debug_shows_the_token_path_and_holds_no_secret() {
        let vars = base_vars();
        let config = Config::from_vars(&vars).expect("Config should load successfully");

        let debug_output = format!("{config:?}");

        // MH's config holds no secret at all (ADR-0041 §3): its credential to
        // AC is a file, and only the file's PATH is here.
        assert!(!debug_output.contains("[REDACTED]"));
        assert!(debug_output.contains("/var/run/secrets/ac-service/token"));
        assert!(debug_output.contains("http://localhost:8082"));
    }

    #[test]
    fn test_oauth_config_loaded_correctly() {
        let vars = base_vars();
        let config = Config::from_vars(&vars).expect("Config should load successfully");

        assert_eq!(config.ac_endpoint, "http://localhost:8082");
        assert_eq!(
            config.ac_client_assertion_path,
            "/var/run/secrets/ac-service/token"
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
        vars.remove("MH_GRPC_ADVERTISE_ADDRESS");

        let result = Config::from_vars(&vars);
        assert!(
            matches!(result, Err(ConfigError::MissingEnvVar(v)) if v == "MH_GRPC_ADVERTISE_ADDRESS")
        );
    }

    #[test]
    fn test_from_vars_missing_webtransport_advertise_address() {
        let mut vars = base_vars();
        vars.remove("MH_WEBTRANSPORT_ADVERTISE_ADDRESS");

        let result = Config::from_vars(&vars);
        assert!(
            matches!(result, Err(ConfigError::MissingEnvVar(v)) if v == "MH_WEBTRANSPORT_ADVERTISE_ADDRESS")
        );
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
        vars.insert(
            "AC_JWKS_URL".to_string(),
            "ftp://localhost:8082/.well-known/jwks.json".to_string(),
        );

        let result = Config::from_vars(&vars);
        assert!(
            matches!(&result, Err(ConfigError::InvalidValue(msg)) if msg.contains("http://") && msg.contains("https://")),
            "Expected InvalidValue error for non-http scheme, got {result:?}"
        );
    }

    // -- story 4 MH-1: media_dial admission keys ----------------------------

    /// Both keys are REQUIRED (a missing one names itself), refuse out of
    /// range naming the key, refuse non-numeric, and accept the inclusive
    /// bounds. Boundaries come from the one-home consts.
    #[test]
    fn media_dial_admission_keys_are_required_and_bounded() {
        // ADR-0039 §5 / story 4: the skew is startup-validated to <= 60. A
        // literal, so raising the const cannot keep this green.
        assert_eq!(MAX_MEDIA_DIAL_CLOCK_SKEW_SECONDS, 60);
        assert_required("MH_MEDIA_DIAL_CLOCK_SKEW_SECONDS");
        assert_required("MH_MAX_PENDING_CONNECTIONS_PER_PARTICIPANT");

        let load = |key: &str, value: &str| {
            let mut vars = base_vars();
            vars.insert(key.to_string(), value.to_string());
            Config::from_vars(&vars)
        };
        let skew = "MH_MEDIA_DIAL_CLOCK_SKEW_SECONDS";
        for ok in ["0", "7", &MAX_MEDIA_DIAL_CLOCK_SKEW_SECONDS.to_string()] {
            let config = load(skew, ok).expect("in range");
            assert_eq!(config.media_dial_clock_skew_seconds.to_string(), ok);
        }
        let cap = "MH_MAX_PENDING_CONNECTIONS_PER_PARTICIPANT";
        for ok in [
            "1",
            "3",
            &MAX_PENDING_CONNECTIONS_PER_PARTICIPANT_CEILING.to_string(),
        ] {
            let config = load(cap, ok).expect("in range");
            assert_eq!(
                config.max_pending_connections_per_participant.to_string(),
                ok
            );
        }
        let refusals = [
            (skew, (MAX_MEDIA_DIAL_CLOCK_SKEW_SECONDS + 1).to_string()),
            (skew, "thirty".to_string()),
            (skew, "-1".to_string()),
            (cap, "0".to_string()),
            (
                cap,
                (MAX_PENDING_CONNECTIONS_PER_PARTICIPANT_CEILING + 1).to_string(),
            ),
            (cap, "two".to_string()),
        ];
        for (key, value) in refusals {
            match load(key, &value) {
                Err(ConfigError::InvalidValue(msg)) => {
                    assert!(
                        msg.contains(key),
                        "{key}={value}: message names the key: {msg}"
                    );
                }
                other => panic!("{key}={value}: expected InvalidValue, got {other:?}"),
            }
        }
    }

    /// The retired registration timeout is ignored and reported, never read.
    #[test]
    fn register_meeting_timeout_is_retired() {
        let mut vars = base_vars();
        vars.insert(
            "MH_REGISTER_MEETING_TIMEOUT_SECONDS".to_string(),
            "30".to_string(),
        );
        let config = Config::from_vars(&vars).expect("a retired key never refuses boot");
        assert!(config
            .retired_keys_present
            .contains(&"MH_REGISTER_MEETING_TIMEOUT_SECONDS"));
    }

    // -- ADR-0036 §8 policy bounds ------------------------------------------

    #[test]
    fn test_policy_limits_are_read_from_the_environment() {
        let config = Config::from_vars(&base_vars()).unwrap();
        assert_eq!(config.policy_limits.max_egress_streams_per_meeting, 512);
        assert_eq!(config.policy_limits.max_candidate_sources_per_egress, 16);
        assert_eq!(config.policy_limits.max_total_egress_edges, 65_536);
        assert_eq!(config.policy_limits.policy_apply_timeout_ms, 1_000);
    }

    // -- Story 2 task 8: every flipped/new key is REQUIRED ---------------------

    /// **The guard that watches the guard.** `dt-guard env-config` discovers
    /// MH's required variables by matching, in THIS FILE, a `MissingEnvVar`
    /// construction whose opening paren and upper-case string-literal argument
    /// are CONTIGUOUS (`crates/dt-guard/src/env_config.rs`). That construction
    /// is deliberately NOT written out here — the guard reads comments too, so
    /// an illustrative one would be reported as a required variable no manifest
    /// declares (the corollary recorded on `parse_required_number`, and yes,
    /// this test tripped it once). It therefore cannot see a call
    /// site rustfmt has wrapped between the two — and when it cannot see one it
    /// reports `STATUS=OK` regardless, a clean verdict over surface it silently
    /// stopped checking.
    ///
    /// That is not hypothetical: nesting these calls pushed two of story 2's
    /// keys past rustfmt's width, the formatter wrapped them, and both keys
    /// dropped out of the guard's view with no failure anywhere. This test
    /// replicates the guard's contiguity requirement over this file's own
    /// source, so a re-wrap fails HERE instead of going quiet.
    ///
    /// **Do not satisfy a failure by removing a key from
    /// [`STORY2_REQUIRED_KEYS`].** The fix is to keep the offending
    /// `MissingEnvVar(` and its string literal on the SAME LINE — bind the raw
    /// value at statement level rather than nesting it, as `from_vars` does.
    /// The surrounding `.ok_or_else(...)` chain may wrap freely.
    #[test]
    fn the_env_config_guard_can_see_every_required_key_in_this_file() {
        // This file's own source, read at COMPILE time — the same bytes the
        // guard reads from disk, so the test cannot drift from the artifact.
        const SOURCE: &str = include_str!("config.rs");
        // The guard's shape, replicated literally rather than by regex (no
        // regex dependency in this crate, and the property IS contiguity).
        let discovered: Vec<&str> = SOURCE
            .match_indices("MissingEnvVar(\"")
            .filter_map(|(at, m)| {
                let rest = SOURCE.get(at + m.len()..)?;
                let end = rest.find('"')?;
                let key = rest.get(..end)?;
                key.chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
                    .then_some(key)
            })
            .collect();

        // Positive control: a wholesale-empty scan must not pass vacuously.
        assert!(
            discovered.len() >= STORY2_REQUIRED_KEYS.len(),
            "the scan found only {} MissingEnvVar literals in this file, fewer than the \
             {} story-2 keys alone — the scan itself is broken, not the call sites",
            discovered.len(),
            STORY2_REQUIRED_KEYS.len()
        );

        for key in STORY2_REQUIRED_KEYS {
            assert!(
                discovered.contains(&key),
                "`dt-guard env-config` CANNOT SEE {key}: no contiguous MissingEnvVar \
                 construction naming {key:?} appears in crates/mh-service/src/config.rs. \
                 Almost certainly rustfmt wrapped that call site between the paren and the \
                 literal because it was nested too deeply. The guard would still print \
                 STATUS=OK while checking nothing for this key — no manifest coverage, no \
                 orphan detection. FIX: bind the raw value at statement level so the \
                 construction and its literal sit on the SAME LINE (the surrounding \
                 `.ok_or_else(...)` chain may wrap freely). DO NOT fix this \
                 by deleting {key} from STORY2_REQUIRED_KEYS."
            );
        }
    }

    #[test]
    fn every_story2_key_is_a_loud_refusal_when_absent() {
        for key in STORY2_REQUIRED_KEYS {
            assert_required(key);
        }
    }

    #[test]
    fn every_story2_key_refuses_a_malformed_value_never_defaulting() {
        for key in STORY2_REQUIRED_KEYS {
            let mut vars = base_vars();
            vars.insert(key.to_string(), "not-a-number".to_string());
            match Config::from_vars(&vars) {
                Err(ConfigError::InvalidValue(msg)) => {
                    assert!(msg.contains(key), "{key}: {msg}");
                    assert!(msg.contains("not-a-number"), "{key}: {msg}");
                }
                other => panic!("{key}: malformed value must refuse to start; got {other:?}"),
            }
        }
    }

    // -- Story 2 task 8: egress-budget derivation ------------------------------

    #[test]
    fn the_ceiling_is_budget_over_the_worst_case_cost_in_bytes() {
        let a = EgressAdmission::derive(100_000_000, 90_000, 2_500_000, 0.05, 65_536).unwrap();
        // Bits converted ONCE: every downstream field is bytes.
        assert_eq!(a.budget_bytes_per_second, 12_500_000);
        assert_eq!(a.stream_cost_audio_bytes_per_second, 11_250);
        assert_eq!(a.stream_cost_video_bytes_per_second, 312_500);
        // max(cost) = video: MH stays type-blind (ADR-0036 §7).
        assert_eq!(a.stream_ceiling, 40);
        // The raw bits survive only for the provenance log.
        assert_eq!(a.budget_bps, 100_000_000);
    }

    #[test]
    fn the_ceiling_uses_the_larger_cost_whichever_kind_it_is() {
        let a = EgressAdmission::derive(80_000_000, 4_000_000, 1_000_000, 0.05, 65_536).unwrap();
        assert_eq!(a.stream_ceiling, 20, "audio is the larger cost here");
    }

    #[test]
    fn bits_convert_once_and_both_roundings_fail_closed() {
        // 7 bits of budget remainder are FLOORED away; a 1-bit cost remainder
        // is CEILED up. Both directions admit fewer streams, never more.
        let a = EgressAdmission::derive(8 * 1_000 + 7, 9, 9, 0.05, 65_536).unwrap();
        assert_eq!(a.budget_bytes_per_second, 1_000);
        assert_eq!(a.stream_cost_video_bytes_per_second, 2);
        assert_eq!(a.stream_ceiling, 500);
    }

    /// The refuse-boot floor is 2, not 1 — tested at 0, 1 AND 2. A test written
    /// as "at least 1" passes on a build that boots at ceiling 1, which is
    /// exactly the black-hole-reporting-healthy shape the floor exists for.
    #[test]
    fn a_ceiling_of_zero_or_one_refuses_to_boot_and_two_boots() {
        for ceiling in [0, 1] {
            match derive_ceiling(ceiling) {
                Err(ConfigError::EgressStreamCeilingBelowFloor {
                    ceiling: got,
                    floor,
                    ..
                }) => {
                    assert_eq!(got, ceiling);
                    assert_eq!(floor, 2);
                }
                other => panic!("ceiling {ceiling} must refuse to boot; got {other:?}"),
            }
        }
        assert_eq!(derive_ceiling(2).unwrap().stream_ceiling, 2);
    }

    #[test]
    fn the_floor_refusal_names_the_remedy_and_forbids_lowering_the_floor() {
        let msg = derive_ceiling(1).unwrap_err().to_string();
        assert!(msg.contains("MH_EGRESS_BUDGET_BPS"), "{msg}");
        assert!(msg.contains("NEVER lower the floor"), "{msg}");
        assert!(msg.contains("STREAM ceiling"), "{msg}");
        assert!(
            !msg.contains("subscriber"),
            "never 'subscriber ceiling': {msg}"
        );
    }

    #[test]
    fn a_ceiling_above_the_edge_bound_refuses_to_boot() {
        match EgressAdmission::derive(41 * 2_500_000, 90_000, 2_500_000, 0.05, 40) {
            Err(ConfigError::EgressStreamCeilingExceedsEdgeBound {
                ceiling,
                max_total_egress_edges,
            }) => {
                assert_eq!(ceiling, 41);
                assert_eq!(max_total_egress_edges, 40);
            }
            other => panic!("ceiling above the edge bound must refuse; got {other:?}"),
        }
        // Equal is fine: the resource guard sits AT the capacity.
        assert!(EgressAdmission::derive(40 * 2_500_000, 90_000, 2_500_000, 0.05, 40).is_ok());
    }

    #[test]
    fn a_zero_budget_or_video_profile_value_refuses_to_boot() {
        for key in [
            "MEDIA_VIDEO_MAX_BITRATE_BPS",
            "MEDIA_VIDEO_FRAME_RATE_HZ",
            "MH_EGRESS_BUDGET_BPS",
        ] {
            let mut vars = base_vars();
            vars.insert(key.to_string(), "0".to_string());
            let err = Config::from_vars(&vars).unwrap_err().to_string();
            assert!(err.contains(key), "{key}: {err}");
        }
    }

    #[test]
    fn the_threshold_rejects_nan_infinities_and_out_of_range() {
        for raw in ["NaN", "inf", "-inf", "1.01", "-0.01"] {
            let mut vars = base_vars();
            vars.insert(
                "MH_EGRESS_REJECTION_RATIO_THRESHOLD".to_string(),
                raw.to_string(),
            );
            let err = Config::from_vars(&vars).unwrap_err().to_string();
            assert!(
                err.contains("MH_EGRESS_REJECTION_RATIO_THRESHOLD"),
                "{raw} must be refused: {err}"
            );
        }
        for raw in ["0", "0.05", "1"] {
            let mut vars = base_vars();
            vars.insert(
                "MH_EGRESS_REJECTION_RATIO_THRESHOLD".to_string(),
                raw.to_string(),
            );
            assert!(Config::from_vars(&vars).is_ok(), "{raw} is in range");
        }
    }

    /// The floor and the advisory minimum are two constants with two
    /// consequences and must never merge: a deployment between them boots.
    #[test]
    fn the_refuse_boot_floor_never_merges_with_the_recommended_min() {
        // Two participants each hearing the other (one audio slot, no video).
        assert_eq!(MIN_EGRESS_STREAM_CEILING, demo_streams(2, 1, 0));
        assert_eq!(MIN_EGRESS_STREAM_CEILING, 2, "the floor is 2, not 1");
        let between = derive_ceiling(EGRESS_STREAM_CEILING_RECOMMENDED_MIN - 1).unwrap();
        assert!(between.below_recommended_min(), "boots, and is nudged");
        let at = derive_ceiling(EGRESS_STREAM_CEILING_RECOMMENDED_MIN).unwrap();
        assert!(
            !at.below_recommended_min(),
            "the nudge goes quiet at the minimum"
        );
    }

    /// The recommended minimum is the story-3 demo, `P x (N + M)` with P = 6,
    /// N = 5, M = 4. The literal is deliberate: a test written against the
    /// same constants as the code passes whatever they become.
    #[test]
    fn recommended_min_is_the_story_3_demo_of_54_streams() {
        assert_eq!(EGRESS_STREAM_CEILING_RECOMMENDED_MIN, 54);
        assert_eq!(EGRESS_STREAM_CEILING_RECOMMENDED_MIN, 6 * (5 + 4));
    }

    /// The per-frame overheads, spelled out from the v3 layout so the test is
    /// not a re-run of the production sum: header = 14-byte prefix + 50-byte
    /// wrapped key + 2-byte extension length + 6-byte relay region = 72, plus
    /// 24 bytes of `SFrame` overhead and the 64-byte signature.
    #[test]
    fn the_per_frame_overheads_are_the_v3_non_payload_regions() {
        assert_eq!(AUDIO_FRAME_OVERHEAD_BYTES, 14 + 50 + 2 + 6 + 24 + 64);
        assert_eq!(AUDIO_FRAME_OVERHEAD_BYTES, 160);
        // Video: the wrapped key amortises to zero.
        assert_eq!(VIDEO_FRAME_OVERHEAD_BYTES, 160 - 50);
        // The one enumeration: the buffer sizing input is built on it.
        assert_eq!(
            NOMINAL_AUDIO_FRAME_BYTES,
            NOMINAL_OPUS_PAYLOAD_BYTES + AUDIO_FRAME_OVERHEAD_BYTES
        );
    }

    /// The derived audio cost at the profile (48 kbps, 50 Hz): about 112 kbps,
    /// pinned exactly. (The story's "about 90 kbps" was the ADR's estimate at
    /// the NOMINAL bitrate; the formula at the profile's MAX bitrate, with the
    /// wrapped key on every audio frame, is this.)
    #[test]
    fn the_derived_audio_cost_is_pinned() {
        let expected = 48_000 + 160 * 8 * 50;
        assert_eq!(expected, 112_000);
        assert_eq!(
            derived_stream_cost_bps(48_000, 50, AUDIO_FRAME_OVERHEAD_BYTES),
            Some(expected)
        );
        let config = Config::from_vars(&base_vars()).unwrap();
        assert_eq!(config.egress_admission.stream_cost_audio_bps, 112_000);
        assert_eq!(
            config.egress_admission.stream_cost_audio_bytes_per_second,
            14_000
        );
    }

    /// The derived video cost at the Kind test profile (320x180, 15 fps,
    /// 250 kbps — about 0.265 Mbps) and at production defaults (640x360,
    /// 30 fps, 800 kbps — about 0.83 Mbps).
    #[test]
    fn the_derived_video_cost_is_pinned_at_kind_and_production_profiles() {
        let kind = 250_000 + 110 * 8 * 15;
        assert_eq!(kind, 263_200);
        assert_eq!(
            derived_stream_cost_bps(250_000, 15, VIDEO_FRAME_OVERHEAD_BYTES),
            Some(kind)
        );
        let production = 800_000 + 110 * 8 * 30;
        assert_eq!(production, 826_400);
        assert_eq!(
            derived_stream_cost_bps(800_000, 30, VIDEO_FRAME_OVERHEAD_BYTES),
            Some(production)
        );
        let config = Config::from_vars(&base_vars()).unwrap();
        assert_eq!(config.egress_admission.stream_cost_video_bps, production);
        // Overflow refuses rather than wrapping into a small cost.
        assert_eq!(
            derived_stream_cost_bps(u64::MAX, 30, VIDEO_FRAME_OVERHEAD_BYTES),
            None
        );
    }

    /// The BASE `ConfigMap` placeholder (`MH_EGRESS_BUDGET_BPS=10000000`) yields
    /// a ceiling below the recommended minimum of 54, so the configure-me nudge
    /// fires — and above the refuse-boot floor, so it boots.
    /// `infra/services/mh-service/config.env` cites this test by name.
    #[test]
    fn base_placeholder_budget_is_below_recommended_min() {
        let base = Config::from_vars(&base_vars()).expect("base placeholder must boot");
        assert_eq!(base.egress_admission.budget_bps, 10_000_000);
        assert!(u64::from(base.egress_admission.stream_ceiling) < 54);
        assert!(u64::from(base.egress_admission.stream_ceiling) >= MIN_EGRESS_STREAM_CEILING);
        assert!(base.egress_admission.below_recommended_min());
        // 1_250_000 B/s over the production video cost of 103_300 B/s.
        assert_eq!(base.egress_admission.stream_ceiling, 12);
    }

    /// The Kind environment as COMMITTED — the overlay budget
    /// (`infra/kubernetes/overlays/kind/services/mh-service/configmap-egress-budget-patch.yaml`)
    /// over the Kind TEST codec profile
    /// (`.../media-codec-profile/configmap-test-profile-patch.yaml`), both read
    /// from the patch files rather than restated, since a literal copy goes stale
    /// on the next re-size: MH boots on it and clears the recommended minimum.
    /// The two-sided sizing window is NOT asserted here: its constants live
    /// with the env-tests, and env-test
    /// `01_mh_deployment_config::test_kind_egress_stream_ceiling_meets_demo_requirement`
    /// enforces it against the live gauge.
    #[test]
    fn the_kind_budget_boots_and_clears_the_recommended_min() {
        // `  KEY: "value"` data lines of a committed strategic-merge patch.
        fn patch_data(text: &str) -> Vec<(String, String)> {
            text.lines()
                .filter_map(|l| l.strip_prefix("  "))
                .filter_map(|l| l.split_once(": \""))
                .filter_map(|(k, v)| Some((k.to_string(), v.strip_suffix('"')?.to_string())))
                .collect()
        }
        let budget = patch_data(include_str!(
            "../../../infra/kubernetes/overlays/kind/services/mh-service/configmap-egress-budget-patch.yaml"
        ));
        let profile = patch_data(include_str!(
            "../../../infra/kubernetes/overlays/kind/services/media-codec-profile/configmap-test-profile-patch.yaml"
        ));
        assert!(
            budget.iter().any(|(k, _)| k == "MH_EGRESS_BUDGET_BPS"),
            "the Kind budget patch carries no MH_EGRESS_BUDGET_BPS data line"
        );
        assert!(
            profile
                .iter()
                .any(|(k, _)| k == "MEDIA_VIDEO_MAX_BITRATE_BPS"),
            "the Kind test-profile patch carries no MEDIA_VIDEO_MAX_BITRATE_BPS data line"
        );
        let mut vars = base_vars();
        let mut applied = 0;
        for (key, value) in budget.into_iter().chain(profile) {
            // Only MH's inputs: the profile's geometry keys are MC-only. A dead
            // patch key is the env-tests' hermetic patch-vs-base check, not this.
            if let Some(slot) = vars.get_mut(&key) {
                *slot = value;
                applied += 1;
            }
        }
        // The budget plus the two video cost inputs, or this tests the base.
        assert!(
            applied >= 3,
            "only {applied} Kind patch values are MH inputs"
        );
        let kind = Config::from_vars(&vars).expect("the committed Kind config must boot");
        assert!(!kind.egress_admission.below_recommended_min());
    }

    /// MH refuses to boot on an audio profile outside its compiled envelope
    /// (ADR-0036 §11 startup-validation fallback), inclusive at both ends.
    #[test]
    fn an_out_of_envelope_audio_profile_refuses_to_boot() {
        for (value, ok) in [
            ("31999", false),
            ("32000", true),
            ("48000", true),
            ("48001", false),
        ] {
            let mut vars = base_vars();
            vars.insert("MEDIA_AUDIO_MAX_BITRATE_BPS".to_string(), value.to_string());
            match Config::from_vars(&vars) {
                Ok(_) => assert!(ok, "{value} must refuse"),
                Err(ConfigError::AudioBitrateOutsideEnvelope { floor, ceiling, .. }) => {
                    assert!(!ok, "{value} is inside the envelope");
                    assert_eq!((floor, ceiling), (32_000, 48_000));
                    let text = Config::from_vars(&vars).unwrap_err().to_string();
                    assert!(text.contains("MEDIA_AUDIO_MAX_BITRATE_BPS"), "{text}");
                    assert!(text.contains("media-codec-profile"), "{text}");
                    assert!(text.contains(value), "{text}");
                }
                Err(other) => panic!("{value}: wrong refusal {other:?}"),
            }
        }
        for value in ["25", "49", "51", "100"] {
            let mut vars = base_vars();
            vars.insert("MEDIA_AUDIO_FRAME_RATE_HZ".to_string(), value.to_string());
            match Config::from_vars(&vars) {
                Err(ConfigError::AudioFrameRateMismatch { required, .. }) => {
                    assert_eq!(required, 1000 / 20);
                }
                other => panic!("{value} Hz must refuse; got {other:?}"),
            }
        }
    }

    /// Retired keys are ignored, and named (never valued) for the INFO line.
    #[test]
    fn retired_keys_are_ignored_and_reported() {
        let config = Config::from_vars(&base_vars()).unwrap();
        assert_eq!(config.retired_keys_present, Vec::<&str>::new());
        let mut vars = base_vars();
        vars.insert("MH_STREAM_COST_VIDEO_BPS".to_string(), "1".to_string());
        vars.insert(
            "MH_MAX_MUTED_SOURCES_PER_MEETING".to_string(),
            "garbage".to_string(),
        );
        let config = Config::from_vars(&vars).expect("a retired key is never read");
        assert_eq!(
            config.retired_keys_present,
            vec![
                "MH_STREAM_COST_VIDEO_BPS",
                "MH_MAX_MUTED_SOURCES_PER_MEETING"
            ]
        );
        assert_eq!(config.egress_admission.stream_cost_video_bps, 826_400);
    }

    #[test]
    fn the_latency_ratio_is_taken_verbatim() {
        let mut vars = base_vars();
        vars.insert(
            "MH_MEDIA_LATENCY_SAMPLE_RATIO".to_string(),
            "0.5".to_string(),
        );
        let config = Config::from_vars(&vars).unwrap();
        assert_eq!(config.media_latency_sample_ratio, 0.5);
    }

    /// meeting-end-safety P2: every behaviour/topology key is REQUIRED. Unset
    /// refuses boot naming THE key — never a code default.
    #[test]
    fn every_behaviour_and_topology_key_is_required() {
        for key in [
            "MH_GRPC_BIND_ADDRESS",
            "MH_HEALTH_BIND_ADDRESS",
            "MH_WEBTRANSPORT_BIND_ADDRESS",
            "MH_REGION",
            "GC_GRPC_URL",
            "MH_MEDIA_LATENCY_SAMPLE_RATIO",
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

    #[test]
    fn test_policy_limits_custom_values() {
        let mut vars = base_vars();
        vars.insert(
            "MH_MAX_EGRESS_STREAMS_PER_MEETING".to_string(),
            "64".to_string(),
        );
        vars.insert(
            "MH_MAX_CANDIDATE_SOURCES_PER_EGRESS".to_string(),
            "4".to_string(),
        );
        vars.insert("MH_MAX_TOTAL_EGRESS_EDGES".to_string(), "1024".to_string());
        vars.insert("MH_POLICY_APPLY_TIMEOUT_MS".to_string(), "250".to_string());
        vars.insert("MH_MAX_REGISTERED_MEETINGS".to_string(), "300".to_string());
        vars.insert(
            "MH_MAX_SOURCE_STREAMS_PER_MEETING".to_string(),
            "96".to_string(),
        );

        let config = Config::from_vars(&vars).unwrap();
        assert_eq!(config.policy_limits.max_egress_streams_per_meeting, 64);
        assert_eq!(config.policy_limits.max_candidate_sources_per_egress, 4);
        assert_eq!(config.policy_limits.max_total_egress_edges, 1024);
        assert_eq!(config.policy_limits.policy_apply_timeout_ms, 250);
        assert_eq!(config.policy_limits.max_registered_meetings, 300);
        assert_eq!(config.policy_limits.max_source_streams_per_meeting, 96);
    }

    /// The source-stream bound below the egress-stream bound refuses to boot
    /// (the floor carried over from the retired muted bound). Equal is
    /// accepted.
    #[test]
    fn test_source_stream_bound_below_egress_bound_refuses_boot() {
        let mut vars = base_vars();
        vars.insert(
            "MH_MAX_SOURCE_STREAMS_PER_MEETING".to_string(),
            "511".to_string(),
        );
        let err = Config::from_vars(&vars).unwrap_err();
        assert!(
            matches!(
                err,
                ConfigError::SourceStreamBoundBelowEgressBound {
                    sources: 511,
                    egress: 512
                }
            ),
            "got: {err}"
        );
        let text = err.to_string();
        assert!(text.contains("MH_MAX_SOURCE_STREAMS_PER_MEETING"));
        assert!(text.contains("MH_MAX_EGRESS_STREAMS_PER_MEETING"));

        vars.insert(
            "MH_MAX_SOURCE_STREAMS_PER_MEETING".to_string(),
            "512".to_string(),
        );
        assert!(Config::from_vars(&vars).is_ok(), "equal bounds are legal");
    }

    /// `MH_MAX_SOURCE_STREAMS_PER_MEETING` bounds: 0 and 4097 refuse, 1 (with
    /// the egress bound lowered to pair) and 4096 boot.
    #[test]
    fn the_source_stream_bound_is_one_to_4096() {
        for (sources, egress, ok) in [
            ("0", "1", false),
            ("1", "1", true),
            ("4096", "512", true),
            ("4097", "512", false),
        ] {
            let mut vars = base_vars();
            vars.insert(
                "MH_MAX_SOURCE_STREAMS_PER_MEETING".to_string(),
                sources.to_string(),
            );
            vars.insert(
                "MH_MAX_EGRESS_STREAMS_PER_MEETING".to_string(),
                egress.to_string(),
            );
            let result = Config::from_vars(&vars);
            assert_eq!(result.is_ok(), ok, "{sources}: {result:?}");
            if let Err(e) = result {
                assert!(
                    e.to_string().contains("MH_MAX_SOURCE_STREAMS_PER_MEETING"),
                    "{e}"
                );
            }
        }
        assert_eq!(MAX_SOURCE_STREAMS_PER_MEETING_CEILING, 4_096);
        assert_eq!(MAX_EGRESS_STREAMS_PER_MEETING_CEILING, 4_096);
    }

    /// Zero is rejected, not clamped.
    ///
    /// A bound of 0 would reject every registration — the same
    /// blackhole-by-configuration shape ADR-0036 §8 exists to eliminate, so it
    /// must fail loudly at startup rather than at the first `RegisterMeeting`.
    #[test]
    fn test_policy_bound_of_zero_is_rejected_loudly() {
        for key in [
            "MH_MAX_EGRESS_STREAMS_PER_MEETING",
            "MH_MAX_CANDIDATE_SOURCES_PER_EGRESS",
            "MH_MAX_TOTAL_EGRESS_EDGES",
            "MH_POLICY_APPLY_TIMEOUT_MS",
            "MH_MAX_REGISTERED_MEETINGS",
            "MH_MAX_SOURCE_STREAMS_PER_MEETING",
        ] {
            let mut vars = base_vars();
            vars.insert(key.to_string(), "0".to_string());
            let err = Config::from_vars(&vars).unwrap_err();
            assert!(
                err.to_string().contains(key),
                "the error must name the offending variable, got: {err}"
            );
        }
    }

    /// A value above the hard ceiling is rejected, not clamped.
    ///
    /// A `> 0` check alone lets a fat-fingered or copy-pasted figure silently
    /// re-open the allocation surface the bound exists to close, and it would
    /// read as configured-on-purpose forever. An operator can raise a bound;
    /// they cannot raise it to an unbounded one. Clamping would be worse than
    /// rejecting: the process would run under a bound nobody chose and never
    /// learn about it.
    #[test]
    fn test_policy_bound_above_ceiling_is_rejected_not_clamped() {
        let cases = [
            (
                "MH_MAX_EGRESS_STREAMS_PER_MEETING",
                MAX_EGRESS_STREAMS_PER_MEETING_CEILING + 1,
            ),
            (
                "MH_MAX_CANDIDATE_SOURCES_PER_EGRESS",
                MAX_CANDIDATE_SOURCES_PER_EGRESS_CEILING + 1,
            ),
            (
                "MH_MAX_TOTAL_EGRESS_EDGES",
                MAX_TOTAL_EGRESS_EDGES_CEILING + 1,
            ),
            (
                "MH_MAX_REGISTERED_MEETINGS",
                MAX_REGISTERED_MEETINGS_CEILING + 1,
            ),
            (
                "MH_MAX_SOURCE_STREAMS_PER_MEETING",
                MAX_SOURCE_STREAMS_PER_MEETING_CEILING + 1,
            ),
        ];
        for (key, value) in cases {
            let mut vars = base_vars();
            vars.insert(key.to_string(), value.to_string());
            let err = Config::from_vars(&vars).unwrap_err();
            assert!(err.to_string().contains(key), "got: {err}");
        }

        let mut vars = base_vars();
        vars.insert(
            "MH_POLICY_APPLY_TIMEOUT_MS".to_string(),
            (MAX_POLICY_APPLY_TIMEOUT_MS + 1).to_string(),
        );
        let err = Config::from_vars(&vars).unwrap_err();
        assert!(err.to_string().contains("MH_POLICY_APPLY_TIMEOUT_MS"));
    }

    /// A non-numeric value fails fast rather than silently reverting.
    ///
    /// Unlike the pre-existing scalars, which `parse().ok()` back to their
    /// default, a bound that quietly reverts is a bound nobody can rely on —
    /// and the whole point of these four is that exceeding them is a loud
    /// event.
    #[test]
    fn test_unparseable_policy_bound_is_rejected_rather_than_defaulted() {
        let mut vars = base_vars();
        vars.insert("MH_MAX_TOTAL_EGRESS_EDGES".to_string(), "lots".to_string());
        let err = Config::from_vars(&vars).unwrap_err();
        assert!(err.to_string().contains("MH_MAX_TOTAL_EGRESS_EDGES"));
    }

    /// The apply timeout's ceiling is tied to ADR-0036 §8's re-assert cadence.
    ///
    /// Above ~10s the await outlives the interval that would have retried it,
    /// so a longer value cannot help and can only pile up in-flight calls.
    #[test]
    fn test_policy_apply_timeout_ceiling_matches_the_reassert_cadence() {
        assert_eq!(
            MAX_POLICY_APPLY_TIMEOUT_MS, 10_000,
            "ADR-0036 §8 bounds the re-assert cadence at 10s; a longer apply await outlives the retry that would supersede it"
        );
    }

    #[test]
    fn test_max_connections_custom_value() {
        let mut vars = base_vars();
        vars.insert("MH_MAX_CONNECTIONS".to_string(), "5000".to_string());
        // 5000 connections need a pod sized for them (the boot memory check).
        vars.insert(
            "MH_POD_MEMORY_LIMIT_BYTES".to_string(),
            (16_u64 << 30).to_string(),
        );

        let config = Config::from_vars(&vars).expect("Config should load successfully");
        assert_eq!(config.max_connections, 5000);
    }

    // ============================================================================
    // OpenTelemetry Configuration Tests (R-55)
    // ============================================================================

    /// Helper: `base_vars()` plus any extra `OTel` vars supplied by the caller.
    fn otel_vars(extra: &[(&str, &str)]) -> HashMap<String, String> {
        let mut vars = base_vars();
        for (k, v) in extra {
            vars.insert((*k).to_string(), (*v).to_string());
        }
        vars
    }

    #[test]
    fn test_otel_defaults() {
        // No OTel env vars: disabled, empty endpoint, full sampling, dev environment.
        let config = Config::from_vars(&otel_vars(&[])).expect("Config should load");
        assert!(!config.otel_enabled, "OTel disabled by default");
        assert_eq!(config.otel_endpoint, "");
        assert_eq!(config.otel_sample_rate, 1.0);
        assert_eq!(config.environment, "development");
        // Disabled → no OtelConfig produced.
        assert!(config.otel_config().is_none());
    }

    #[test]
    fn test_otel_enabled_true_false() {
        let enabled = Config::from_vars(&otel_vars(&[
            ("OTEL_ENABLED", "true"),
            ("OTLP_ENDPOINT", "https://collector:4317"),
        ]))
        .expect("Config should load");
        assert!(enabled.otel_enabled);

        let disabled = Config::from_vars(&otel_vars(&[("OTEL_ENABLED", "false")]))
            .expect("Config should load");
        assert!(!disabled.otel_enabled);
    }

    #[test]
    fn test_otel_enabled_case_insensitive() {
        let config = Config::from_vars(&otel_vars(&[
            ("OTEL_ENABLED", "TRUE"),
            ("OTLP_ENDPOINT", "https://collector:4317"),
        ]))
        .expect("Config should load");
        assert!(config.otel_enabled);
    }

    #[test]
    fn test_otel_enabled_invalid_value_rejected() {
        // Non-bool value is an explicit ConfigError, NOT a silent false.
        let result = Config::from_vars(&otel_vars(&[("OTEL_ENABLED", "yes")]));
        assert!(
            matches!(result, Err(ConfigError::InvalidOtelConfig(msg)) if msg.contains("OTEL_ENABLED") && msg.contains("yes")),
            "invalid OTEL_ENABLED should be a ConfigError carrying the offending value"
        );
    }

    #[test]
    fn test_otel_endpoint_maps_from_otlp_endpoint() {
        let config = Config::from_vars(&otel_vars(&[(
            "OTLP_ENDPOINT",
            "https://otel-collector.dark-tower:4317",
        )]))
        .expect("Config should load");
        assert_eq!(
            config.otel_endpoint,
            "https://otel-collector.dark-tower:4317"
        );
    }

    #[test]
    fn test_otel_sample_rate_valid_values_stored() {
        // Parse-only (team-lead FREEZE X): valid numeric values are parsed and stored verbatim.
        for v in ["0.0", "0.5", "1.0"] {
            let config = Config::from_vars(&otel_vars(&[("OTEL_SAMPLE_RATE", v)]))
                .unwrap_or_else(|_| panic!("{v} should parse"));
            assert_eq!(
                config.otel_sample_rate,
                v.parse::<f64>().expect("test literal")
            );
        }
    }

    #[test]
    fn test_otel_sample_rate_out_of_range_accepted_at_config_load() {
        // Parse-only contract (team-lead FREEZE X): config load does NOT range-check;
        // the [0.0, 1.0] bound has a single owner, init_otel, which re-validates at
        // startup on the enabled path. Out-of-range values PARSE here and are stored
        // inert; they hard-fail only at init_otel when otel_enabled=true. This test
        // locks the intentional deferral (a re-added config-load range check would
        // break it and signal a duplicated bound).
        let low = Config::from_vars(&otel_vars(&[("OTEL_SAMPLE_RATE", "-0.1")]))
            .expect("-0.1 parses at config load (range deferred to init_otel)");
        assert_eq!(low.otel_sample_rate, -0.1);

        let high = Config::from_vars(&otel_vars(&[("OTEL_SAMPLE_RATE", "1.1")]))
            .expect("1.1 parses at config load (range deferred to init_otel)");
        assert_eq!(high.otel_sample_rate, 1.1);
    }

    #[test]
    fn test_otel_sample_rate_non_numeric_rejected() {
        let result = Config::from_vars(&otel_vars(&[("OTEL_SAMPLE_RATE", "half")]));
        assert!(
            matches!(result, Err(ConfigError::InvalidOtelConfig(msg)) if msg.contains("OTEL_SAMPLE_RATE") && msg.contains("half")),
            "non-numeric sample rate should be a ConfigError carrying the offending value"
        );
    }

    #[test]
    fn test_deployment_environment_custom() {
        let config = Config::from_vars(&otel_vars(&[("DEPLOYMENT_ENVIRONMENT", "staging")]))
            .expect("Config should load");
        assert_eq!(config.environment, "staging");
    }

    #[test]
    fn test_otel_enabled_requires_endpoint() {
        // Enabled with no endpoint → fail fast.
        let result = Config::from_vars(&otel_vars(&[("OTEL_ENABLED", "true")]));
        assert!(
            matches!(result, Err(ConfigError::InvalidOtelConfig(msg)) if msg.contains("requires a non-empty OTLP_ENDPOINT")),
            "enabled + empty endpoint should be rejected"
        );
    }

    #[test]
    fn test_otel_config_some_when_enabled() {
        let config = Config::from_vars(&otel_vars(&[
            ("OTEL_ENABLED", "true"),
            ("OTLP_ENDPOINT", "https://collector:4317"),
            ("OTEL_SAMPLE_RATE", "0.5"),
        ]))
        .expect("Config should load");
        let otel = config.otel_config().expect("enabled → Some(OtelConfig)");
        assert_eq!(otel.endpoint, "https://collector:4317");
        assert_eq!(otel.sample_rate, 0.5);
    }

    #[test]
    fn test_otel_config_gating_precedence_endpoint_set_but_disabled() {
        // Regression guard for the Q2 semantic change: endpoint populated but
        // OTEL_ENABLED unset → otel_config() is None (NOT presence-gated).
        let config = Config::from_vars(&otel_vars(&[("OTLP_ENDPOINT", "https://collector:4317")]))
            .expect("Config should load");
        assert_eq!(config.otel_endpoint, "https://collector:4317");
        assert!(!config.otel_enabled);
        assert!(
            config.otel_config().is_none(),
            "endpoint present but disabled must NOT enable OTel (no presence-gating)"
        );
    }

    #[test]
    fn every_infra_path_this_file_cites_resolves() {
        // The operator-facing remediation strings above name the file to edit.
        // Nothing else checks that it exists: when the ConfigMap moved to a
        // generator source (ADR-0038) every one of them went stale at once.
        // Scan this file's own text so a new remediation string is covered
        // without being registered anywhere (docs/TODO.md entry, 2026-09-02).
        let src = include_str!("config.rs");
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut cited = 0;
        for (i, _) in src.match_indices("infra/services/") {
            let path: String = src[i..]
                .chars()
                .take_while(|c| !c.is_whitespace() && !matches!(c, '`' | '"' | '\\' | ')' | ','))
                .collect();
            let path = path.trim_end_matches('.');
            // A brace/star glob (`{mc,mh}-service/*.yaml`) names a family,
            // not a file; the concrete members are cited elsewhere.
            if path.contains(['{', '*']) {
                continue;
            }
            assert!(
                root.join(path).exists(),
                "config.rs cites {path}, which does not exist"
            );
            cited += 1;
        }
        assert!(cited > 0, "expected at least one cited infra path");
    }

    // =========================================================================
    // Story 3 MH-A2: stream-path keys and the boot memory check.
    // =========================================================================

    const STREAM_KEYS: [(&str, (u64, u64)); 3] = [
        (
            "MH_STREAM_OPENS_PER_CONNECTION_PER_SEC",
            STREAM_OPENS_PER_SEC_RANGE,
        ),
        (
            "MH_EGRESS_STREAM_BACKLOG_BYTES",
            EGRESS_STREAM_BACKLOG_BYTES_RANGE,
        ),
        (
            "MH_STREAM_MID_FRAME_STALL_MS",
            STREAM_MID_FRAME_STALL_MS_RANGE,
        ),
    ];

    #[test]
    fn the_stream_path_keys_and_the_memory_limit_are_required() {
        for key in STREAM_KEYS
            .iter()
            .map(|(key, _)| *key)
            .chain(["MH_POD_MEMORY_LIMIT_BYTES"])
        {
            assert_required(key);
        }
    }

    #[test]
    fn the_stream_path_bounds_refuse_naming_the_key_and_never_clamp() {
        // The task's bounds, written out (a test against the same constant
        // would pass whatever it became).
        assert_eq!(STREAM_OPENS_PER_SEC_RANGE, (1, 100));
        assert_eq!(EGRESS_STREAM_BACKLOG_BYTES_RANGE, (16_384, 4_194_304));
        assert_eq!(STREAM_MID_FRAME_STALL_MS_RANGE, (100, 10_000));
        for (key, (floor, ceiling)) in STREAM_KEYS {
            for (value, ok) in [
                (floor - 1, false),
                (floor, true),
                (ceiling, true),
                (ceiling + 1, false),
            ] {
                let mut vars = base_vars();
                vars.insert(key.to_string(), value.to_string());
                match Config::from_vars(&vars) {
                    Ok(_) => assert!(ok, "{key}={value} must refuse"),
                    Err(e) => {
                        assert!(!ok, "{key}={value} must boot: {e}");
                        assert!(e.to_string().contains(key), "{e}");
                    }
                }
            }
        }
        let config = Config::from_vars(&base_vars()).expect("deployed values boot");
        assert_eq!(
            config.stream_path,
            StreamPathLimits {
                opens_per_connection_per_sec: 10,
                egress_stream_backlog_bytes: 262_144,
                mid_frame_stall: Duration::from_millis(1000),
            }
        );
    }

    #[test]
    fn a_zero_empty_or_malformed_memory_limit_refuses_with_no_fallback() {
        for value in ["0", "", "1Gi", "-1"] {
            let mut vars = base_vars();
            vars.insert("MH_POD_MEMORY_LIMIT_BYTES".to_string(), value.to_string());
            let error = Config::from_vars(&vars).expect_err("must refuse");
            assert!(
                error.to_string().contains("MH_POD_MEMORY_LIMIT_BYTES"),
                "{value}: {error}"
            );
        }
    }

    /// Just under, exactly at, and just over the allowed share; overflow.
    #[test]
    fn the_memory_check_refuses_exactly_past_the_fraction() {
        let per_connection: u64 = 1_000;
        let connections: usize = 10;
        let backlog: usize = 100;
        let ceiling: u32 = 10;
        let required =
            u64::try_from(backlog).unwrap() * BACKLOG_ALLOCATION_FACTOR * u64::from(ceiling)
                + per_connection * u64::try_from(connections).unwrap();
        let (n, d) = MEMORY_CHECK_FRACTION;
        let at = required * d / n;
        let budget = check_pod_memory(backlog, ceiling, per_connection, connections, at)
            .expect("exactly at the fraction boots");
        assert_eq!(budget.required_bytes, required);
        assert_eq!(budget.headroom_bytes(), 0);
        assert!(check_pod_memory(backlog, ceiling, per_connection, connections, at + d).is_ok());
        let error = check_pod_memory(backlog, ceiling, per_connection, connections, at - 1)
            .expect_err("one byte under refuses");
        let text = error.to_string();
        for needle in [
            "refusing to start",
            "MH_POD_MEMORY_LIMIT_BYTES",
            "MH_EGRESS_STREAM_BACKLOG_BYTES",
            "MH_MAX_CONNECTIONS",
            "MH_EGRESS_BUDGET_BPS",
            "resources.limits.memory",
            &required.to_string(),
        ] {
            assert!(text.contains(needle), "missing {needle}: {text}");
        }
        assert!(matches!(
            check_pod_memory(usize::MAX, u32::MAX, u64::MAX, usize::MAX, u64::MAX),
            Err(ConfigError::PodMemoryCheckFailed { .. })
        ));
    }

    #[test]
    fn an_oversize_configuration_refuses_to_boot() {
        let mut vars = base_vars();
        // 512 MiB pod: the ~400 MB requirement exceeds its half.
        vars.insert(
            "MH_POD_MEMORY_LIMIT_BYTES".to_string(),
            (512_u64 << 20).to_string(),
        );
        assert!(matches!(
            Config::from_vars(&vars),
            Err(ConfigError::PodMemoryCheckFailed { .. })
        ));
    }

    /// Read `KEY=VALUE` lines.
    /// The ONE `.env` reader of these tests. STRICT: a key defined twice is a
    /// panic, never last-wins (a duplicate in a shipped file is a defect).
    fn env_file(text: &str) -> HashMap<String, String> {
        let mut vars = HashMap::new();
        for (k, v) in text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .filter_map(|line| line.split_once('='))
        {
            let previous = vars.insert(k.trim().to_string(), v.trim().to_string());
            assert!(previous.is_none(), "{} is defined twice", k.trim());
        }
        vars
    }

    /// `limits: ... memory: <n>Gi|Mi` from a deployment, in bytes.
    fn deployment_memory_limit(yaml: &str) -> u64 {
        let after = yaml.split("limits:").nth(1).expect("limits block");
        let value = after
            .lines()
            .find_map(|line| line.trim().strip_prefix("memory:"))
            .expect("limits.memory")
            .trim();
        if let Some(gi) = value.strip_suffix("Gi") {
            gi.parse::<u64>().unwrap() << 30
        } else if let Some(mi) = value.strip_suffix("Mi") {
            mi.parse::<u64>().unwrap() << 20
        } else {
            panic!("unparsed memory limit {value}")
        }
    }

    /// The SHIPPED base config, codec profile and deployment limit pass the
    /// boot memory check, and so does the Kind overlay's budget — so raising a
    /// budget or a connection count fails HERE (Layer 3), not as a `CrashLoop`
    /// in a cluster.
    #[test]
    fn the_shipped_base_and_kind_configurations_pass_the_memory_check() {
        let config_env = include_str!("../../../infra/services/mh-service/config.env");
        let profile = include_str!("../../../infra/services/media-codec-profile/profile.env");
        let kind_patch = include_str!(
            "../../../infra/kubernetes/overlays/kind/services/mh-service/configmap-egress-budget-patch.yaml"
        );
        // THE one MH template: every MH (every per-slot mh-s<k>) is an instance of it.
        let deployment = include_str!("../../../infra/services/mh-service/deployment.yaml");
        let limit = deployment_memory_limit(deployment);
        let mut vars = base_vars();
        // Every shipped value except the in-cluster TLS file paths, which
        // this test cannot provide.
        vars.extend(
            env_file(config_env)
                .into_iter()
                .filter(|(key, _)| !key.starts_with("MH_TLS_")),
        );
        vars.extend(env_file(profile));
        vars.insert("MH_POD_MEMORY_LIMIT_BYTES".to_string(), limit.to_string());
        let base = Config::from_vars(&vars).expect("the shipped base config must boot");
        assert!(base.memory_budget.headroom_bytes() > 0);

        let kind_budget = kind_patch
            .lines()
            .find_map(|line| line.trim().strip_prefix("MH_EGRESS_BUDGET_BPS:"))
            .expect("Kind budget patch")
            .trim()
            .trim_matches('"')
            .to_string();
        vars.insert("MH_EGRESS_BUDGET_BPS".to_string(), kind_budget);
        let kind = Config::from_vars(&vars).expect("the Kind overlay must boot");
        assert!(kind.memory_budget.required_bytes > base.memory_budget.required_bytes);
    }

    #[test]
    fn the_per_connection_bound_sums_every_declared_term() {
        let quic = QuicTransportParams {
            max_concurrent_uni_streams: 64,
            datagram_send_buffer_audio_frames: 32,
            datagram_send_buffer_bytes: 7_680,
            keepalive_interval_ms: 2_000,
            max_idle_timeout_ms: 6_000,
        };
        assert_eq!(
            per_connection_memory_bound_bytes(&quic),
            262_144 + 2_048 + 524_288 + 7_680
        );
    }

    /// Drift guard: env-test 01 restates the keepalive ratio and the
    /// owner-silence range (it cannot import this crate, ADR-0028).
    #[test]
    fn env_test_restates_the_mh3_bounds_exactly() {
        let source = include_str!("../../env-tests/tests/01_mh_deployment_config.rs");
        let value_of = |decl: &str| -> String {
            source
                .lines()
                .find(|l| l.trim_start().starts_with(decl))
                .unwrap_or_else(|| panic!("env-test 01 declares `{decl}`"))
                .split('=')
                .nth(1)
                .expect("an initialiser")
                .trim()
                .trim_end_matches(';')
                .replace(['_', ' '], "")
        };
        assert_eq!(
            value_of("pub const MH_MIN_KEEPALIVE_TO_IDLE_RATIO: u64 ="),
            MIN_KEEPALIVE_TO_IDLE_RATIO.to_string()
        );
        let (lo, hi) = MEETING_OWNER_SILENCE_TIMEOUT_SECONDS_RANGE;
        assert_eq!(
            value_of("pub const MH_OWNER_SILENCE_RANGE_SECONDS: (u64, u64) ="),
            format!("({lo},{hi})")
        );
    }

    /// Drift guard (single source of truth): the env-tests' backlog sizing
    /// fixture cannot import this crate (ADR-0028), so it restates
    /// `CONNECTION_SEND_WINDOW_BYTES` as a literal. Fail here if the two ever
    /// differ.
    #[test]
    fn env_test_backlog_sizing_restates_the_send_window_exactly() {
        let source = include_str!("../../env-tests/src/fixtures/video/backlog.rs");
        let line = source
            .lines()
            .find(|l| {
                l.trim_start()
                    .starts_with("pub const MH_CONNECTION_SEND_WINDOW_BYTES: u64 =")
            })
            .expect("the backlog sizing fixture declares MH_CONNECTION_SEND_WINDOW_BYTES");
        let value: u64 = line
            .split('=')
            .nth(1)
            .expect("an initialiser")
            .trim()
            .trim_end_matches(';')
            .replace('_', "")
            .parse()
            .expect("a plain integer literal");
        assert_eq!(value, u64::from(CONNECTION_SEND_WINDOW_BYTES));
    }
}

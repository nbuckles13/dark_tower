//! Wire-shape contract tests for the ADR-0036 MC→MH control plane
//! (`dark_tower.internal.v1`).
//!
//! Sibling of `signaling_roundtrip.rs`, and landed for the same reason: the
//! codegen oracle (`packages/proto-gen/scripts/verify-codegen.sh`) checks that
//! TypeScript *symbols* exist or do not exist. It does not check that a field
//! survives encode/decode, and it cannot check presence-vs-absence semantics at
//! all. Without these tests, the reshape's zero-value reasoning — the whole
//! "one hazard, four faces" analysis in the devloop output — is prose locked by
//! nothing.
//!
//! # What these tests deliberately do NOT assert
//!
//! Three normative rules in `internal.proto` are RUNTIME invariants that no test
//! in this crate can express, because the inputs that distinguish a correct
//! implementation from a broken one do not exist in this story
//! (@test: "equivalent mutants under the reachable input space"). They are
//! pinned, with their distinguishing inputs named, in `docs/TODO.md`
//! §Media Path Obligations — not here, because an inert marker in a file that
//! can never construct the input would be prose masquerading as coverage:
//!
//! - **`sender_id` is meeting-scoped** (`SubscriberSlot.sender_id`). A globally
//!   keyed `sender_id` → connection index is a cross-meeting media-crossing
//!   primitive, and it is observationally identical to a correct index until a
//!   SECOND CONCURRENT MEETING exists. Pinned at story task 5.
//! - **An `UNSPECIFIED` transport-mode echo is a mismatch, not a skip**
//!   (`RegisterMeetingResponse.applied_source_streams`; first stated on the
//!   single-mode field 5 that MC-B deleted). The fail-open form's skip branch
//!   is unreachable against a same-version peer. Pinned at story task 6.
//!
//! Story 2 adds three more, owned by the MH tasks that implement them and
//! expressible only against a running handler (a fourth, the
//! `server_muted_sources` duplicate and count-bound rejects, left with that
//! field when MC-B deleted it):
//!
//! - **`EndMeeting` compares against the most recent validation-passing
//!   registration's `mc_id`, not gated on its generation outcome**: needs a
//!   handler holding registration state.
//! - **`EndMeeting` forgets the applied generation**: needs a re-registration
//!   after release on the same handler.
//! - **A mismatch is `FAILED_PRECONDITION`, not an `acknowledged: false`
//!   reply**: a status is not a message field. What this crate CAN pin is why
//!   the rule exists — see `default_end_meeting_response_is_not_an_acknowledgement`.
//!
//! Story 4 (ADR-0039) adds the rules below. Each is a RECEIVER's behaviour, so
//! a wire test can only show that the distinguishing value SURVIVES the wire
//! (which the tests in the story-4 section do); whether the receiver then
//! acts correctly needs the receiver. Their enforcement owners are named once,
//! at the proto field and in `docs/TODO.md` §Media Path Obligations, and are
//! deliberately not restated here:
//!
//! - **`ServingState` UNSPECIFIED is rejected** (`MeetingHeartbeatRequest`).
//! - **An `mc_id` that is not the meeting's registered MC is answered
//!   `FAILED_PRECONDITION`, never RELEASED** — a status, not a field.
//! - **Reconcile is remove-only**: a heartbeat never adds connectivity, and a
//!   key is retired only if bound before the PREVIOUS heartbeat.
//! - **A `HeartbeatVerdict` UNSPECIFIED is counted and acted on in no way.**
//! - **`EndMeetingRequest.cause` UNSPECIFIED is rejected.**
//! - **`heartbeat_interval_ms` 0 rejects the registration.**
//! - **The registration record is upserted before policy validation**, so a
//!   policy refusal still records the meeting and rebinds `mc_id`.
//! - **Owner-silence counts only accepted owner messages and answered
//!   verdicts.**
//! - **`media_dial_public_key` of any length but 32 rejects the registration**
//!   (31 and 33 bytes are representable on the wire; see
//!   `media_dial_public_key_survives_byte_exact_and_any_length_is_representable`).
//!
//! Story 4 GC-3 (`AcquireMediaHandler`, ADR-0039 §3) adds, under the same
//! receiver-only reasoning: the exclude-list cap, an invalid `trigger`
//! (UNSPECIFIED / MEETING_ENDED / unknown number), not-owner and no-capacity are
//! all gRPC statuses decided by GC, and a zero `max_exclude_handler_ids` failing
//! registration is MC's (MC-C). Their tests live with GC
//! (`crates/gc-service/tests/mh_replacement_tests.rs`) and MC. What this file
//! pins is that each distinguishing value survives the wire, in the GC-3
//! section at the end.

// Test code: a failed decode IS the failure signal here, so panicking is the
// assertion mechanism rather than a defect.
//
// `#[expect]`, not `#[allow]`, per ADR-0002 (:290 and the :334 checklist) and the
// form modelled in `clippy.toml:20`. The self-cleaning property is the point and
// it is live here: if a future edit removes the last `.expect()` from this file,
// `#[expect]` warns that the suppression is now dead, whereas `#[allow]` would rot
// silently. Only `expect_used` is listed — this file has no `.unwrap()` and no
// explicit `panic!` (assert macros do not trip `clippy::panic`), so naming the
// sibling's other two lints would itself be an unfulfilled expectation.
//
// The sibling `signaling_roundtrip.rs` uses the older `#![allow]` three-lint form;
// that is a same-owner (protocol) pre-existing deviation tracked in `docs/TODO.md`,
// NOT a licence for this file.
#![expect(
    clippy::expect_used,
    reason = "test: a failed decode IS the failure signal; panicking is the assertion mechanism"
)]

use proto_gen::dark_tower::internal::v1::{
    AcquireMediaHandlerRequest, AcquireMediaHandlerResponse, ApplyRefusal,
    AssignMeetingWithMhRequest, CandidateSource, DisconnectReason, EgressStream, EndMeetingRequest,
    EndMeetingResponse, GetMeetingRegistrationRequest, GetMeetingRegistrationResponse,
    HeartbeatVerdict, MeetingHeartbeatRequest, MeetingHeartbeatResponse, MhAssignment,
    NotifyMeetingEndedOutcome, NotifyMeetingEndedRequest, NotifyMeetingEndedResponse,
    NotifyParticipantConnectedRequest, NotifyParticipantConnectedResponse,
    NotifyParticipantDisconnectedRequest, RegisterMcResponse, RegisterMeetingRequest,
    RegisterMeetingResponse, ReleaseCause, SelectionRules, ServingState, SourceDisposition,
    SourceStream, SourceStreamEcho, SubscriberSlot,
};
use proto_gen::dark_tower::signaling::v1::TransportMode;
use proto_gen::Message;

mod common;
use common::{roundtrip, top_level_field_numbers, UNKNOWN_ENUM_VALUE};

/// The CONSTRUCTIVE half of ADR-0036 §6 make-conflicts-unrepresentable.
///
/// The destructive half — "a behaviour keyed to an egress id with no edge is
/// unrepresentable" — is carried by the shape itself and needs no test: there is
/// no second parallel list to desynchronise. What a test *can* assert is the
/// reciprocal: the edge, its candidate sources and its behaviours travel in ONE
/// message and survive together. If a future edit split them back into parallel
/// lists, this test is where the guarantee would be seen to weaken.
#[test]
fn egress_stream_carries_edge_and_behaviours_in_one_message() {
    let req = RegisterMeetingRequest {
        meeting_id: "meeting-1".to_string(),
        mc_id: "mc-1".to_string(),
        mc_grpc_endpoint: "https://mc:50052".to_string(),
        egress_streams: vec![EgressStream {
            egress_stream_id: 9,
            subscriber: Some(SubscriberSlot {
                sender_id: 42,
                slot_id: 3,
            }),
            candidate_sources: vec![
                CandidateSource {
                    sender_id: 42,
                    stream_number: 0,
                },
                CandidateSource {
                    sender_id: 77,
                    stream_number: 1,
                },
            ],
            priority_group: 5,
            supersede_on_independent_frame: true,
        }],
        selection_rules: Some(SelectionRules {}),
        policy_generation: 7,
        source_streams: Vec::new(),
        heartbeat_interval_ms: 0,
        media_dial_public_key: Vec::new(),
    };

    let decoded = roundtrip(&req);
    let egress = &decoded.egress_streams[0];

    assert_eq!(egress.egress_stream_id, 9);
    let subscriber = egress.subscriber.expect("subscriber survives");
    assert_eq!(subscriber.sender_id, 42);
    assert_eq!(subscriber.slot_id, 3);
    assert_eq!(egress.candidate_sources.len(), 2);
    assert_eq!(egress.candidate_sources[1].sender_id, 77);
    assert_eq!(egress.candidate_sources[1].stream_number, 1);
    assert_eq!(egress.priority_group, 5);
    assert!(egress.supersede_on_independent_frame);
    assert_eq!(decoded.policy_generation, 7);
}

/// An empty `egress_streams` set is legal and means "this handler forwards
/// nothing for this meeting" — a computed output of MC's assignment, never an
/// operator lever. It must survive the wire as empty rather than being
/// indistinguishable from a decode failure.
///
/// Mirrors `signaling_roundtrip.rs`'s empty-target-set test: the same "empty is
/// a value, not an absence" rule on the other side of the contract.
#[test]
fn empty_egress_stream_set_is_legal_and_survives() {
    let req = RegisterMeetingRequest {
        meeting_id: "meeting-1".to_string(),
        mc_id: "mc-1".to_string(),
        mc_grpc_endpoint: "https://mc:50052".to_string(),
        egress_streams: Vec::new(),
        selection_rules: None,
        policy_generation: 1,
        source_streams: Vec::new(),
        heartbeat_interval_ms: 0,
        media_dial_public_key: Vec::new(),
    };

    let decoded = roundtrip(&req);
    assert!(decoded.egress_streams.is_empty());
    assert_eq!(decoded.policy_generation, 1);
}

/// `selection_rules` presence must be distinguishable from its absence.
///
/// `internal.proto` claims this distinguishes "MC declared no rules" from "MC
/// did not speak about rules", and it is the stated reason the field is a NAMED
/// MESSAGE rather than `bytes` or a map. A singular message field carries
/// explicit presence in proto3; nothing tested that it survives the wire.
#[test]
fn selection_rules_presence_is_distinguishable_from_absence() {
    let base = RegisterMeetingRequest {
        meeting_id: "meeting-1".to_string(),
        mc_id: "mc-1".to_string(),
        mc_grpc_endpoint: "https://mc:50052".to_string(),
        egress_streams: Vec::new(),
        selection_rules: None,
        policy_generation: 1,
        source_streams: Vec::new(),
        heartbeat_interval_ms: 0,
        media_dial_public_key: Vec::new(),
    };

    let absent = roundtrip(&base);
    assert!(
        absent.selection_rules.is_none(),
        "absence must survive as None, not as an empty-but-present message"
    );

    let present = roundtrip(&RegisterMeetingRequest {
        selection_rules: Some(SelectionRules {}),
        ..base
    });
    assert!(
        present.selection_rules.is_some(),
        "an empty-but-declared SelectionRules must survive as Some"
    );
}

/// ADR-0036 §8: `applied_generation` reports what MH's live forward path
/// reflects, NEVER an echo of what it received.
///
/// This makes "applied differs from received" representable at the type level:
/// a response asserting applied=4 while the request carried policy_generation=7
/// survives the wire with both values intact and distinct. An implementer who
/// writes `applied_generation: req.policy_generation` deletes the feature while
/// leaving the field, and the contract must at minimum be able to *express* the
/// state that catches it.
#[test]
fn applied_generation_is_independent_of_the_requested_generation() {
    let sent = roundtrip(&RegisterMeetingRequest {
        meeting_id: "meeting-1".to_string(),
        mc_id: "mc-1".to_string(),
        mc_grpc_endpoint: "https://mc:50052".to_string(),
        egress_streams: Vec::new(),
        selection_rules: None,
        policy_generation: 7,
        source_streams: Vec::new(),
        heartbeat_interval_ms: 0,
        media_dial_public_key: Vec::new(),
    });

    let echoed = roundtrip(&RegisterMeetingResponse {
        accepted: true,
        applied_generation: 4,
        handler_id: "mh-1".to_string(),
        applied_source_streams: Vec::new(),
    });

    assert_eq!(sent.policy_generation, 7);
    assert_eq!(echoed.applied_generation, 4);
    assert_ne!(
        echoed.applied_generation, sent.policy_generation,
        "the divergent state ADR-0036 §8 exists to detect must be representable"
    );
    assert_eq!(echoed.handler_id, "mh-1");
}

/// The all-zero response — what a PRE-RESHAPE media handler's absent fields
/// decode to — must be a representable, decodable value.
///
/// This is the wire half of the reshape's zero-value contract: `accepted: true`
/// with `applied_generation: 0`, `handler_id: ""`
/// and no `applied_source_streams` is exactly what MC sees from an old handler,
/// and every one of those readings is documented as "not reported" rather than
/// as a legitimate value. The rules constraining MC's *reaction* are runtime and
/// live in `docs/TODO.md` (see the module header); what is locked here is that
/// the state exists and is not silently identical to a populated response.
#[test]
fn all_zero_response_is_representable_and_distinct_from_a_populated_one() {
    let zeroed = roundtrip(&RegisterMeetingResponse {
        accepted: true,
        applied_generation: 0,
        handler_id: String::new(),
        applied_source_streams: Vec::new(),
    });

    assert!(zeroed.accepted, "`accepted` means received-and-parsed only");
    assert_eq!(zeroed.applied_generation, 0, "0 = nothing applied");
    assert!(zeroed.handler_id.is_empty(), "empty = not reported");
    assert!(
        zeroed.applied_source_streams.is_empty(),
        "no streams echoed = nothing applied; every sent stream is a MISMATCH for MC"
    );

    let populated = roundtrip(&RegisterMeetingResponse {
        accepted: true,
        applied_generation: 1,
        handler_id: "mh-1".to_string(),
        applied_source_streams: Vec::new(),
    });
    assert_ne!(zeroed, populated);
}

// ---------------------------------------------------------------------------
// `NotifyParticipantConnectedResponse.sender_id` (participant->sender_id binding)
// ---------------------------------------------------------------------------
//
// These tests deliberately NAME the boundary values `65_535` and `65_536`.
// That is the opposite of the rule the proto comment follows, and both are
// right: `crates/mh-service/src/routing/mod.rs:55-61` requires boundary tests
// to name the literals outright, because a test written against the same
// constant as the code passes no matter what the constant becomes. Production
// code and proto comments reference the bound; boundary tests restate it on
// purpose. Do not "fix" these into a constant.
//
// What these do NOT assert: that MH rejects, closes, or counts anything. Those
// are runtime behaviours in another crate. What is locked here is that each
// reading the contract distinguishes is REPRESENTABLE and DISTINGUISHABLE on
// the wire -- without which the contract's three-way semantics are prose.

/// `acknowledged: true` with `sender_id: 0` must survive the wire as itself.
///
/// This is the combination the contract calls legal-and-expected: MC
/// acknowledging a notification it cannot answer. It is also the combination a
/// reader is most likely to believe impossible, because this message was a bare
/// ack until this field landed -- so if `acknowledged` is ever gated on instead
/// of `sender_id`, THIS is the value that makes it a bug rather than a nit.
#[test]
fn acknowledged_true_with_sender_id_zero_is_representable_and_distinct() {
    let declined = roundtrip(&NotifyParticipantConnectedResponse {
        acknowledged: true,
        sender_id: 0,
    });

    assert!(
        declined.acknowledged,
        "`acknowledged` means received-and-parsed only, NOT bound"
    );
    assert_eq!(declined.sender_id, 0, "0 = MC has no answer; reject signal");

    let bound = roundtrip(&NotifyParticipantConnectedResponse {
        acknowledged: true,
        sender_id: 5,
    });

    assert_ne!(
        declined, bound,
        "a declined binding must not be wire-identical to a granted one"
    );
}

/// Each class of reading the field comment distinguishes survives encode/decode
/// as a distinct value.
///
/// The `>65535` case is the load-bearing one: `sender_id` is a proto `uint32`
/// carrying 16-bit semantics, so an over-range value IS representable on the
/// wire and reaches the consumer intact rather than being truncated in transit.
/// That is precisely why the contract requires the consumer to reject it, and
/// why `SenderId::from_wire` rejects rather than narrows -- if the wire silently
/// truncated, `65_536` would arrive as `0` and two distinct faults would
/// collapse into one.
#[test]
fn each_sender_id_class_survives_the_wire_distinctly() {
    let no_answer = roundtrip(&NotifyParticipantConnectedResponse {
        acknowledged: true,
        sender_id: 0,
    });
    let lowest_valid = roundtrip(&NotifyParticipantConnectedResponse {
        acknowledged: true,
        sender_id: 1,
    });
    let highest_valid = roundtrip(&NotifyParticipantConnectedResponse {
        acknowledged: true,
        sender_id: 65_535,
    });
    let over_range = roundtrip(&NotifyParticipantConnectedResponse {
        acknowledged: true,
        sender_id: 65_536,
    });

    assert_eq!(no_answer.sender_id, 0);
    assert_eq!(lowest_valid.sender_id, 1);
    assert_eq!(highest_valid.sender_id, 65_535);
    assert_eq!(
        over_range.sender_id, 65_536,
        "an over-range id must arrive INTACT, not truncated: the consumer's \
         reject depends on seeing the real value, and a wire truncation would \
         alias 65_536 onto the reject signal 0"
    );

    assert_ne!(no_answer, lowest_valid);
    assert_ne!(highest_valid, over_range);
}

/// The default (all-zero) response decodes to the reject reading, not to a
/// plausible binding.
///
/// Under the user override this field is a BARE `uint32`, so absent and `0` are
/// one observable. That is safe only because the zero value is the FAIL-CLOSED
/// one. This test is what makes that reasoning checkable rather than asserted:
/// if `sender_id`'s zero value ever stopped meaning "reject", a bare scalar
/// would become the wrong shape and this test is where it would show.
#[test]
fn default_response_decodes_to_the_fail_closed_reading() {
    let defaulted = roundtrip(&NotifyParticipantConnectedResponse::default());

    assert_eq!(
        defaulted.sender_id, 0,
        "absent == 0 == reject: the whole basis for `uint32` over `optional`"
    );
    assert!(
        !defaulted.acknowledged,
        "a defaulted response is not an acknowledgement either"
    );
}

// ---------------------------------------------------------------------------
// Story 2: meeting teardown (R-20). (The R-9 server-muted set's tests left
// with `server_muted_sources` when MC-B deleted it.)
// ---------------------------------------------------------------------------

fn populated_request() -> RegisterMeetingRequest {
    RegisterMeetingRequest {
        meeting_id: "meeting-1".to_string(),
        mc_id: "mc-1".to_string(),
        mc_grpc_endpoint: "https://mc:50052".to_string(),
        egress_streams: vec![EgressStream {
            egress_stream_id: 1,
            subscriber: Some(SubscriberSlot {
                sender_id: 2,
                slot_id: 0,
            }),
            candidate_sources: vec![CandidateSource {
                sender_id: 3,
                stream_number: 0,
            }],
            priority_group: 1,
            supersede_on_independent_frame: false,
        }],
        selection_rules: None,
        policy_generation: 4,
        source_streams: Vec::new(),
        heartbeat_interval_ms: 0,
        media_dial_public_key: Vec::new(),
    }
}

#[test]
fn end_meeting_request_roundtrips() {
    let out = roundtrip(&EndMeetingRequest {
        meeting_id: "meeting-1".to_string(),
        mc_id: "mc-7".to_string(),
        cause: ReleaseCause::MeetingEnded as i32,
    });
    assert_eq!(out.meeting_id, "meeting-1");
    assert_eq!(out.mc_id, "mc-7");
    assert_eq!(out.cause, ReleaseCause::MeetingEnded as i32);
}

/// Why an `mc_id` mismatch is a gRPC error status and never
/// `acknowledged: false`: the default-decoded response IS `false`. An empty
/// reply — including an older peer's — must not be readable as a deliberate
/// refusal, and a refusal must not be readable as an empty reply.
#[test]
fn default_end_meeting_response_is_not_an_acknowledgement() {
    let empty = EndMeetingResponse::decode(&[][..]).expect("empty decodes");
    assert!(!empty.acknowledged);

    let acked = roundtrip(&EndMeetingResponse { acknowledged: true });
    assert!(acked.acknowledged);
    assert_ne!(
        EndMeetingResponse { acknowledged: true }.encode_to_vec(),
        Vec::<u8>::new()
    );
}

/// Why a handler that cannot answer `GetMeetingRegistration` returns a gRPC
/// error status: the default-decoded response IS `registered: false`, which is
/// also the legitimate "not registered" answer, so an empty reply must never
/// stand in for a failure.
#[test]
fn get_meeting_registration_roundtrips_and_defaults_to_not_registered() {
    let out = roundtrip(&GetMeetingRegistrationRequest {
        meeting_id: "meeting-1".to_string(),
    });
    assert_eq!(out.meeting_id, "meeting-1");

    let empty = GetMeetingRegistrationResponse::decode(&[][..]).expect("empty decodes");
    assert!(!empty.registered);
    assert!(roundtrip(&GetMeetingRegistrationResponse { registered: true }).registered);
}

// ---------------------------------------------------------------------------
// `connection_id` on both `NotifyParticipant*Request`s (per-session connectivity)
// ---------------------------------------------------------------------------
//
// The field exists so MC can hold connectivity PER SESSION instead of one bit
// per (participant, handler): a handler leaves connected(P) only when no live
// `connection_id` remains. What this crate can pin is that the readings the
// contract distinguishes are REPRESENTABLE and DISTINGUISHABLE on the wire.
//
// What these deliberately do NOT assert, because they are MC runtime behaviours
// that no encode/decode can express — and an inert marker here would be prose
// masquerading as coverage (the rule this file's header states):
//
// - **A retried Connected with the same id is idempotent**, and the rejected
//   refcount alternative inflates on retry. Both need MC state across two
//   deliveries.
// - **MC's REQUIRED receive-order defence** (retiring a late Connected whose
//   Disconnected already arrived). The distinguishing input is a REORDERED
//   DELIVERY, which a single-message roundtrip cannot construct.
// - **Ids are never reused within an MH process**, and **a Disconnected is
//   terminal for its id**. Both are MH producer obligations; the send-order
//   guarantee is pinned MH-side by a test that one session's Connected and
//   Disconnected carry byte-identical ids, including on the MC-unavailable
//   decline arm.
// - **An empty connection_id is REFUSED (sender_id 0, nothing recorded) and
//   counted.** That is MC behaviour, pinned in mc-service tests.

/// `connection_id` survives the wire on both requests, and the same session's
/// value is byte-identical across the two message types.
///
/// The cross-message equality is the point, not decoration: retiring a
/// connection is a lookup of the Connected's id by the Disconnected's id, so a
/// value that did not survive identically on BOTH would make phantom
/// connectivity unretirable — the exact fail-open this field exists to close.
#[test]
fn connection_id_roundtrips_identically_on_both_notify_requests() {
    let id = "3f6c1f2e-0b7a-4a9d-9c21-7e5f0d8b4a11";

    let connected = roundtrip(&NotifyParticipantConnectedRequest {
        meeting_id: "meeting-1".to_string(),
        participant_id: "user-1".to_string(),
        handler_id: "mh-0".to_string(),
        connection_id: id.to_string(),
    });
    let disconnected = roundtrip(&NotifyParticipantDisconnectedRequest {
        meeting_id: "meeting-1".to_string(),
        participant_id: "user-1".to_string(),
        handler_id: "mh-0".to_string(),
        reason: DisconnectReason::ClientClosed as i32,
        connection_id: id.to_string(),
    });

    assert_eq!(connected.connection_id, id);
    assert_eq!(disconnected.connection_id, id);
    assert_eq!(connected.connection_id, disconnected.connection_id);
}

/// Two sessions of ONE participant on ONE handler are distinguishable.
///
/// This is the whole behavioural difference from the pre-field set semantics.
/// If these two encodings were ever equal, "remove only its own id" would be
/// unimplementable and a single stale disconnect would again drop a live
/// handler.
#[test]
fn two_connections_of_one_participant_on_one_handler_are_distinguishable() {
    let first = NotifyParticipantConnectedRequest {
        meeting_id: "meeting-1".to_string(),
        participant_id: "user-1".to_string(),
        handler_id: "mh-0".to_string(),
        connection_id: "conn-a".to_string(),
    };
    let second = NotifyParticipantConnectedRequest {
        connection_id: "conn-b".to_string(),
        ..first.clone()
    };

    assert_ne!(first.encode_to_vec(), second.encode_to_vec());
    assert_ne!(
        roundtrip(&first).connection_id,
        roundtrip(&second).connection_id
    );
}

/// An OMITTED `connection_id` and an EMPTY one are ONE observable, on both
/// requests.
///
/// This is what makes REQUIRED enforceable: a peer that omits the field and one
/// that sends `""` are indistinguishable (a proto3 non-optional string decodes
/// an absent field to `""`, and an empty value emits no bytes), so MC refuses
/// both. A future edit making this field `optional` would split these two into
/// different readings and break that equivalence, which is precisely why the
/// field is a bare `string`.
#[test]
fn absent_and_empty_connection_id_are_one_observable() {
    let empty_connected = NotifyParticipantConnectedRequest {
        meeting_id: "meeting-1".to_string(),
        participant_id: "user-1".to_string(),
        handler_id: "mh-0".to_string(),
        connection_id: String::new(),
    };
    let bytes = empty_connected.encode_to_vec();

    // POSITIVE CONTROL FIRST. `0x22` is field 4, wire type 2. Asserting only its
    // ABSENCE would pass just as happily against a needle that can never appear
    // (a wrong tag number, or a field that stopped being emitted at all), so the
    // same needle is first shown to APPEAR when the field is populated. The
    // surrounding string values deliberately contain no `"` (0x22) byte, which
    // is what keeps the absence reading unambiguous.
    let populated_bytes = NotifyParticipantConnectedRequest {
        connection_id: "conn-a".to_string(),
        ..empty_connected.clone()
    }
    .encode_to_vec();
    assert!(
        populated_bytes.contains(&0x22),
        "positive control: a populated connection_id MUST emit the field-4 tag"
    );
    assert!(
        !bytes.contains(&0x22),
        "an empty connection_id must emit no field-4 tag, so absent and empty coincide"
    );
    assert!(
        bytes.len() < populated_bytes.len(),
        "the empty encoding must be strictly shorter than the populated one"
    );
    assert_eq!(
        NotifyParticipantConnectedRequest::decode(&bytes[..])
            .expect("decodes")
            .connection_id,
        ""
    );

    let empty_disconnected = NotifyParticipantDisconnectedRequest {
        meeting_id: "meeting-1".to_string(),
        participant_id: "user-1".to_string(),
        handler_id: "mh-0".to_string(),
        reason: DisconnectReason::ClientClosed as i32,
        connection_id: String::new(),
    };
    assert_eq!(
        roundtrip(&empty_disconnected).connection_id,
        "",
        "the empty reading must be reachable on the disconnect path too (refused there as well)"
    );

    // A default-decoded request is the pre-field peer's message exactly.
    assert_eq!(
        NotifyParticipantConnectedRequest::decode(&[][..])
            .expect("empty decodes")
            .connection_id,
        ""
    );
    assert_eq!(
        NotifyParticipantDisconnectedRequest::decode(&[][..])
            .expect("empty decodes")
            .connection_id,
        ""
    );
}

/// The field is OPAQUE: a value that is not a UUID survives unchanged.
///
/// The proto states MH's v4 UUID as an implementation fact and NOT as contract.
/// This pins the wire half of that, so a consumer that grows a UUID-shape
/// assumption is breaking a documented rule rather than an unstated one. The
/// value below is deliberately not parseable as a UUID.
#[test]
fn connection_id_is_opaque_and_not_required_to_be_a_uuid() {
    let opaque = "s7:not-a-uuid/AAAA==";
    let out = roundtrip(&NotifyParticipantConnectedRequest {
        meeting_id: "meeting-1".to_string(),
        participant_id: "user-1".to_string(),
        handler_id: "mh-0".to_string(),
        connection_id: opaque.to_string(),
    });
    assert_eq!(out.connection_id, opaque);
}

// ---------------------------------------------------------------------------
// Story 3: per-stream source declarations and the per-stream echo (R-16, R-17,
// R-20)
// ---------------------------------------------------------------------------
//
// What these do NOT assert: MH's immediate hard rejects (duplicate
// (sender, stream), UNSPECIFIED disposition or transport, undeclared candidate,
// mixed candidate modes, the count bound, egress present with an empty list),
// and MC's per-stream echo comparison. Those are runtime
// behaviours owned by MH-A1 and MC-A. What is locked here is that every input
// those rules read is REPRESENTABLE and survives the wire as written -- in
// particular that the wire does not dedupe, reorder or default anything the
// rejects need to see.

fn source(sender_id: u32, stream_number: u32, mode: TransportMode, d: i32) -> SourceStream {
    SourceStream {
        sender_id,
        stream_number,
        transport_mode: mode as i32,
        disposition: d,
    }
}

/// Every disposition, UNSPECIFIED included (MH must SEE it to reject it),
/// survives by value AND order, and a duplicate (sender, stream) survives too:
/// the duplicate reject needs both entries on the wire.
#[test]
fn source_streams_roundtrip_every_disposition_in_order_with_duplicates() {
    let streams = vec![
        source(
            2,
            0,
            TransportMode::Datagram,
            SourceDisposition::Forward as i32,
        ),
        source(
            2,
            1,
            TransportMode::StreamPerGroup,
            SourceDisposition::Paused as i32,
        ),
        source(
            3,
            0,
            TransportMode::Datagram,
            SourceDisposition::DropAtIngress as i32,
        ),
        source(
            3,
            1,
            TransportMode::Unspecified,
            SourceDisposition::Unspecified as i32,
        ),
        source(
            3,
            1,
            TransportMode::StreamPerGroup,
            SourceDisposition::Forward as i32,
        ),
    ];
    let decoded = roundtrip(&RegisterMeetingRequest {
        source_streams: streams.clone(),
        ..populated_request()
    });
    assert_eq!(decoded.source_streams, streams);
    // The additive field does not disturb the policy it rides with.
    assert_eq!(decoded.policy_generation, 4);
    assert_eq!(decoded.egress_streams.len(), 1);
}

/// The disposition numbers are frozen, and UNSPECIFIED is the fail-closed zero.
#[test]
fn source_disposition_numbers_are_pinned() {
    assert_eq!(SourceDisposition::Unspecified as i32, 0);
    assert_eq!(SourceDisposition::Forward as i32, 1);
    assert_eq!(SourceDisposition::Paused as i32, 2);
    assert_eq!(SourceDisposition::DropAtIngress as i32, 3);
}

/// Open enum: an unknown disposition decodes as its integer for MH to reject,
/// never as a named value and never as a decode failure.
#[test]
fn unknown_source_disposition_decodes_as_an_open_integer() {
    let decoded = roundtrip(&RegisterMeetingRequest {
        source_streams: vec![source(2, 0, TransportMode::Datagram, UNKNOWN_ENUM_VALUE)],
        ..populated_request()
    });
    assert_eq!(decoded.source_streams[0].disposition, UNKNOWN_ENUM_VALUE);
    assert!(SourceDisposition::try_from(UNKNOWN_ENUM_VALUE).is_err());
}

/// An EMPTY `source_streams` emits no field 8: byte-identical to an MC that
/// never heard of the field. With egress present MH rejects that as
/// `rejected_transport_inconsistent` (every candidate undeclared); this pins
/// that the wire leaves the absence observable.
#[test]
fn empty_source_streams_emit_no_field_8_and_a_populated_list_does() {
    let empty = top_level_field_numbers(&populated_request().encode_to_vec());
    assert!(
        !empty.contains(&8),
        "empty list must emit no field 8: {empty:?}"
    );
    assert!(
        empty.contains(&4),
        "positive control: the walker sees the edges"
    );

    let populated = top_level_field_numbers(
        &RegisterMeetingRequest {
            source_streams: vec![source(
                2,
                0,
                TransportMode::Datagram,
                SourceDisposition::Forward as i32,
            )],
            ..populated_request()
        }
        .encode_to_vec(),
    );
    assert!(populated.contains(&8), "a populated list must emit field 8");
}

fn echo(sender_id: u32, stream_number: u32, mode: TransportMode) -> SourceStreamEcho {
    SourceStreamEcho {
        sender_id,
        stream_number,
        transport_mode: mode as i32,
    }
}

fn response_with(echoes: Vec<SourceStreamEcho>) -> RegisterMeetingResponse {
    RegisterMeetingResponse {
        accepted: true,
        applied_generation: 4,
        handler_id: "mh-1".to_string(),
        applied_source_streams: echoes,
    }
}

/// THE SWAP CASE the per-stream echo exists for: two echoes whose per-MODE
/// COUNTS match the correct echo (one datagram, one stream-per-group) but whose
/// per-STREAM modes are swapped. On the wire the two are different values, so
/// a per-stream comparison can tell them apart where counts cannot.
#[test]
fn a_swapped_echo_is_distinct_per_stream_though_its_mode_counts_match() {
    let correct = roundtrip(&response_with(vec![
        echo(2, 0, TransportMode::Datagram),
        echo(2, 1, TransportMode::StreamPerGroup),
    ]));
    let swapped = roundtrip(&response_with(vec![
        echo(2, 0, TransportMode::StreamPerGroup),
        echo(2, 1, TransportMode::Datagram),
    ]));

    let counts = |r: &RegisterMeetingResponse| {
        let mut modes: Vec<i32> = r
            .applied_source_streams
            .iter()
            .map(|e| e.transport_mode)
            .collect();
        modes.sort_unstable();
        modes
    };
    assert_eq!(counts(&correct), counts(&swapped), "counts read green");
    assert_ne!(
        correct.applied_source_streams, swapped.applied_source_streams,
        "per stream, the swap is visible"
    );
    // An UNSPECIFIED echo survives as itself (a mismatch for MC, never a skip).
    let unspecified = roundtrip(&response_with(vec![echo(2, 0, TransportMode::Unspecified)]));
    assert_eq!(
        unspecified.applied_source_streams[0].transport_mode,
        TransportMode::Unspecified as i32
    );
}

/// An EMPTY echo emits no field 6, so it is byte-identical to an MH that never
/// heard of the field -- for MC that is "every sent stream missing", a
/// mismatch, which only works if empty stays empty on the wire.
#[test]
fn empty_echo_emits_no_field_6_and_a_populated_one_does() {
    let empty = top_level_field_numbers(&response_with(Vec::new()).encode_to_vec());
    assert!(
        !empty.contains(&6),
        "empty echo must emit no field 6: {empty:?}"
    );
    assert!(
        empty.contains(&2),
        "positive control: applied_generation present"
    );

    let populated = top_level_field_numbers(
        &response_with(vec![echo(2, 0, TransportMode::Datagram)]).encode_to_vec(),
    );
    assert!(populated.contains(&6));
}

/// Frozen tag numbers of the new internal messages, read from the bytes (a
/// round trip through one codegen cannot catch a wrong tag).
#[test]
fn source_stream_and_echo_frozen_tags_are_on_the_wire() {
    let stream = top_level_field_numbers(
        &source(
            1,
            1,
            TransportMode::Datagram,
            SourceDisposition::Forward as i32,
        )
        .encode_to_vec(),
    );
    assert_eq!(stream, vec![1, 2, 3, 4]);

    let echoed = top_level_field_numbers(&echo(1, 1, TransportMode::Datagram).encode_to_vec());
    assert_eq!(echoed, vec![1, 2, 3]);
}

// ---------------------------------------------------------------------------
// Story 4 (ADR-0039 §1, §5, §6): the release vocabulary, the per-(meeting,
// handler) heartbeat, and the registration's cadence and dial-key fields.
//
// Every zero on these fields is a REJECT or MALFORMED reading except one,
// `ApplyRefusal`'s, which means "no refusal" by design. The default-decode
// tests below pin each zero to its fail-closed reading, so a peer that omits a
// field is read exactly as the proto says.
// ---------------------------------------------------------------------------

// Frozen tags of the story-4 fields, as literals (the in-file precedent:
// boundary tests pin tags as literals against `top_level_field_numbers`).
const HB_MEETING_ID: u64 = 1;
const HB_CONNECTION_IDS: u64 = 8;
const RMR_POLICY_GENERATION: u64 = 6;
const RMR_HEARTBEAT_INTERVAL_MS: u64 = 9;
const RMR_MEDIA_DIAL_PUBLIC_KEY: u64 = 10;
const EMR_CAUSE: u64 = 3;

const KEY: [u8; 32] = [
    0x00, 0xFF, 0x01, 0xFE, 0x00, 0x00, 0xFF, 0xFF, 0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80,
    0x90, 0xA0, 0xB0, 0xC0, 0xD0, 0xE0, 0xF0, 0x00, 0x7F, 0x80, 0x81, 0x00, 0xFF, 0x00, 0xFF, 0x00,
];

fn heartbeat() -> MeetingHeartbeatRequest {
    MeetingHeartbeatRequest {
        meeting_id: "meeting-1".to_string(),
        mc_id: "mc-1".to_string(),
        handler_id: "mh-1".to_string(),
        serving_state: ServingState::Draining as i32,
        drain_remaining_ms: 4_500,
        // Above u32::MAX: the field is uint64 like the generation it reports.
        applied_generation: u64::from(u32::MAX) + 7,
        apply_refusal: ApplyRefusal::EdgeCap as i32,
        connection_ids: vec!["c-2".to_string(), "c-1".to_string(), "c-2".to_string()],
    }
}

/// Every field by value. `connection_ids` keeps ORDER and DUPLICATES: the wire
/// neither dedupes nor sorts, so the remove-only reconcile sees exactly what
/// MH sent.
#[test]
fn meeting_heartbeat_request_roundtrips_every_field_by_value() {
    let sent = heartbeat();
    let got = roundtrip(&sent);
    assert_eq!(got.meeting_id, "meeting-1");
    assert_eq!(got.mc_id, "mc-1");
    assert_eq!(got.handler_id, "mh-1");
    assert_eq!(got.serving_state, ServingState::Draining as i32);
    assert_eq!(got.drain_remaining_ms, 4_500);
    assert_eq!(got.applied_generation, u64::from(u32::MAX) + 7);
    assert_eq!(got.apply_refusal, ApplyRefusal::EdgeCap as i32);
    assert_eq!(got.connection_ids, vec!["c-2", "c-1", "c-2"]);
    assert_eq!(got, sent);
}

/// RELEASED with the misroute cause (UNSPECIFIED) and RELEASED with a removal
/// trigger stay distinct on the wire: MH's count of misroutes, and its
/// `trigger` projection, depend on it.
#[test]
fn meeting_heartbeat_response_roundtrips_and_released_causes_stay_distinct() {
    let removal = MeetingHeartbeatResponse {
        verdict: HeartbeatVerdict::Released as i32,
        cause: ReleaseCause::HeartbeatTimeout as i32,
    };
    let misroute = MeetingHeartbeatResponse {
        verdict: HeartbeatVerdict::Released as i32,
        cause: ReleaseCause::Unspecified as i32,
    };
    assert_eq!(roundtrip(&removal), removal);
    assert_eq!(roundtrip(&misroute), misroute);
    assert_ne!(removal.encode_to_vec(), misroute.encode_to_vec());
    let owned = roundtrip(&MeetingHeartbeatResponse {
        verdict: HeartbeatVerdict::Owned as i32,
        cause: ReleaseCause::Unspecified as i32,
    });
    assert_eq!(owned.verdict, HeartbeatVerdict::Owned as i32);
    assert_eq!(owned.cause, ReleaseCause::Unspecified as i32);
}

/// The registration's cadence survives, and does not disturb the policy it
/// rides with.
#[test]
fn heartbeat_interval_ms_roundtrips() {
    let got = roundtrip(&RegisterMeetingRequest {
        heartbeat_interval_ms: 2_000,
        media_dial_public_key: KEY.to_vec(),
        ..populated_request()
    });
    assert_eq!(got.heartbeat_interval_ms, 2_000);
    assert_eq!(got.policy_generation, 4);
    assert_eq!(got.egress_streams.len(), 1);
}

/// 32 bytes containing 0x00 and 0xFF survive byte-exact. 31 and 33 bytes are
/// REPRESENTABLE: the exactly-32 rule is a receiver reject, not a wire
/// property, which is why it is named in this file's header.
#[test]
fn media_dial_public_key_survives_byte_exact_and_any_length_is_representable() {
    let got = roundtrip(&RegisterMeetingRequest {
        media_dial_public_key: KEY.to_vec(),
        ..populated_request()
    });
    assert_eq!(got.media_dial_public_key, KEY.to_vec());
    for len in [31, 33] {
        let key = vec![0xA5; len];
        let got = roundtrip(&RegisterMeetingRequest {
            media_dial_public_key: key.clone(),
            ..populated_request()
        });
        assert_eq!(got.media_dial_public_key, key, "{len} bytes");
    }
}

/// Every new tag, read from the bytes against its frozen literal.
#[test]
fn story4_frozen_tags_are_on_the_wire() {
    let one_id = MeetingHeartbeatRequest {
        connection_ids: vec!["c-1".to_string()],
        ..heartbeat()
    };
    let expected = vec![HB_MEETING_ID, 2, 3, 4, 5, 6, 7, HB_CONNECTION_IDS];
    assert_eq!(top_level_field_numbers(&one_id.encode_to_vec()), expected);

    let response = MeetingHeartbeatResponse {
        verdict: HeartbeatVerdict::Released as i32,
        cause: ReleaseCause::PlannedTransfer as i32,
    };
    let expected = vec![1, 2];
    assert_eq!(top_level_field_numbers(&response.encode_to_vec()), expected);

    let register = RegisterMeetingRequest {
        heartbeat_interval_ms: 2_000,
        media_dial_public_key: KEY.to_vec(),
        ..populated_request()
    };
    let (interval, key) = (RMR_HEARTBEAT_INTERVAL_MS, RMR_MEDIA_DIAL_PUBLIC_KEY);
    let fields = top_level_field_numbers(&register.encode_to_vec());
    assert!(
        fields.contains(&interval) && fields.contains(&key),
        "{fields:?}"
    );

    let end = EndMeetingRequest {
        meeting_id: "m".to_string(),
        mc_id: "mc".to_string(),
        cause: ReleaseCause::MeetingEnded as i32,
    };
    let cause = EMR_CAUSE;
    assert_eq!(
        top_level_field_numbers(&end.encode_to_vec()),
        vec![1, 2, cause]
    );
}

/// Enum numbers are frozen, and every UNSPECIFIED is 0.
#[test]
fn story4_enum_numbers_are_pinned() {
    assert_eq!(ReleaseCause::Unspecified as i32, 0);
    assert_eq!(ReleaseCause::HeartbeatTimeout as i32, 1);
    assert_eq!(ReleaseCause::ApplyLag as i32, 2);
    assert_eq!(ReleaseCause::PlannedTransfer as i32, 3);
    assert_eq!(ReleaseCause::MeetingEnded as i32, 4);

    assert_eq!(ServingState::Unspecified as i32, 0);
    assert_eq!(ServingState::Serving as i32, 1);
    assert_eq!(ServingState::Draining as i32, 2);

    assert_eq!(HeartbeatVerdict::Unspecified as i32, 0);
    assert_eq!(HeartbeatVerdict::Owned as i32, 1);
    assert_eq!(HeartbeatVerdict::Released as i32, 2);

    assert_eq!(ApplyRefusal::Unspecified as i32, 0);
    assert_eq!(ApplyRefusal::Invalid as i32, 1);
    assert_eq!(ApplyRefusal::TransportInconsistent as i32, 2);
    assert_eq!(ApplyRefusal::StreamCeiling as i32, 3);
    assert_eq!(ApplyRefusal::EdgeCap as i32, 4);
}

/// What a peer that sends nothing decodes to. Each zero lands on its
/// fail-closed reading: a verdict that is neither OWNED nor RELEASED, a
/// serving state and a cause that are rejected, an interval that rejects the
/// registration. `ApplyRefusal`'s zero is the ONE deliberately non-reject
/// zero: "no refusal".
#[test]
fn default_decodes_land_on_the_fail_closed_reading() {
    let response = MeetingHeartbeatResponse::decode(&[][..]).expect("empty decodes");
    assert_eq!(response.verdict, HeartbeatVerdict::Unspecified as i32);
    assert_ne!(response.verdict, HeartbeatVerdict::Owned as i32);
    assert_ne!(response.verdict, HeartbeatVerdict::Released as i32);
    assert_eq!(response.cause, ReleaseCause::Unspecified as i32);

    let request = MeetingHeartbeatRequest::decode(&[][..]).expect("empty decodes");
    assert_eq!(request.serving_state, ServingState::Unspecified as i32);
    assert_ne!(request.serving_state, ServingState::Serving as i32);
    assert_eq!(request.apply_refusal, ApplyRefusal::Unspecified as i32);
    assert_eq!(request.applied_generation, 0);
    assert!(request.connection_ids.is_empty());

    let end = EndMeetingRequest::decode(&[][..]).expect("empty decodes");
    assert_eq!(end.cause, ReleaseCause::Unspecified as i32);

    let register = RegisterMeetingRequest::decode(&[][..]).expect("empty decodes");
    assert_eq!(register.heartbeat_interval_ms, 0);
    assert!(register.media_dial_public_key.is_empty());
}

/// Open enums: an unknown number on every new enum field survives as its
/// integer (for the receiver to reject or count), and never maps to a named
/// value.
#[test]
fn unknown_story4_enum_values_decode_as_open_integers() {
    let request = roundtrip(&MeetingHeartbeatRequest {
        serving_state: UNKNOWN_ENUM_VALUE,
        apply_refusal: UNKNOWN_ENUM_VALUE,
        ..heartbeat()
    });
    assert_eq!(request.serving_state, UNKNOWN_ENUM_VALUE);
    assert_eq!(request.apply_refusal, UNKNOWN_ENUM_VALUE);

    let response = roundtrip(&MeetingHeartbeatResponse {
        verdict: UNKNOWN_ENUM_VALUE,
        cause: UNKNOWN_ENUM_VALUE,
    });
    assert_eq!(response.verdict, UNKNOWN_ENUM_VALUE);
    assert_eq!(response.cause, UNKNOWN_ENUM_VALUE);

    let end = roundtrip(&EndMeetingRequest {
        meeting_id: "m".to_string(),
        mc_id: "mc".to_string(),
        cause: UNKNOWN_ENUM_VALUE,
    });
    assert_eq!(end.cause, UNKNOWN_ENUM_VALUE);

    assert!(ServingState::try_from(UNKNOWN_ENUM_VALUE).is_err());
    assert!(ApplyRefusal::try_from(UNKNOWN_ENUM_VALUE).is_err());
    assert!(HeartbeatVerdict::try_from(UNKNOWN_ENUM_VALUE).is_err());
    assert!(ReleaseCause::try_from(UNKNOWN_ENUM_VALUE).is_err());
}

/// An EMPTY `connection_ids` emits no field, so it is one observable with an
/// absent list: MC reads both as "MH holds none for this meeting" and, under
/// the remove-only reconcile, may retire every key bound before the previous
/// heartbeat. The positive control shows a populated list does emit it.
#[test]
fn empty_connection_ids_emit_no_field_and_a_populated_list_does() {
    let tag = HB_CONNECTION_IDS;
    let empty = MeetingHeartbeatRequest {
        connection_ids: Vec::new(),
        ..heartbeat()
    };
    let fields = top_level_field_numbers(&empty.encode_to_vec());
    assert!(!fields.contains(&tag), "{fields:?}");
    assert!(
        fields.contains(&HB_MEETING_ID),
        "positive control: the rest of the message is present"
    );
    assert!(top_level_field_numbers(&heartbeat().encode_to_vec()).contains(&tag));
}

/// An EMPTY `media_dial_public_key` emits no field (this commit's MC sends
/// it empty until MC-D); a populated one does.
#[test]
fn empty_media_dial_public_key_emits_no_field_and_a_populated_one_does() {
    let tag = RMR_MEDIA_DIAL_PUBLIC_KEY;
    let empty = top_level_field_numbers(&populated_request().encode_to_vec());
    assert!(!empty.contains(&tag), "{empty:?}");
    assert!(empty.contains(&RMR_POLICY_GENERATION), "positive control");
    let populated = RegisterMeetingRequest {
        media_dial_public_key: KEY.to_vec(),
        ..populated_request()
    };
    assert!(top_level_field_numbers(&populated.encode_to_vec()).contains(&tag));
}

// ============================================================================
// Story 4 GC-3 (ADR-0039 §3): the MC→GC replacement grant and its cap.
// ============================================================================

fn acquire_request() -> AcquireMediaHandlerRequest {
    AcquireMediaHandlerRequest {
        meeting_id: "meeting-1".to_string(),
        controller_id: "mc-7".to_string(),
        exclude_handler_ids: vec!["mh-a".to_string(), "mh-b".to_string(), "mh-a".to_string()],
        trigger: ReleaseCause::HeartbeatTimeout as i32,
        replaced_handler_id: Some("mh-a".to_string()),
    }
}

/// Every field survives, and the exclude list keeps order AND duplicates: the
/// cap is checked on the raw length, so the wire must not collapse a repeated
/// id (a set-collapsing transport would make cap+1 look like cap).
#[test]
fn acquire_media_handler_request_roundtrips_with_duplicates_preserved() {
    let out = roundtrip(&acquire_request());
    assert_eq!(out, acquire_request());
    assert_eq!(out.exclude_handler_ids.len(), 3);
}

/// `replaced_handler_id` has explicit presence: absent (no replaced handler,
/// `gc_view=unregistered`) and present-but-empty (malformed, INVALID_ARGUMENT)
/// must decode as different values, and a populated one as itself.
#[test]
fn replaced_handler_id_absent_empty_and_populated_are_distinct() {
    let absent = roundtrip(&AcquireMediaHandlerRequest {
        replaced_handler_id: None,
        ..acquire_request()
    });
    let empty = roundtrip(&AcquireMediaHandlerRequest {
        replaced_handler_id: Some(String::new()),
        ..acquire_request()
    });
    assert_eq!(absent.replaced_handler_id, None);
    assert_eq!(empty.replaced_handler_id, Some(String::new()));
    assert_ne!(absent, empty);
    assert_eq!(
        roundtrip(&acquire_request()).replaced_handler_id.as_deref(),
        Some("mh-a")
    );
}

/// Every `trigger` value GC must REJECT reaches it as itself: UNSPECIFIED (the
/// default), MEETING_ENDED, and an unknown number (proto3 enums are open, so it
/// decodes rather than failing). Positive control: a removal value survives.
#[test]
fn every_invalid_trigger_survives_the_wire_for_gc_to_reject() {
    for t in [
        ReleaseCause::Unspecified as i32,
        ReleaseCause::MeetingEnded as i32,
        UNKNOWN_ENUM_VALUE,
    ] {
        let out = roundtrip(&AcquireMediaHandlerRequest {
            trigger: t,
            ..acquire_request()
        });
        assert_eq!(out.trigger, t);
    }
    let unspecified = AcquireMediaHandlerRequest::decode(&[][..]).expect("empty decodes");
    assert_eq!(unspecified.trigger, ReleaseCause::Unspecified as i32);
    assert_eq!(
        roundtrip(&acquire_request()).trigger,
        ReleaseCause::HeartbeatTimeout as i32
    );
}

/// The default response carries NO assignment: an OK with an empty body is not
/// a grant (the receiver fails closed). Positive control: a populated grant
/// survives with every endpoint.
#[test]
fn default_acquire_response_carries_no_assignment() {
    let empty = AcquireMediaHandlerResponse::decode(&[][..]).expect("empty decodes");
    assert_eq!(empty.assignment, None);

    let granted = MhAssignment {
        mh_id: "mh-c".to_string(),
        webtransport_endpoint: "https://mh-c.example:443".to_string(),
        grpc_endpoint: "https://10.0.0.3:50053".to_string(),
    };
    let out = roundtrip(&AcquireMediaHandlerResponse {
        assignment: Some(granted.clone()),
    });
    assert_eq!(out.assignment, Some(granted));
}

const RMC_MAX_EXCLUDE_HANDLER_IDS: u64 = 5;

/// A GC predating the cap sends no field 5, which decodes as 0 -- the value MC
/// must refuse (MC-C). A populated cap emits tag 5 and survives.
#[test]
fn absent_max_exclude_handler_ids_decodes_as_zero_and_a_populated_cap_survives() {
    let old_gc = RegisterMcResponse {
        accepted: true,
        message: String::new(),
        fast_heartbeat_interval_ms: 10_000,
        comprehensive_heartbeat_interval_ms: 30_000,
        max_exclude_handler_ids: 0,
    };
    let fields = top_level_field_numbers(&old_gc.encode_to_vec());
    assert!(!fields.contains(&RMC_MAX_EXCLUDE_HANDLER_IDS), "{fields:?}");
    assert_eq!(roundtrip(&old_gc).max_exclude_handler_ids, 0);

    let new_gc = RegisterMcResponse {
        max_exclude_handler_ids: 16,
        ..old_gc
    };
    let fields = top_level_field_numbers(&new_gc.encode_to_vec());
    assert!(fields.contains(&RMC_MAX_EXCLUDE_HANDLER_IDS), "{fields:?}");
    assert_eq!(roundtrip(&new_gc).max_exclude_handler_ids, 16);
}

/// The GC-3 tags are frozen: request 1..=5 in order (a repeated string emits
/// one tag-3 record per entry), response assignment at 1.
#[test]
fn gc3_frozen_tags_are_on_the_wire() {
    let one_exclude = AcquireMediaHandlerRequest {
        exclude_handler_ids: vec!["mh-a".to_string()],
        ..acquire_request()
    };
    assert_eq!(
        top_level_field_numbers(&one_exclude.encode_to_vec()),
        vec![1, 2, 3, 4, 5]
    );
    let response = AcquireMediaHandlerResponse {
        assignment: Some(MhAssignment {
            mh_id: "mh-c".to_string(),
            ..MhAssignment::default()
        }),
    };
    assert_eq!(top_level_field_numbers(&response.encode_to_vec()), vec![1]);
}

// ---------------------------------------------------------------------------
// Meeting-end incarnation fence (2026-11-15)
// ---------------------------------------------------------------------------

const ASSIGNMENT_ID: &str = "6f1c2a0e-3b4d-4e5f-8a9b-0c1d2e3f4a5b";

#[test]
fn assign_request_carries_the_assignment_id_on_tag_4() {
    let req = AssignMeetingWithMhRequest {
        meeting_id: "m-1".to_string(),
        mh_assignments: Vec::new(),
        requesting_gc_id: "gc-1".to_string(),
        assignment_id: ASSIGNMENT_ID.to_string(),
    };
    assert!(top_level_field_numbers(&req.encode_to_vec()).contains(&4));
    assert_eq!(roundtrip(&req).assignment_id, ASSIGNMENT_ID);
}

#[test]
fn notify_request_carries_controller_and_assignment_id() {
    let req = NotifyMeetingEndedRequest {
        meeting_id: "m-1".to_string(),
        region: "us-east-1".to_string(),
        controller_id: "mc-a".to_string(),
        assignment_id: ASSIGNMENT_ID.to_string(),
    };
    assert_eq!(
        top_level_field_numbers(&req.encode_to_vec()),
        vec![1, 2, 3, 4]
    );
    let back = roundtrip(&req);
    assert_eq!(back.controller_id, "mc-a");
    assert_eq!(back.assignment_id, ASSIGNMENT_ID);
}

/// `outcome` lives on tag 2; tag 1 (`acknowledged`) is reserved, and an empty
/// reply decodes as the fail-closed UNSPECIFIED, never as a success.
#[test]
fn notify_response_outcome_is_tag_2_and_defaults_to_unspecified() {
    for outcome in [
        NotifyMeetingEndedOutcome::Ended,
        NotifyMeetingEndedOutcome::NotCurrent,
    ] {
        let resp = NotifyMeetingEndedResponse {
            outcome: outcome.into(),
        };
        assert_eq!(top_level_field_numbers(&resp.encode_to_vec()), vec![2]);
        assert_eq!(roundtrip(&resp).outcome(), outcome);
    }
    let empty = NotifyMeetingEndedResponse::decode(&[][..]).expect("decode");
    assert_eq!(empty.outcome(), NotifyMeetingEndedOutcome::Unspecified);
    // CONVENTIONS §5, the case the reservation exists for: an OLD-shape reply
    // `acknowledged: true` (tag 1 varint 1) decodes as UNSPECIFIED (a defect
    // MC refuses), never as a success.
    let old_shape = NotifyMeetingEndedResponse::decode(&[0x08, 0x01][..]).expect("decode");
    assert_eq!(old_shape.outcome(), NotifyMeetingEndedOutcome::Unspecified);
    assert_ne!(
        NotifyMeetingEndedOutcome::Ended as i32,
        NotifyMeetingEndedOutcome::NotCurrent as i32
    );
}

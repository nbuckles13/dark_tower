# Dark Tower - API Contracts

This document defines the interfaces and communication patterns between Dark Tower components.

## Overview

```
┌──────────┐
│  Client  │
└─────┬────┘
      │
      │ HTTP/3: Meeting management
      ▼
┌──────────────────┐
│ Global Controller│
└─────┬────────────┘
      │
      │ Internal API: Meeting discovery
      ▼
┌────────────────────┐
│ Meeting Controller │◄─────┐
└─────┬──────────────┘      │
      │                     │ WebTransport: Media control
      │ WebTransport:       │
      │ Signaling           │
      ▼                     │
┌──────────┐          ┌─────┴──────┐
│  Client  │◄────────►│Media Handler│
└──────────┘          └────────────┘
   WebTransport: Media streams
```

## 1. Client ↔ Global Controller

**Transport**: HTTP/3 (for transactional requests)

### 1.1 Create Meeting

**Endpoint**: `POST /api/v1/meetings`

> The JSON examples in 1.1–1.3 are early design sketches and use snake_case keys. The implemented API uses camelCase keys throughout (ADR-0004, "JSON bodies"): `displayName`, `maxParticipants`, `meetingId`, `createdAt`, and so on.

**Request**:
```json
{
  "display_name": "Team Standup",
  "max_participants": 100,
  "settings": {
    "enable_e2e_encryption": true,
    "require_auth": false,
    "recording_enabled": false
  }
}
```

**Response** (201 Created):
```json
{
  "meeting_id": "550e8400-e29b-41d4-a716-446655440000",
  "meeting_url": "https://darktower.example.com/m/abc123",
  "join_token": "eyJhbGciOiJIUzI1NiIs...",
  "meeting_controller_url": "https://us-west-1.darktower.example.com:4433/wt",
  "created_at": "2025-01-16T12:00:00Z"
}
```

### 1.2 Get Meeting Info

**Endpoint**: `GET /api/v1/meetings/{meeting_id}`

**Response** (200 OK):
```json
{
  "meeting_id": "550e8400-e29b-41d4-a716-446655440000",
  "display_name": "Team Standup",
  "participant_count": 5,
  "max_participants": 100,
  "created_at": "2025-01-16T12:00:00Z",
  "meeting_controller_region": "us-west-1",
  "meeting_controller_url": "https://us-west-1.darktower.example.com:4433/wt"
}
```

### 1.3 List Meetings

**Endpoint**: `GET /api/v1/meetings?user_id={user_id}&active=true`

**Response** (200 OK):
```json
{
  "meetings": [
    {
      "meeting_id": "550e8400-e29b-41d4-a716-446655440000",
      "display_name": "Team Standup",
      "participant_count": 5,
      "created_at": "2025-01-16T12:00:00Z"
    }
  ],
  "total": 1
}
```

### 1.4 Authentication

**Endpoint**: `POST /api/v1/auth/service/token` (Auth Controller). JSON keys are camelCase (ADR-0004, "JSON bodies"). A deployed service sends `clientAssertionType` and `clientAssertion` (its Kubernetes service account token, ADR-0041) instead of `clientId` and `clientSecret`, and names one `scope`.

**Request**:
```json
{
  "grantType": "client_credentials",
  "clientId": "...",
  "clientSecret": "..."
}
```

**Response** (200 OK):
```json
{
  "accessToken": "eyJhbGciOiJIUzI1NiIs...",
  "tokenType": "Bearer",
  "expiresIn": 3600,
  "scope": "service.write.gc"
}
```

## 2. Client ↔ Meeting Controller

**Transport**: WebTransport (QUIC) for bidirectional signaling

### 2.1 Connection Establishment

1. Client obtains `meeting_controller_url` from Global Controller
2. Client establishes WebTransport connection with join token
3. Meeting Controller validates token and creates session

**Initial Handshake**:
```
Client → Meeting Controller: JoinRequest (protobuf)
Meeting Controller → Client: JoinResponse (protobuf)
```

### 2.2 Signaling Messages (Protocol Buffers)

#### JoinRequest
```protobuf
message JoinRequest {
  string meeting_id = 1;
  string join_token = 2;
  string participant_name = 3;
  ParticipantCapabilities capabilities = 4;
  string correlation_id = 5;              // ADR-0023 session recovery
  string binding_token = 6;               // ADR-0023 session recovery
  bytes identity_public_key = 7;          // raw Ed25519, 32 bytes (ADR-0036 §4)
  reserved 8;                             // was: publish_kinds (2026-10-25)
  reserved "publish_kinds";
  ReceiveCapability receive_capability = 9; // story 3: initial declaration; absent = zero slots
  repeated PublishedKind published_kinds = 10; // fixed publish set + initial client mute; empty = publishes nothing
}

message PublishedKind {                   // CONVENTIONS §6: at most one entry per kind
  MediaKind media_kind = 1;
  bool client_muted = 2;
}

message ParticipantCapabilities {
  reserved 1 to 4;                        // was: video_codecs, audio_codecs,
  reserved "video_codecs", "audio_codecs",  //      supports_simulcast,
           "supports_simulcast", "max_video_streams";
  repeated Codec supported_codecs = 5;
  repeated uint32 supported_header_versions = 6;
}

enum Codec {
  CODEC_UNSPECIFIED = 0;                  // never valid in a directive
  CODEC_OPUS = 1;
  CODEC_VP9 = 2;
  CODEC_AV1 = 3;
  CODEC_H264 = 4;
  CODEC_VP8 = 5;                          // story 3: the only video codec MC directs
}
```

**Story 3 join rules (R-2, R-22).** The publish set (`published_kinds`, keyed by
kind since 2026-10-25, each entry carrying the kind's initial client mute) is fixed for the membership
(a reconnect presenting a different set is refused and counted); UNSPECIFIED,
`VIDEO_SCREEN`, unknown and duplicate values are rejected and counted, never
ignored; a join that would neither publish nor receive — judged on the
declaration as sent, before truncation — is refused generically and counted. A
`supported_header_versions` list lacking 3 is refused at join. The initial
`receive_capability` is validated by the same parser as a post-join
redeclaration (a malformed one refuses the join); over-cap slots are truncated,
never refused. MC checks, in this order, after the JWT, meeting binding and
identity key and before admission: header version, `published_kinds`,
`receive_capability`, then neither-publish-nor-receive. Every refusal is
`ERROR_CODE_INVALID_REQUEST` with the one generic message "Invalid join request";
the cause is only on `mc_session_join_failures_total{error_type}`
(`header_version_unsupported`, `publish_kind_invalid`,
`receive_capability_invalid`, `publishes_and_receives_nothing`,
`reconnect_publish_set_mismatch`). The normative text
is on the fields in `signaling.proto`; this paragraph summarises it and the proto
wins on any disagreement.

`video_codecs`/`audio_codecs` collapse into one `supported_codecs` list: media
kind is a property of the codec's own identity, so encoding it a second time
positionally lets the two representations disagree (`audio_codecs: [VP9]` was
well-typed and meaningless). `supports_simulcast` goes because simulcast is out
of scope in ADR-0036, and `max_video_streams` because `ReceiveCapability`'s
explicit slot list supersedes it — a scalar maximum and a per-slot list are two
representations of one constraint, and the list is strictly more expressive.

#### JoinResponse
```protobuf
message JoinResponse {
  string participant_id = 1;
  reserved 2, 5;                                // was: user_id, encryption_keys
  reserved "user_id", "encryption_keys";
  repeated Participant existing_participants = 3;
  reserved 4;                                   // was: media_servers (deleted by story 4 P3)
  reserved "media_servers";
  string correlation_id = 6;                    // ADR-0023 session recovery
  string binding_token = 7;                     // ADR-0023 session recovery
  optional uint32 sender_id = 8;                // 16-bit semantics; 1..=65535
  bytes meeting_kek = 9;                        // AES-256, exactly 32 bytes
  uint32 kek_generation = 10;                   // u16 semantics
  uint32 kek_rotation_debounce_seconds = 11;    // W (story 2); 0/absent = older MC
  reserved 12;                                  // was: max_receive_slots (deleted by MC-B)
  reserved "max_receive_slots";
  reserved 13, 14;                              // was: max_audio/video_receive_slots (2026-10-25)
  reserved "max_audio_receive_slots", "max_video_receive_slots";
  repeated ReceiveSlotCap receive_slot_caps = 15; // per-kind cap, informational; one per known kind; 0 = off
  MediaHandlerSet media_handler_set = 16;       // ADR-0039 §4: THE handler list (addresses only here)
}

message ReceiveSlotCap {
  MediaKind media_kind = 1;
  uint32 max_slots = 2;
}

message Participant {
  string participant_id = 1;
  string name = 2;
  repeated MediaStream streams = 3;
  uint64 joined_at = 4;
  optional uint32 sender_id = 5;
  bytes identity_public_key = 6;                // raw Ed25519, 32 bytes
  reserved 7, 8;                                // was: audio/video_client_muted (2026-10-25)
  reserved "audio_client_muted", "video_client_muted";
  repeated MediaKindState media_states = 9;     // exactly one per known kind (CONVENTIONS §6)
}

message MediaKindState {
  MediaKind media_kind = 1;
  ClientMediaState client_state = 2;            // UNSPECIFIED is malformed
  bool server_muted = 3;
  string server_muted_by = 4;                   // empty iff not server-muted
}

enum ClientMediaState {
  CLIENT_MEDIA_STATE_UNSPECIFIED = 0;
  CLIENT_MEDIA_STATE_NOT_PUBLISHED = 1;
  CLIENT_MEDIA_STATE_LIVE = 2;
  CLIENT_MEDIA_STATE_CLIENT_MUTED = 3;
}

message MediaHandlerSet {                       // full snapshot, replace semantics
  uint64 handler_set_version = 1;
  repeated MediaServerInfo handlers = 2;
}

message MediaServerInfo {
  string media_handler_url = 1;
  reserved 2;                                   // was: connection_token
  reserved "connection_token";
  uint32 handler_ref = 3;                       // per-incarnation ref; 0 never a member
  string media_dial_token = 4;                  // CREDENTIAL (ADR-0039 §5); never logged
}
```

**`max_receive_slots` (story 2 task 13; R-1, R-23; superseded — history).** MC's cap on the TOTAL slot
count of one `ReceiveCapability` (`MC_MAX_RECEIVE_SLOTS`), advertised so the
client can show it and refuse an over-cap declaration before sending. The
`JoinResponse.max_receive_slots` comment in `signaling.proto` is normative: MC
stays the enforcer (whole-declaration rejection, never a clamp), MC always sets
it so absent means an older MC and "cap unknown", a present 0 is a contract
violation the client surfaces loudly, and the value is per session.

> **Superseded 2026-10-13 (story 3, R-1).** The single total cap and its
> whole-declaration rejection are replaced by **per-kind** caps,
> `max_audio_receive_slots` / `max_video_receive_slots`, which are
> informational: MC **truncates** each kind to its cap and reports every excess
> slot `SLOT_STATE_UNAVAILABLE`, never failing the join. Since MC-A, MC always
> sets tags 13 and 14 (from `MC_MAX_AUDIO_RECEIVE_SLOTS` /
> `MC_MAX_VIDEO_RECEIVE_SLOTS`, read once at startup) and **no longer writes**
> `max_receive_slots` (absent on the wire). MC-B (2026-10-23) deleted it and
> reserved tag 12 and the name. `MC_MAX_RECEIVE_SLOTS` is no longer read.
> The normative rules are on the two per-kind fields in `signaling.proto`.
>
> **Superseded 2026-10-25 (CONVENTIONS §6).** Tags 13/14 are reserved; the
> per-kind caps ride `receive_slot_caps` (tag 15), one `ReceiveSlotCap` per
> known kind (`VIDEO_SCREEN` at 0). Same values, same truncation semantics; the
> normative rules are on `receive_slot_caps` in `signaling.proto`.

**`sender_id` (ADR-0036 §2).** The joiner's per-meeting numeric sender id, and the
first half of the attribution chain. A `uint32` on the wire carrying 16-bit
semantics, because the 64-bit SFrame key id allots 16 bits to the sender
(`sender_id(16) | stream(8) | generation(40)`).

> The `JoinResponse.sender_id` comment in `proto/dark_tower/signaling/v1/signaling.proto`
> is normative; the bullets below summarise it. On any disagreement — especially
> the `NonZeroU16` enforcement clause, which is an unimplemented instruction to
> story task 10 — the proto wins.

- **Valid range 1..=65535. Zero is never valid**, and there is no zero sentinel:
  absence is field presence, not a magic value. Absent means MC has not assigned
  one.
- MC is allocator **and** enforcement point, using `NonZeroU16` — not a bare
  `u16::try_from`, which accepts the reserved-invalid zero. Fail closed on
  violation: refuse the join or the assignment, never truncate or wrap. An
  out-of-range value does not fail loudly on its own — it truncates into the key
  id and surfaces as a signature failure against the *wrong* participant's key.
- Consumers MUST NOT coerce absence to 0. Two senders sharing zero collide on the
  key id, hence on the derived AEAD wrap nonce under one KEK — AES-GCM
  authentication-key recovery, not merely a confidentiality loss.
- Per-meeting and MC-allocated. **Not** a durable user identity: the field it
  replaces (`user_id`, a hardcoded-zero `uint64`) would have made participants
  linkable across meetings.

**`meeting_kek` / `kek_generation` (ADR-0036 §4).** Every participant MC admits
receives the meeting key-encryption key; there is no other condition and no group
protocol. Senders wrap per-stream transmit keys under it and carry the wrapped key
in their own frames, so a joiner needs no round trip and no existing member is
touched. Empty KEK means not-yet-provisioned; consumers fail closed and never wrap
or unwrap under a key of any length other than 32.

The accurate claim, in ADR-0036 §4's own words: **media is encrypted between
clients; MH, transport and storage cannot read it; MC can.** This is accepted
operator custody, recorded as the user's risk decision. It must never be described
as end-to-end against the operator or as zero-trust; telemetry carries
`key_custody=operator` in place of any end-to-end boolean — the label's definition,
its permitted values, and which telemetry surfaces must carry it are specified in
`docs/observability/label-taxonomy.md` §Key custody, which is canonical for those
mechanics; the accuracy claim and the prohibition above are stated here as contract.
No key material crosses the MC→MH contract, and none rides on the roster.

**`identity_public_key` (ADR-0036 §3, §4).** The participant's raw Ed25519 signing
public key — 32 bytes, not PEM/JWK/base64/SPKI — sent on `JoinRequest` and
republished on the roster. **This story performs no attestation check**: MC does
not verify it against the meeting token's `cnf` thumbprint, so it is trust on
first use. A verified frame signature therefore proves only that every frame came
from the same keyholder, never *who* that keyholder is, and for a guest never more
than a pseudonym. The client-validated AC attestation closes this in the
attestation story (ADR-0036 addendum); when it lands, the attestation wins over
the roster on disagreement.

Keys are scoped to one meeting, never reused across meetings — a reused key makes
a participant linkable by public key regardless of display name.

#### ParticipantJoined (Server → Client)
```protobuf
message ParticipantJoined {
  Participant participant = 1;
}
```

#### ParticipantLeft (Server → Client)
```protobuf
message ParticipantLeft {
  string participant_id = 1;
  LeaveReason reason = 2;
}

enum LeaveReason {
  LEAVE_REASON_UNSPECIFIED = 0;
  reserved 1 to 4;                    // was: VOLUNTARY..TIMEOUT at 0..4
  LEAVE_REASON_VOLUNTARY = 5;
  LEAVE_REASON_KICKED = 6;
  LEAVE_REASON_CONNECTION_LOST = 7;
  LEAVE_REASON_MEETING_ENDED = 8;
  LEAVE_REASON_TIMEOUT = 9;
}
```

#### PublishStream (Client → Server)
```protobuf
message PublishStream {
  string stream_id = 1;
  reserved 2, 3;                      // was: stream_type, metadata
  MediaKind media_kind = 4;
  EncodingParameters encoding = 5;
}

message MediaStream {
  string stream_id = 1;
  reserved 2, 3;
  MediaKind media_kind = 4;
  EncodingParameters encoding = 5;
}

// Collapses the former duplicate StreamType and MediaType enums.
enum MediaKind {
  MEDIA_KIND_UNSPECIFIED = 0;
  MEDIA_KIND_AUDIO = 1;
  MEDIA_KIND_VIDEO_CAMERA = 2;
  MEDIA_KIND_VIDEO_SCREEN = 3;
}

// The single encoding vocabulary. Replaces StreamMetadata / VideoMetadata /
// SimulcastLayer; simulcast is out of scope in ADR-0036.
message EncodingParameters {
  Codec codec = 1;
  uint32 max_bitrate_bps = 2;
  uint32 width = 3;
  uint32 height = 4;
  uint32 frame_rate = 5;
  optional uint32 min_keyframe_interval_ms = 6; // story 3: video only, required on video
}
```

#### StreamPublished (Server → Client)
```protobuf
message StreamPublished {
  string participant_id = 1;
  MediaStream stream = 2;
}
```

#### ReceiveCapability (Client → Server)

**Capability, not layout.** The client declares what it can **decode and render**
— a list of slots, each with a media kind and an optional pin — and MC composes
the experience. It does not specify who appears where. The predecessor
(`SubscribeToLayout` / `UpdateLayout` / `UnsubscribeLayout` / `LayoutConfig` /
`LayoutType`) had the client specifying grid geometry, which inverts that;
geometry was never the server's business. This is also a security property:
resource-amplification-by-request becomes structurally impossible rather than
rate-limited.

```protobuf
message ReceiveCapability {
  repeated ReceiveSlot slots = 1;     // capped per kind; over-cap slots truncate to UNAVAILABLE (story 3)
}

message ReceiveSlot {
  uint32 slot_id = 1;                 // subscriber-chosen, 16-bit semantics
  MediaKind media_kind = 2;
  optional uint32 pinned_sender_id = 3;
}
```

**Every constraint is an upper bound**, so any subset is a valid fulfilment and an
unsatisfiable request cannot be expressed. **Pins are a per-slot optional
parameter, never a parallel list** — which makes "seven pins into six slots"
unrepresentable rather than merely invalid.

`slot_id` is **subscriber-chosen and scoped to one subscriber's connection, not
globally unique**: a media handler's routing table must be keyed on
`(subscriber, slot_id)`. It must be unique within one declaration — MC rejects
duplicates rather than last-write-wins — and MC validates the 16-bit range and the
slot cap, rejecting the whole declaration on violation (not a `debug_assert!`,
which release profiles compile out; not clamp-or-truncate). It is the same value
space as the frame's relay-region stream id, which is what lets a receiver
validate an arriving `stream_id` against its own declared slots.

> **Superseded in part 2026-10-13 (story 3).** The slot **cap** no longer
> rejects: an over-cap declaration is truncated per kind to `UNAVAILABLE` slots
> (range and duplicate violations still reject). And the relay `stream_id` equals
> the slot id on the **downlink** only — relay ids are hop-local, and on the
> uplink the field carries the publisher's `SendStream.stream_number`
> (ADR-0036 §2 *Header v3*).

#### StreamAssignments (Server → Client)

```protobuf
message StreamAssignments {
  repeated StreamAssignment assignments = 1;
}

message StreamAssignment {
  reserved 1, 2, 3, 4, 5;                  // pre-ADR-0036 layout-form fields
  uint32 slot_id = 6;
  optional uint32 sender_id = 7;           // absent on a video ACTIVE slot (story 3)
  MediaKind media_kind = 8;
  reserved 9;                              // was: media_handler_url (deleted by story 4 P3)
  reserved "media_handler_url";
  SlotState slot_state = 10;
  optional uint64 switch_command_id = 11;  // iff slot_state == SWITCH_PENDING
  uint32 handler_ref = 12;                 // the edge's handler, a ref into the set; 0 = no edge
}
```

> **Corrected 2026-10-13.** The block above previously showed tags 1–6; the
> proto has used fresh tags 6–11 (with 1–5 reserved) since the ADR-0036 reshape.
> `signaling.proto` is authoritative.

**Attribution chain**: an arriving frame's key id yields `sender_id`, `sender_id`
yields the roster entry, and the roster entry's `identity_public_key` verifies the
frame's Ed25519 signature. Attribution comes from **the signature verifying**,
never from this assignment or the roster mapping itself — a compromised MC can
mis-map either.

**Slot state is explicit on the wire, because absence of frames is not a signal.**
*Withheld by congestion*, *fewer sources than slots* and *source unreachable* are
indistinguishable to a client — all present as no media — and render completely
differently.

The enum's values and their per-state rules — including which states name a
sender — are specified once, at `SlotState` and `StreamAssignment.sender_id` in
`proto/dark_tower/signaling/v1/signaling.proto`, with the design table in
ADR-0036 §6 (2026-10-13 amendment). They are deliberately not re-listed here.

> **Superseded 2026-10-13 (story 3, R-4/R-5).** This section previously listed
> the seven story-1 states as a code block. Slot state is now a **flat** enum:
> `AVATAR_NO_VIDEO`, `UNAVAILABLE`, `AVATAR_CLIENT_MUTED` and
> `AVATAR_SERVER_MUTED` are added, `SOURCE_MUTED` is superseded (deleted by MC-B
> on 2026-10-23; number 2 and the name reserved),
> `ZERO_REQUESTED` is reserved, and a live video slot names no sender. The listing
> was replaced by the pointer above so the contract has one home.

Switch completion is reported **by command identifier, never by state
description**: if MC switches a slot to B, reverts to A, then switches to B again,
a report reading "A→B complete" is ambiguous across the first and third commands.

#### SendDirective (Server → Client)

**MC directs both where a client sends and what it produces** (ADR-0036 §5).

```protobuf
message SendDirective {
  repeated SendStream streams = 1;
  uint32 header_version = 2;          // meeting-wide frame header version (§2)
}

message SendStream {
  uint32 stream_number = 1;           // 8-bit semantics (key id's stream field)
  MediaKind media_kind = 2;
  EncodingParameters encoding = 3;
  repeated SendTarget targets = 4;    // empty target set = send nothing
}

message SendTarget {
  reserved 1;                         // was: media_handler_url (deleted by story 4 P3)
  reserved "media_handler_url";
  TransportMode transport_mode = 2;   // NOT priority group — see below
  uint32 handler_ref = 3;             // a ref into the client's current MediaHandlerSet
}

enum TransportMode {
  TRANSPORT_MODE_UNSPECIFIED = 0;     // fail-closed: MC MUST assign
  TRANSPORT_MODE_DATAGRAM = 1;
  TRANSPORT_MODE_STREAM_PER_GROUP = 2;
}
```

**Different encodings are different streams**, not one stream with divergent
per-target encodings. That is what keeps the encrypt-once invariant true by
construction: different encodings mean different plaintext, so there is no single
ciphertext to fan out, and modelling it otherwise would force either
per-destination encryption (nonce reuse) or two counters per frame.

**The directive carries transport mode and NOT priority group.** Priority group is
an MC→MH egress property on the internal registration contract (ADR-0036 §7), and
those groups *bound* how far a self-declared salience signal can promote a
participant. A client able to name its own priority group could promote itself past
that bound — turning "hold the meeting's audio floor" into a one-line client patch.

**`header_version` is meeting-wide and MC-directed**, because it sits in the signed
publisher region: a relay cannot translate between header versions without breaking
verification.

> **Superseded 2026-10-13 (story 3, R-22).** This paragraph previously required a
> server-side allowlist and a minimum version floor, and recorded that no task owned
> their enforcement. Header v3 is the **only** version: there is no allowlist and no
> floor. A join whose `supported_header_versions` lacks 3 is refused at join,
> generically and counted (owner MC-A), and MC sets `header_version` by derivation
> from `PROTOCOL_VERSION`. Normative text: `ParticipantCapabilities.supported_header_versions`
> and `SendDirective.header_version` in `signaling.proto`.

**Story 3 directive rules (R-8, R-16, R-17).** MC directs a kind only while it is
watched and not server-muted; a withdrawn or never-watched stream stays listed
with an **empty** target set, and a kind not published is never listed. Video is
`stream_number` 1 (`MEDIA_KIND_VIDEO_CAMERA`, `CODEC_VP8`,
`TRANSPORT_MODE_STREAM_PER_GROUP`), audio stays 0, and `stream_number` is also the
uplink relay id. Normative text: `SendStream` and `SendDirective` in `signaling.proto`.

#### MeetingKekUpdate (Server → Client)

```protobuf
message MeetingKekUpdate {
  bytes meeting_kek = 1;              // AES-256, exactly 32 bytes
  uint32 kek_generation = 2;          // u16 semantics
  uint32 kek_rotation_debounce_seconds = 3; // W; rules at JoinResponse field 11
}
```

Pushed to every member when MC rotates the KEK (debounced on participant
departure). Defined additively and unused as of this contract revision. Receivers
retain the previous KEK for a bounded window so frames in flight, and frames from
senders that have not yet re-wrapped, still open.

#### ServerMuteRequest (Client → Server)

Renamed from `HostMuteRequest`; same message, same tag, no behaviour change.
ADR-0036 §5 avoids *host mute* as a term because it presumes a role model this
system has not defined. Two distinct things are called muting and the enforcement
point follows from who decided:

| | Decided by | Enforced at | Protects |
|---|---|---|---|
| **Client mute** (`MuteRequest`) | the participant, about themselves | the client, at capture | the user, from the server |
| **Server mute** (`ServerMuteRequest`) | meeting policy, about someone else | MH, at ingress | the meeting, from a patched client |

Under client mute **no media leaves the device**, enforced client-side and never
dependent on the server honouring it. MC keeps the send directive active while a
client reports itself muted, which is what makes unmute instantaneous and keeps
*"MC has not asked you to send"* distinguishable from *"you have muted yourself"*.

> **Superseded 2026-10-13 (story 3, R-15–R-18).** Mute is now **four independent
> controls** (client/server × audio/video). The per-kind fields of `MuteRequest`
> and `ServerMuteRequest` are `optional bool`: absent means that kind is
> unchanged, and both absent is rejected and counted. Server mute **withdraws**
> that kind's directive (capture stops) with MH's ingress drop as the backstop;
> "MC keeps the send directive active" above now holds only for client mute, and
> only as a MAY. A server unmute can resume a participant's camera or mic unless
> they are client-muted, with a non-suppressible notice. Normative text: the mute
> section of `signaling.proto` and ADR-0036 §5 (2026-10-13 amendment).
>
> **Implemented 2026-10-23 (MC-B; ADR-0036 §5 amendment 2026-10-23).** "MAY" is now
> "never": the send directive never depends on client mute. A request names only
> the kinds it changes (the SDK sends exactly one); a request naming no kind is
> refused with the generic message and counted
> (`mc_media_mute_requests_rejected_total`). Client mute is a `PAUSED` source at MH
> (never an ingress drop); server mute is the directive withdrawal plus
> `DROP_AT_INGRESS`.
>
> **Superseded 2026-10-25 (ADR-0036 §5 amendment 2026-10-25; CONVENTIONS §6).**
> Every per-kind fact is a repeated entry keyed by `MediaKind`, not a field pair:
> `MuteRequest.changes` / `ServerMuteRequest.changes` (`MuteChange{media_kind,
> muted}`), `UnmuteRequest.media_kinds`, and the snapshots
> `Participant.media_states` / `ParticipantMuteUpdate.media_states`
> (`MediaKindState`, exactly one entry per known kind). A request list that is
> empty, names a duplicate, `MEDIA_KIND_UNSPECIFIED`/an unknown number, or a kind
> the subject does not publish (`VIDEO_SCREEN` always) is refused whole and
> counted on `mc_media_mute_requests_rejected_total{surface, reason}`; a host's
> `not_published` server mute replies byte-identically to an unknown target.
> `UnmuteResponse` is deleted (tag 10 reserved on both envelopes) and the
> post-join server-mute replay is retired: the roster snapshot carries it. There
> is no compatibility tolerance — MC and client deploy and revert together.


#### LeaveRequest (Client → Server)

```protobuf
message LeaveRequest {}  // ClientMessage.leave_request = 13
```

The participant's deliberate leave: MC removes the sender at once (no reconnect
grace) and closes the session. The rules live once, at `LeaveRequest` in
`proto/dark_tower/signaling/v1/signaling.proto`.

#### StreamQualityUpdate (Bidirectional)
```protobuf
message StreamQualityUpdate {
  string stream_id = 1;
  uint32 available_bitrate = 2;
  float packet_loss = 3;
  uint32 rtt_ms = 4;
}
```

## 3. Client ↔ Media Handler

**Transport**: WebTransport (QUIC) for media streams using proprietary protocol

### 3.1 Connection Establishment

1. Client receives the `MediaHandlerSet` from the Meeting Controller (each
   entry's `media_handler_url`, `handler_ref` and `media_dial_token`; every
   other message names a handler by `handler_ref`)
2. Client establishes a WebTransport connection to the Media Handler and
   authenticates with the MC-minted **`media_dial` token** for that handler
   (`MhConnectRequest.media_dial_token`, ADR-0039 §5, the only connect
   credential) — verified against the meeting's registered public key by
   `crates/mh-service/src/webtransport/close.rs:admit`
3. Client opens streams for each media stream

**The client↔MH bidirectional control stream.** The client opens one bidi stream
and sends `MhClientMessage{connect_request: MhConnectRequest}` as its first
length-framed message (4-byte big-endian length prefix, then the protobuf bytes,
bounded by MH's maximum message size). From story 3 the same stream carries, after
the connect message:

- **client → MH**: `MhClientMessage{recovery_request: RecoveryRequest}` — a
  receiver asking its handler to restore decodability on one of its slots;
- **MH → client**, on the stream's send half: `MhServerMessage{keyframe_request:
  KeyframeRequest}` — MH asking a publisher for a keyframe on one stream.

Same framing and size bound in both directions; MH sets no trace context. The
rules for both messages (counter-based coalescing, the publisher's bounds, MH's
remap and aggregation) are normative on the messages in `signaling.proto` and in
ADR-0036 §1 (2026-10-13 amendment).

> **Superseded 2026-09-01.** This step previously read "receives `media_handler_url`
> and `connection_token`". There is no `connection_token`: the client authenticates
> to the Media Handler with the meeting JWT, not a second credential. The
> client-facing half of that field was removed from `signaling.proto`'s
> `MediaServerInfo` on 2026-04-13 (`reserved 2; reserved "connection_token";`), and
> the server-side half — `internal.proto`'s `RegisterResponse.connection_token` —
> was deleted with the ADR-0036 internal-contract reshape. Corrected in place rather
> than silently edited, because a reader who trusted the old text would have built
> the credential.

### 3.2 Media Protocol

**Frame Format** (Binary): **see ADR-0036 §2 *Header v3*, the normative layout.**

> **Superseded.** The 42-byte layout below is the pre-ADR-0036 (ADR-0028 §4)
> header and has not described the wire since the ADR-0036 frame header v2; it is
> kept only so the change is visible. Do not implement from it. The frame format
> has exactly one specification, ADR-0036 §2, and one cross-language vectors file.

```
┌─────────────────────────────────────────────────────────┐
│ Version (1 byte)                                        │
├─────────────────────────────────────────────────────────┤
│ Frame Type (1 byte)                                     │
│ 0x00 = Audio, 0x01 = Video Key, 0x02 = Video Delta     │
├─────────────────────────────────────────────────────────┤
│ User ID (8 bytes - participant identifier)             │
├─────────────────────────────────────────────────────────┤
│ Stream ID (4 bytes - subscriber-chosen identifier)     │
├─────────────────────────────────────────────────────────┤
│ Timestamp (8 bytes - microseconds since epoch)         │
├─────────────────────────────────────────────────────────┤
│ Sequence Number (8 bytes)                              │
├─────────────────────────────────────────────────────────┤
│ Payload Length (4 bytes)                               │
├─────────────────────────────────────────────────────────┤
│ Flags (2 bytes)                                        │
│ Bit 0: End of frame                                    │
│ Bit 1: Discardable                                     │
│ Bits 2-15: Reserved                                    │
├─────────────────────────────────────────────────────────┤
│ Reserved (6 bytes)                                     │
├─────────────────────────────────────────────────────────┤
│ Payload (variable length - encrypted with SFrame)      │
└─────────────────────────────────────────────────────────┘

Total header size: 42 bytes
```

**Note** (superseded with the layout above): User ID (8 bytes) identifies the participant, Stream ID (4 bytes) is chosen by the subscriber for local routing.

### 3.3 Flow Control

- Each QUIC stream has independent flow control
- Media Handler sends STREAM_QUALITY_UPDATE messages via Meeting Controller
- Client adjusts encoding parameters based on feedback

## 4. Meeting Controller ↔ Media Handler

**Transport**: Internal gRPC or WebTransport

### 4.1 Register Meeting — the MC→MH control plane

**Forwarding policy gains fields, not sibling RPCs.** ADR-0036 §8 makes meeting
registration the control plane: anything that changes what the Media Handler
forwards is a *field* on the full registration snapshot. Meeting lifecycle
teardown is a distinct concern with its own RPC, `EndMeeting` (§4.2). Until story
2 this section said `MediaHandlerService` had "exactly one RPC, by design"; that
invariant is narrowed to forwarding policy, not dropped. Authoritative shape,
with the normative rules on every field:
`proto/dark_tower/internal/v1/internal.proto`.

The request carries the meeting identity, MC's callback endpoint, the complete
forwarding policy as a repeated self-contained `EgressStream` (subscriber slot +
candidate sources + priority group + supersede-on-independent-frame + transport
mode), meeting-level `SelectionRules`, a `policy_generation` derived from MC's
assignment-output change, and the meeting-level `server_muted_sources` set
(story 2). Server mute is sender-scoped because the Media Handler can neither
read nor authenticate a publisher's stream number, and it is bounded per meeting.
The response carries `accepted` (received-and-parsed
only — **not** evidence of application), the **applied** generation, `handler_id`,
and the echoed `transport_mode`. (`process_start_epoch_ms` was deleted by story 4
MH-2: ADR-0039 §1 drops restart detection; tag and name reserved.)

> **Superseded in part 2026-10-13 (story 3, R-16/R-17/R-20).** The request gains
> `source_streams`: every source stream MH may receive, as (sender, stream,
> transport, disposition FORWARD / PAUSED / DROP_AT_INGRESS). MH attributes each
> ingress frame by (connection-bound sender, uplink relay id) against it, and
> per-kind server mute holds in slot terms. The response echoes
> `applied_source_streams` per stream. `EgressStream.transport_mode`,
> `server_muted_sources` and the single `transport_mode` echo are superseded and
> deleted by MC-B; "server mute is sender-scoped because the Media Handler can
> neither read nor authenticate a publisher's stream number" above is superseded
> by the slot-terms property, now stated at `SourceStream` in `internal.proto`.
>
> **Deleted 2026-10-23 (MC-B).** `EgressStream.transport_mode` (tag 6),
> `RegisterMeetingRequest.server_muted_sources` (tag 7) with the `MutedSource`
> message, and `RegisterMeetingResponse.transport_mode` (tag 5) are gone, each
> reserved by tag and name. Server mute and client mute reach MH ONLY as a
> `SourceStream` disposition; a registration with egress streams and an empty
> `source_streams` is rejected as `rejected_transport_inconsistent` (every
> candidate is undeclared) — there is no fallback reading.

> **Superseded 2026-09-01 — three RPCs retired.** This section previously
> specified `RegisterParticipant`/`RegisterParticipantResponse{connection_token}`
> (former §4.1), `RouteMediaCommand` + `RoutingOptions{transcode, target_codec,
> target_bitrate, mix_audio}` (former §4.2), and `MediaTelemetry{..., jitter_ms}`
> (former §4.3). Today's §4.2 is the story-2 `EndMeeting` RPC, which is unrelated.
> All three are deleted from `internal.proto`, and the text is replaced rather
> than dropped so a reader who relied on it learns why:
>
> - **Route Media** described a transcoding/mixing relay. It cannot exist: the
>   Media Handler holds no keys (ADR-0036 §4) and is type-blind (§7), so it
>   cannot decode media to transcode or mix it.
> - **Register Participant** issued a second client credential parallel to the
>   meeting JWT that actually authenticates. See the §3.1 note above.
> - **Telemetry** carried per-participant and per-stream identity with byte
>   counts and timestamps — the per-stream time-ordered size sequence ADR-0036
>   §11 names as *the voice-activity trace* — and §11 replaces it with Media
>   Handler self-monitoring histograms. Its `jitter_ms` measured an ADR-0011
>   objective the ADR-0036 amendment table strikes as unmeasurable, because the
>   handler forwards and does not buffer.

### 4.2 End Meeting — handler resource release (story 2)

`EndMeeting(EndMeetingRequest{meeting_id, mc_id}) → EndMeetingResponse{acknowledged}`
releases a meeting's routing state and egress-edge budget on one handler when the
meeting ends. The call carries no generation and no reason. It is **not**
`NotifyMeetingEnded`, which is MC→GC fleet bookkeeping.

- An unknown or already-released meeting is an idempotent no-op that returns
  `acknowledged: true`. That includes a handler that never received a
  registration, since MC calls every handler in its assigned set.
- A matching `mc_id` releases the meeting and forgets its applied generation, so
  a later re-registration under the same id is a fresh install. Promoted
  connections are closed. Pending connections are left to the registration
  timeout.
- A **mismatched** `mc_id` returns gRPC `FAILED_PRECONDITION`. It never returns
  `acknowledged: false` and never acts as an idempotent accept, and it must not
  be retried. `mc_id` is self-asserted and **is not an authorization control**,
  which is why the status is not `PERMISSION_DENIED`. Channel authenticity comes
  from the unchanged two-layer `MhAuthLayer` gate: scope `service.write.mh`
  plus caller `service_type`.
- Rollout: the Media Handler gains the RPC before any MC calls it. A
  one-version-older Media Handler answers `UNIMPLEMENTED`. That is expected: MC
  counts it and does not retry.

The normative text, including the late-registration fence (a RELEASED heartbeat
verdict, ADR-0039 §6), the `cause` rules, the accepted
meeting-existence oracle and the operator-visible symptom, is on
`EndMeetingRequest` in `internal.proto`.

### 4.3 Get Meeting Registration — read-only registration query

`GetMeetingRegistration(GetMeetingRegistrationRequest{meeting_id}) → GetMeetingRegistrationResponse{registered}`
answers whether this handler currently holds a registration for the meeting.

- It is a **read**. It has no side effect on the registration: nothing is
  created, rebound, refreshed or released, the owner-silence clock is not reset,
  and no teardown outcome is counted. It is counted only as a received request
  (`mh_grpc_requests_total{method="get_meeting_registration"}`).
- "Not registered" is a normal answer (`registered: false`), not an error. That
  covers a meeting the handler never held and one it has released.
- A handler that cannot answer (its session state is unavailable or slow) returns
  `UNAVAILABLE`, never `false`. A malformed `meeting_id` is `INVALID_ARGUMENT`.
- The request carries no `mc_id` and the response does not disclose the owner.
- Authorization is the same unchanged two-layer `MhAuthLayer` gate as §4.1 and
  §4.2 (scope `service.write.mh` plus caller `service_type`), inherited through
  the service's path prefix.
- It carries no forwarding policy, so "forwarding policy gains fields, not
  sibling RPCs" (§4.1) is unaffected. MC does not call it today; its caller is
  the Layer 7 env-test suite's per-meeting "is it still held" probe
  (`crates/env-tests/src/fixtures/mh_grpc.rs`), which previously had to send a
  wrong-owner `EndMeeting` and leave a refusal on MH's teardown counter and log.

The normative text is on `GetMeetingRegistrationRequest` in `internal.proto`.

## 5. Global Controller ↔ Meeting Controller

**Transport**: Internal gRPC

### 5.1 Register Meeting Controller

**Request**:
```protobuf
message RegisterMeetingController {
  string controller_id = 1;
  string region = 2;
  string endpoint = 3;
  ControllerCapacity capacity = 4;
}

message ControllerCapacity {
  uint32 max_meetings = 1;
  uint32 current_meetings = 2;
  uint32 max_participants = 3;
  uint32 current_participants = 4;
}
```

### 5.2 Heartbeat

**Request**:
```protobuf
message Heartbeat {
  string controller_id = 1;
  ControllerCapacity capacity = 2;
  HealthStatus health = 3;
}

enum HealthStatus {
  HEALTHY = 0;
  DEGRADED = 1;
  UNHEALTHY = 2;
}
```

### 5.3 Meeting Assignment

**Request** (Global → Meeting Controller), `MeetingControllerService.AssignMeetingWithMh`:
```protobuf
message AssignMeetingWithMhRequest {
  string meeting_id = 1;
  repeated MhAssignment mh_assignments = 2;
  string requesting_gc_id = 3;
  string assignment_id = 4;  // GC-minted per attempt; names one incarnation
}
```

**End** (Meeting → Global Controller), `GlobalControllerService.NotifyMeetingEnded`:
`NotifyMeetingEndedRequest{meeting_id, region, controller_id, assignment_id}` →
`NotifyMeetingEndedResponse{outcome: ENDED | NOT_CURRENT}`.

The fence rules (who mints `assignment_id`, the invariant, what GC ends, MC's
retry rule, why `controller_id` is not authorization) live once, in
`proto/dark_tower/internal/v1/internal.proto` at those messages.

## 6. Service ↔ Global Controller (HTTP)

### 6.1 Selectable Media Handlers

**Endpoint**: `GET /api/v1/media-handlers/selectable`

**Auth**: service token with scope `service.write.gc` (401 without a valid token, 403 without the scope).

Every media handler that placement could hand to a meeting in this GC's region at the moment of the
request: healthy, below its stream ceiling, and heard from within the staleness bound. It evaluates
the placement predicate itself against the shared registry, so any replica's answer is authoritative.
Placement draws from the least-loaded few of this list; a handler absent from it cannot be placed on.

**Response** (200 OK), least loaded first:
```json
{
  "handlers": [
    {
      "handlerId": "mh-0-7f3a",
      "webtransportEndpoint": "https://mh-0.example.com:443"
    }
  ]
}
```

The handler's internal gRPC address is deliberately not returned.

## Error Handling

All APIs use standard error responses:

### HTTP/3 Errors

```json
{
  "error": {
    "code": "MEETING_NOT_FOUND",
    "message": "Meeting 550e8400-e29b-41d4-a716-446655440000 does not exist",
    "details": {}
  }
}
```

Common error codes:
- `INVALID_REQUEST` - Malformed request
- `UNAUTHORIZED` - Authentication failed
- `FORBIDDEN` - Authorization failed
- `NOT_FOUND` - Resource not found
- `CONFLICT` - Resource conflict
- `RATE_LIMITED` - Too many requests
- `INTERNAL_ERROR` - Server error

#### Meeting-creation refusal codes (`POST /api/v1/meetings`)

Creation can be refused for three unrelated reasons. Each has its own code, so a
client (or an automated runner) can tell a busy organization from a broken one
without parsing the human-readable `message`:

| Code | Status | Meaning | Caller action |
|------|--------|---------|---------------|
| `ORGANIZATION_MEETING_LIMIT_EXCEEDED` | 403 | The organization is at its concurrent-meeting cap | Retry once a meeting ends; a routine capacity refusal |
| `ORGANIZATION_INACTIVE` | 403 | The organization exists but is deactivated | Do not retry; contact an administrator |
| `ORGANIZATION_NOT_PROVISIONED` | 500 | A valid token names an organization with no record | Do not retry; server-side state fault, operator action required |

`FORBIDDEN` on this endpoint now means role denial **only** — the caller lacks
one of `user`, `admin`, `org_admin`. Before this split it also carried cap
exhaustion.

Note that `INTERNAL_ERROR` remains in use on this endpoint for meeting-code
collision exhaustion and CSPRNG failure; `ORGANIZATION_NOT_PROVISIONED` is
deliberately distinct from it so the two cannot be confused.

`scheduled_start_time` must lie in `[now - GC_MEETING_UNSTARTED_EXPIRY_SECONDS,
now + GC_MEETING_MAX_SCHEDULE_AHEAD_SECONDS]` (reference 24 h back, 30 days ahead).
Outside that window, create returns `400 BAD_REQUEST` with a generic message that does
not echo the value. A meeting nobody joins is cancelled once that start time, or its
creation time if none was given, is older than the unstarted expiry.

#### Meeting lifecycle on join (`GET /api/v1/meetings/{code}`, `POST /api/v1/meetings/{code}/guest-token`)

The concurrent-meeting cap counts meetings that are `scheduled` or `active`
(ADR-0010 §3 meeting status lifecycle). How a join is handled depends on the
meeting's status and on who is joining:

| Meeting status | Same-org member (authenticated) | Guest or external-org user |
|---|---|---|
| `scheduled` / `active` | joins (the meeting becomes `active`) | joins, if the meeting allows guests / external users |
| `ended` | **re-admitted** as a new incarnation, counted against the cap again. At the cap: `403 ORGANIZATION_MEETING_LIMIT_EXCEEDED`; inactive org: `403 ORGANIZATION_INACTIVE` | `404 NOT_FOUND` ("Meeting not found or has ended") |
| `cancelled` (never joined in time) | `404 NOT_FOUND` | `404 NOT_FOUND` |

A meeting ends when MC reports its last participant gone, or when GC loses its MC for
longer than the orphan grace. Ending is not terminal for members. Cancellation is terminal.

#### Retryable lock contention (create and join)

`503 RETRY_LATER` means GC gave up waiting for a lock: creating a meeting and a member's
re-admission of an `ended` meeting serialise per organization. The message is generic. It
is never a capacity refusal, so retry with backoff.

### WebTransport/Protobuf Errors

```protobuf
message ErrorMessage {
  ErrorCode code = 1;
  string message = 2;
  map<string, string> details = 3;
}

enum ErrorCode {
  UNKNOWN = 0;
  INVALID_REQUEST = 1;
  UNAUTHORIZED = 2;
  FORBIDDEN = 3;
  NOT_FOUND = 4;
  CONFLICT = 5;
  INTERNAL_ERROR = 6;
  CAPACITY_EXCEEDED = 7;
  STREAM_ERROR = 8;
}
```

## Rate Limiting

All endpoints implement rate limiting:

- Global Controller: 100 req/min per client
- Meeting Controller: 1000 messages/min per participant
- Media Handler: Bandwidth-based limiting

Rate limit headers (HTTP/3):
```
X-RateLimit-Limit: 100
X-RateLimit-Remaining: 95
X-RateLimit-Reset: 1705411200
```

## Versioning

- HTTP APIs: `/api/v1/...` in URL path
- Protobuf: Version field in each message
- Media Protocol: Version byte in header

Breaking changes require new API version.

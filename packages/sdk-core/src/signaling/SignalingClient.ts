// File: packages/sdk-core/src/signaling/SignalingClient.ts
//
// R-16/R-17/R-18/R-19: the WebTransport signaling layer connecting the browser
// SDK to the Meeting Controller (MC). FIRST consumer of the generated protobuf-es
// types in sdk-core.
//
// Mechanism (one place): `join()` → connect (injected factory, default prod
// `connect`) → await `ready` → open the FIRST bidi stream → build a
// `ClientMessage{joinRequest}` (empty correlation/binding for first join) → inject
// W3C trace (R-19) → `toBinary` → `encodeFrame` (reused 4-byte BE framing) → write.
// A long-lived read loop then pulls chunks through the reused `FrameDecoder`
// (partial-read + oversize bounded), decodes each frame as a `ServerMessage`, and
// dispatches on `sm.message.case`.
//
// R-19 tracing: a SINGLE root span `dt_client.join` per `join()` call (via
// `getTracer()`); the JoinRequest is built + injected inside
// `context.with(trace.setSpan(active, span))` so the registered StackContextManager
// (installed by `configureTelemetry`) makes the span active at inject time. When
// telemetry is unconfigured `getTracer()` is `undefined` ⇒ no span and injection is
// a safe no-op. The span is ended exactly once on settle (success or terminal
// error); error settles `recordException` ONLY the SignalingError (never the
// token-bearing JoinRequest).
//
// DRY: the send path + read loop are kept as two cohesive, liftable private
// methods (`#sendClientMessage` / `#runReadLoop`) — task #14 (MhClientMessage /
// MediaTransport) lifts them on second use (extract-on-second-use, per dry review).
//
// R-23: the join token is held only as a local `join()` parameter and placed only
// into the `JoinRequest` proto on the send path. It is NEVER stored on the
// instance, logged, or placed on any error. Unknown ServerMessage variants log the
// `message.case` discriminant only — never the decoded payload.

import type { MhNonMemberSource } from '../media/setup/mediaMetrics.js';
import { create, fromBinary } from '@bufbuild/protobuf';
import { timestampFromDate } from '@bufbuild/protobuf/wkt';
import { context, SpanStatusCode, trace } from '@opentelemetry/api';
import type { Span } from '@opentelemetry/api';

import { FrameDecoder, FramingError } from '../framing/length-prefix.js';
import { encodeFramedMessage, writeFrame } from '../framing/sendFramed.js';
import { TypedEventEmitter } from '../events/TypedEventEmitter.js';
import { getTracer } from '../telemetry/telemetryConfig.js';
import { capMhUrl } from '../validation/limits.js';
import { connect as defaultConnect } from '../transport/BrowserWebTransport.js';
import { LEAVE_ACK_TIMEOUT_MS } from '../config/clientConfig.js';
import type {
  IWebTransport,
  WebTransportBidirectionalStream,
  WebTransportCloseInfo,
} from '../transport/IWebTransport.js';
import type { WebTransportConnectOptions } from '../transport/types.js';
import { SignalingError, SignalingErrorCode } from '../errors/SignalingError.js';
import {
  ClientMessageSchema,
  ConnectionState,
  ErrorCode,
  JoinRequestSchema,
  LeaveRequestSchema,
  MediaConnectionUpdateSchema,
  MhConnectionStatusSchema,
  ParticipantCapabilitiesSchema,
  ServerMessageSchema,
  MuteRequestSchema,
  ServerMuteRequestSchema,
  UnmuteRequestSchema,
  ReceiveCapabilitySchema,
  ReceiveSlotSchema,
} from '../proto/dark_tower/signaling/v1/signaling_pb.js';
import type {
  ClientMessage,
  ErrorMessage,
  Participant,
  ServerMessage,
} from '../proto/dark_tower/signaling/v1/signaling_pb.js';

import { closesConnection, mapErrorCode, staticMessageFor } from './errorCodeMap.js';
import { mapLeaveReason } from './events.js';
import { takeMeetingKek, type MeetingKekSink } from './kekIntake.js';
import { takeHandlerSet, type HandlerSetFault } from './handlerSetIntake.js';
import { FaultOnce } from '../media/lifecycle/faultOnce.js';
import {
  diffHandlerSet,
  handlerRef,
  type HandlerRef,
  type HandlerSetIntake,
  type HandlerSetView,
} from '../media/handlerSet.js';
import { MEDIA_KEK_SOURCES } from '../media/setup/mediaMetrics.js';
import { SUPPORTED_HEADER_VERSIONS } from '../media/frame/frameCodec.js';
import { RosterKeyFeed } from './rosterKeyFeed.js';
import { mediaKindToken, slotStateToken, wireMediaKind } from './slotStateMap.js';
import { singleKindMuteChanges } from './muteRequest.js';
import {
  boundRelayedId,
  CONTRACT_FAULT_REASONS,
  decodeMediaStates,
  decodeReceiveSlotCaps,
  decodeRelayedKinds,
  type ContractFaultReason,
} from './mediaKindStates.js';
import type { MediaKindToken } from '../media/mediaKind.js';
import type {
  ParticipantMediaStates,
  ParticipantMuteEvent,
  PublishKind,
  RosterParticipant,
  UnmuteRequestedEvent,
  ReceiveSlotDeclaration,
  RosterKeySink,
  SendDirectiveEvent,
  SendStreamDirective,
  SlotMediaKind,
  StreamAssignmentEvent,
  StreamAssignmentsEvent,
} from './events.js';
import { fromWireCodec, toWireCodec } from './codecMap.js';
import { SlotState } from '../proto/dark_tower/signaling/v1/signaling_pb.js';
import type { Codec } from '../proto/dark_tower/signaling/v1/signaling_pb.js';
import type {
  JoinedEvent,
  MhConnectionStatusReport,
  ParticipantJoinedEvent,
  ParticipantLeftEvent,
  SignalingJoinParams,
} from './events.js';

/**
 * Application close code used when the connection is closed for an auth-class
 * signaling error (R-18 "typed reason"). `normalizeCloseReason(3401)` maps it to
 * `CloseReason.AuthFailed` (see `telemetry/closeReason.ts`), keeping the bounded
 * label consistent for R-22.
 */
const AUTH_CLOSE_CODE = 3401;
const AUTH_CLOSE_REASON = 'auth';

/**
 * Default join deadline (ms). If MC accepts the bidi stream + JoinRequest but never
 * sends a `JoinResponse` and never closes (stalled/wedged MC, half-open path), the
 * read loop would block forever in `reader.read()` and `join()` would hang silently.
 * The deadline guarantees `join()` settles with a typed `SignalingErrorCode.Timeout`
 * and the transport/reader are torn down. NOT reconnection logic (out of scope).
 */
const DEFAULT_JOIN_TIMEOUT_MS = 15_000;

/** Factory that initiates a transport handshake (matches the prod `connect`). */
export type WebTransportConnectFn = (
  url: string,
  options?: WebTransportConnectOptions,
) => IWebTransport;

/** Minimal debug sink for unhandled-variant logging (defaults to `console`). */
export interface SignalingLogger {
  debug(message: string): void;
}

/** Construction options for {@link SignalingClient}. */
/**
 * How a `close()` ended (bounded; never carries data): `acknowledged` — MC
 * closed the session after the LeaveRequest (its acknowledgement); `timed_out`
 * — MC did not close within the leave bound; `write_failed` — the LeaveRequest
 * could not be written; `not_sent` — no settled join (or an error-path
 * teardown), so no leave was sent. Only `acknowledged` proves MC removed the
 * participant at once; the others leave it to MC's disconnect grace.
 */
export type LeaveOutcome = 'acknowledged' | 'timed_out' | 'write_failed' | 'not_sent';

/**
 * Race MC's close (the ack) against the bound and a failed leave write.
 *
 * DELIBERATE OVER-CLAIM: `transport.closed` settling EITHER way inside the
 * window counts as `acknowledged` (MC closes the session only after it handled
 * the leave, and a browser's settlement of `closed` on a server-initiated QUIC
 * close is not reliable enough to bet a false `timed_out` on). Residual: a
 * network drop inside the <= `LEAVE_ACK_TIMEOUT_MS` window also reports
 * `acknowledged`. The authoritative check is MC-side, per meeting — MC's
 * "Participant left (LeaveRequest)" line (operator triage; no test reads it).
 */
function awaitLeaveAck(
  transport: IWebTransport | undefined,
  written: Promise<void>,
  timeoutMs: number,
): Promise<LeaveOutcome> {
  const never = new Promise<LeaveOutcome>(() => undefined);
  const writeFailed = written.then(
    () => never,
    (): LeaveOutcome => 'write_failed',
  );
  const settled = (): LeaveOutcome => 'acknowledged';
  const mcClosed = transport === undefined ? never : transport.closed.then(settled, settled);
  let timer: ReturnType<typeof setTimeout> | undefined;
  const bound = new Promise<LeaveOutcome>((resolve) => {
    timer = setTimeout(() => resolve('timed_out'), timeoutMs);
  });
  return Promise.race([mcClosed, bound, writeFailed]).finally(() => clearTimeout(timer));
}

export interface SignalingClientOptions {
  /**
   * Transport factory. Defaults to the production `connect`. Tests inject a
   * factory returning a `MockWebTransport`.
   */
  readonly connect?: WebTransportConnectFn;
  /** Debug sink for unhandled-variant logs. Defaults to `console`. */
  readonly logger?: SignalingLogger;
  /**
   * Join deadline in ms (default {@link DEFAULT_JOIN_TIMEOUT_MS} = 15000). If a
   * `JoinResponse` has not arrived within this window, `join()` rejects with
   * `SignalingErrorCode.Timeout` and the transport is torn down. A non-finite or
   * `<= 0` value disables the timeout (opt-out).
   */
  readonly joinTimeoutMs?: number;
  /**
   * How long {@link SignalingClient.close} waits for MC's close after sending
   * the `LeaveRequest`, in ms (default {@link LEAVE_ACK_TIMEOUT_MS}). Tests
   * inject a short bound.
   *
   * THE LEAVE RULES (one home).
   * After a settled join `close()` is a DELIBERATE LEAVE: a `LeaveRequest` is
   * queued on the signalling stream (MC removes the participant at once, no
   * reconnect grace — `signaling.proto`, `LeaveRequest`) and the LEAVE WINDOW
   * opens synchronously. In the window every inbound server message is dropped at
   * the ONE `#dispatch` gate, ahead of every sink (KEK intake, roster keys, the
   * handler set and its dial tokens, identity, events); nothing more is sent; no
   * `'error'` is emitted — the caller has already cleared its key material
   * (R-23, ADR-0028 §5) and nothing may re-install it. The transport closes when
   * MC closes the session (its acknowledgement) or after `LEAVE_ACK_TIMEOUT_MS`,
   * whichever comes first, so it closes within that bound AFTER `close()`
   * returns; a failed write closes at once (MC then applies its grace — correct
   * for a leave that never arrived). Before the join settles it is a plain close.
   * The window holds no credential (the deferred work captures only the
   * transport); a second call in the window does nothing.
   */
  readonly leaveAckTimeoutMs?: number;
  /**
   * Where a decoded meeting KEK is deposited (ADR-0036 §4's KEK-source seam).
   *
   * Supplied rather than emitted: the KEK MUST NOT ride any event payload, so
   * `JoinResponse.meeting_kek` goes straight from the decode boundary into this
   * sink and the decoded field is scrubbed. See `kekIntake.ts`.
   */
  readonly kekSink?: MeetingKekSink;
  /**
   * Where roster identity public keys are deposited.
   *
   * Also a sink rather than an event: it keeps the public `RosterParticipant`
   * shape unchanged, and therefore keeps key bytes out of the web app's e2e-bus
   * projection.
   */
  readonly rosterKeys?: RosterKeySink;
  /**
   * Where every validated `MediaHandlerSet` goes WITH its dial tokens
   * (`MediaTransport.applyHandlerSet`). A sink rather than an event for the same
   * reason as `kekSink`: the tokens are credentials and MUST NOT ride any event
   * payload. Events carry only the token-free {@link HandlerSetView}.
   */
  readonly handlerSetSink?: (intake: HandlerSetIntake) => void;
  /**
   * Called once per non-member `handler_ref` in a FRESHLY received message
   * (ADR-0039 §4: counted and ignored; story 4 C2). Not called for a 0 ref on a
   * no-edge slot state, nor for the stale re-check after a set change. The
   * session counts it (`dt_client_mh_non_member_refs_total{source}`); the
   * `[dt-signaling-contract]` WARN stays once per session.
   */
  readonly onNonMemberRef?: (source: MhNonMemberSource) => void;
}

/** The typed events SignalingClient emits. */
export interface SignalingEventMap {
  /** Emitted once when `JoinResponse` is received (also resolves `join()`). */
  joined: JoinedEvent;
  /** Emitted on each `ParticipantJoined`. */
  participantJoined: ParticipantJoinedEvent;
  /** Emitted on each `ParticipantLeft`. */
  participantLeft: ParticipantLeftEvent;
  /** Emitted on a signaling error that occurs AFTER join has settled. */
  error: SignalingError;
  /**
   * Every `MediaHandlerSet` (ADR-0039 §4) in wire order — the join-time one
   * (also on `joined.handlerSet`, emitted just before `joined`) and every push.
   * TOKEN-FREE view (refs + urls); the tokens went to `handlerSetSink`.
   */
  mediaHandlerSet: HandlerSetView;
  /**
   * MC directed what to produce and where (ADR-0036 §5).
   *
   * MC emits this when the client declares its receive capability, NOT at join —
   * so a client that joins and never declares is never told to send, and the
   * connection stays healthy in every other respect. That coupling is
   * deliberate: composing the directive and the slot assignments from ONE
   * meeting-state snapshot is what keeps the directive's target set and the
   * assignments' sources from disagreeing.
   */
  sendDirective: SendDirectiveEvent;
  /**
   * MC filled (or explained) this client's declared slots (ADR-0036 §6).
   *
   * PRESENTATION STATE, NOT IDENTITY: a receiver attributes an arriving frame
   * from that frame's own `key_id.sender_id`, never from an assignment.
   */
  streamAssignments: StreamAssignmentsEvent;
  /** A participant's per-kind mute state changed (a full snapshot; story 2 R-11, story 3 R-15). */
  participantMuteChanged: ParticipantMuteEvent;
  /** MC relayed a server-muted participant's unmute request (host only, R-10). */
  unmuteRequested: UnmuteRequestedEvent;
}

/** ONE wire -> public roster entry map, for `JoinResponse` and `ParticipantJoined` alike. */
function rosterParticipantOf(
  p: Participant,
  mediaStates: ParticipantMediaStates,
): RosterParticipant {
  return {
    participantId: p.participantId,
    name: p.name,
    // `optional uint32` -> `number | undefined`; never coerced to 0.
    senderId: p.senderId,
    mediaStates,
  };
}

/**
 * A decode that ends the session: the static message plus the bounded reason.
 * Never wire content (the decoded message may hold the meeting KEK).
 */
function contractFaultError(reason: ContractFaultReason): SignalingError {
  return new SignalingError(
    SignalingErrorCode.ContractFault,
    `${staticMessageFor(SignalingErrorCode.ContractFault)} (${reason})`,
  );
}

interface Deferred<T> {
  readonly promise: Promise<T>;
  resolve(value: T): void;
  reject(reason: unknown): void;
}

function defer<T>(): Deferred<T> {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

/** Report state -> wire `ConnectionState`. */
const CONNECTION_STATE_OF: Readonly<Record<MhConnectionStatusReport['state'], ConnectionState>> = {
  connected: ConnectionState.CONNECTED,
  failed: ConnectionState.FAILED,
  disconnected: ConnectionState.DISCONNECTED,
};

/** A decoded `StreamAssignment`, copied out of the protobuf graph. */
interface WireAssignment {
  readonly slotState: SlotState;
  readonly senderId: number | undefined;
  readonly mediaKind: SlotMediaKind;
  readonly slotId: number;
  /** The raw wire `handler_ref` (membership is checked at emit, against the current set). */
  readonly handlerRef: number;
}

/**
 * The slot states that carry NO edge: there, `StreamAssignment.handler_ref` 0
 * is "no edge" and not a membership fault (proto rule at that field).
 */
const NO_EDGE_SLOT_STATES: ReadonlySet<SlotState> = new Set([
  SlotState.UNAVAILABLE,
  SlotState.FEWER_SOURCES_THAN_SLOTS,
  SlotState.AVATAR_NO_VIDEO,
]);

/** Bounded, event-once contract texts for non-member refs (no ref in the text). */
const NON_MEMBER_TARGET =
  'a send directive named a handler_ref outside the current handler set' as const;
const NON_MEMBER_ASSIGNMENT =
  'a stream assignment named a handler_ref outside the current handler set' as const;

/**
 * The ONE builder of a `ReceiveCapability` message — used by the join-carried
 * declaration and the post-join (re)declaration alike, so the two cannot
 * differ in encoding. Closed wire kinds only.
 */
function receiveCapabilityMessage(
  slots: readonly ReceiveSlotDeclaration[],
): ReturnType<typeof create<typeof ReceiveCapabilitySchema>> {
  return create(ReceiveCapabilitySchema, {
    slots: slots.map((slot) =>
      create(ReceiveSlotSchema, { slotId: slot.slotId, mediaKind: wireMediaKind(slot.mediaKind) }),
    ),
  });
}

const defaultLogger: SignalingLogger = {
  debug(message: string): void {
    // Bounded debug sink (case-name only; never the payload) — see R-23/R-26.
    console.debug(message);
  },
};

/**
 * WebTransport signaling client to the Meeting Controller. Single-use: one
 * `join()` per instance (mirrors a single signaling session); construct a new
 * instance to reconnect.
 *
 * @example
 * const client = new SignalingClient();
 * // Never log participant display names (PII, R-23/R-26) — branch on the opaque id.
 * client.on('participantJoined', (e) => console.log('participant joined', e.participant.participantId));
 * const joined = await client.join({
 *   webtransportEndpoint, meetingId, joinToken, participantName,
 * });
 */
export class SignalingClient extends TypedEventEmitter<SignalingEventMap> {
  readonly #connectFn: WebTransportConnectFn;
  readonly #logger: SignalingLogger;
  readonly #joinTimeoutMs: number;

  #transport: IWebTransport | undefined;
  #reader: ReadableStreamDefaultReader<Uint8Array> | undefined;
  #stream: WebTransportBidirectionalStream | undefined;
  #span: Span | undefined;
  #join!: Deferred<JoinedEvent>;
  #joinTimer: ReturnType<typeof setTimeout> | undefined;

  #started = false;
  #joinSettled = false;
  #terminated = false;
  /** The leave window (rules: {@link SignalingClientOptions.leaveAckTimeoutMs}). */
  #leaving = false;
  readonly #leaveAckTimeoutMs: number;
  #resolveTerminated!: (outcome: LeaveOutcome) => void;
  readonly #terminated$ = new Promise<LeaveOutcome>((resolve) => {
    this.#resolveTerminated = resolve;
  });
  #leaveOutcome: LeaveOutcome | undefined;

  #correlationId: string | undefined;
  #bindingToken: string | undefined;
  readonly #kekSink: MeetingKekSink | undefined;
  readonly #handlerSetSink: ((intake: HandlerSetIntake) => void) | undefined;
  readonly #onNonMemberRef: ((source: MhNonMemberSource) => void) | undefined;
  /**
   * The CURRENT handler set's members, ref -> url (no tokens): the membership
   * every `SendTarget`/`StreamAssignment` ref is checked against. Updated from
   * the SAME validated intake the transport sink receives, BEFORE the sink runs.
   */
  #handlerUrls: ReadonlyMap<HandlerRef, string> = new Map();
  /** Event-once dedupe for the NON-FATAL contract notices (handler set, refs). */
  readonly #notices = new FaultOnce();
  /** Roster messages -> identity-key resolver operations. See `rosterKeyFeed.ts`. */
  readonly #rosterKeys: RosterKeyFeed;
  /** The KEK generation MC issued. Never a metric label, never a span attribute. */
  #kekGeneration = 0;
  /**
   * The publish set this client joined with, copied and FROZEN at `join()`.
   * Fixed for the membership (story 3 R-2): stored beside correlation/binding
   * as the source a future reconnect re-sends — the SDK has no reconnect path
   * yet, and none is invented here.
   */
  #publishKinds: readonly PublishKind[] | undefined;
  /** Tail of the serialised write chain on the signalling stream. */
  #sendTail: Promise<void> = Promise.resolve();
  /** TRANSITIONAL (C-A1 shim b): the latest WIRE assignments, for re-derivation. */
  #lastWireAssignments: readonly WireAssignment[] = [];
  #lastUnreachable: readonly number[] = [];

  constructor(options: SignalingClientOptions = {}) {
    super();
    this.#connectFn = options.connect ?? defaultConnect;
    this.#logger = options.logger ?? defaultLogger;
    this.#joinTimeoutMs = options.joinTimeoutMs ?? DEFAULT_JOIN_TIMEOUT_MS;
    this.#leaveAckTimeoutMs = options.leaveAckTimeoutMs ?? LEAVE_ACK_TIMEOUT_MS;
    this.#kekSink = options.kekSink;
    this.#handlerSetSink = options.handlerSetSink;
    this.#onNonMemberRef = options.onNonMemberRef;
    this.#rosterKeys = new RosterKeyFeed(options.rosterKeys);
  }

  /**
   * The KEK generation MC issued at join.
   *
   * Read by the media pipeline to stamp every wrapped-key block. NEVER a metric
   * label, span attribute, or per-frame log dimension: it is a frame-header
   * field, it is monotonic over the meeting's life so its cardinality is
   * unbounded over TIME rather than bounded by its type, and it advances on the
   * leave debounce — which makes a per-meeting generation series a
   * membership-change trace, de-anonymising by inspection in the two-person case.
   */
  get kekGeneration(): number {
    return this.#kekGeneration;
  }

  /**
   * The `correlation_id` from `JoinResponse`, stored for future reconnection
   * (storage only this story). `undefined` until joined.
   */
  get correlationId(): string | undefined {
    return this.#correlationId;
  }

  /**
   * The `binding_token` from `JoinResponse`, stored for future reconnection
   * (storage only this story). `undefined` until joined.
   */
  get bindingToken(): string | undefined {
    return this.#bindingToken;
  }

  /**
   * The publish set this client joined with — frozen, fixed for the membership.
   * `undefined` before `join()`.
   */
  get publishKinds(): readonly PublishKind[] | undefined {
    return this.#publishKinds;
  }

  /** The roster's sender id for `participantId` (`rosterKeyFeed.ts`, the one index). */
  senderIdOf(participantId: string): number | undefined {
    return this.#rosterKeys.senderIdOf(participantId);
  }

  /** The roster's participant for `senderId` — the REVERSE query over the same one index. */
  participantIdOf(senderId: number): string | undefined {
    return this.#rosterKeys.participantIdOf(senderId);
  }

  /**
   * Connect to MC, send the `JoinRequest`, and resolve with the typed
   * {@link JoinedEvent} when `JoinResponse` arrives. Rejects with a
   * {@link SignalingError} on auth/framing/transport failure before join settles.
   * May only be called once per instance.
   */
  join(params: SignalingJoinParams): Promise<JoinedEvent> {
    if (this.#started) {
      return Promise.reject(
        new SignalingError(
          SignalingErrorCode.Transport,
          'SignalingClient.join() may only be called once',
        ),
      );
    }
    this.#started = true;
    this.#join = defer();
    this.#span = getTracer()?.startSpan('dt_client.join');
    // Bounded join deadline: if no JoinResponse (and no close) arrives, settle with a
    // typed Timeout instead of hanging forever in `reader.read()` (per @operations).
    // The timer is cleared on settle so it never outlives or post-fires the join.
    if (Number.isFinite(this.#joinTimeoutMs) && this.#joinTimeoutMs > 0) {
      this.#joinTimer = setTimeout(() => {
        if (!this.#joinSettled) {
          this.#terminate(
            new SignalingError(
              SignalingErrorCode.Timeout,
              staticMessageFor(SignalingErrorCode.Timeout),
            ),
          );
        }
      }, this.#joinTimeoutMs);
    }
    // The connect/send pipeline runs in the background; any failure routes to
    // #terminate so `join()` (and only `join()`) surfaces it. The `.catch` here
    // guarantees no unhandled rejection regardless of timing.
    void this.#connectAndJoin(params).catch((err: unknown) => {
      this.#terminate(this.#toSignalingError(err));
    });
    return this.#join.promise;
  }

  /**
   * Resolves once this client has torn down (the single terminal path ran) —
   * after a deliberate leave, once the transport is closed. Never rejects.
   */
  get terminated(): Promise<LeaveOutcome> {
    return this.#terminated$;
  }

  /** Leave and tear down. Synchronous, idempotent; rules: {@link SignalingClientOptions.leaveAckTimeoutMs}. */
  close(): void {
    // Binding material goes NOW, on every path, never after a deferred close.
    this.#bindingToken = undefined;
    this.#correlationId = undefined;
    if (this.#terminated || this.#leaving) return;
    const stream = this.#stream;
    if (stream === undefined || !this.#joinSettled) {
      this.#terminate();
      return;
    }
    this.#leaving = true;
    const leave = create(ClientMessageSchema, {
      message: { case: 'leaveRequest', value: create(LeaveRequestSchema, {}) },
    });
    const written = this.#sendClientMessage(stream, leave);
    void awaitLeaveAck(this.#transport, written, this.#leaveAckTimeoutMs).then((outcome) => {
      this.#leaveOutcome = outcome;
      this.#terminate();
    });
  }

  // ----------------------------------------------------------------------------
  // Internal: connect + send (cohesive, liftable for task #14)
  // ----------------------------------------------------------------------------

  async #connectAndJoin(params: SignalingJoinParams): Promise<void> {
    const transport = this.#connectFn(params.webtransportEndpoint);
    this.#transport = transport;

    // Subscribe to the terminal close hook BEFORE awaiting ready so an early
    // close/error still routes to teardown.
    transport.closed.then(
      (info) => {
        this.#onTransportClosed(info, undefined);
      },
      (err: unknown) => {
        this.#onTransportClosed(undefined, err);
      },
    );

    await transport.ready;
    if (this.#terminated) return;

    // R-16: the FIRST bidirectional stream carries the JoinRequest. Stored so
    // post-join sends (task #14 `sendMediaConnectionUpdate`) reuse the SAME stream.
    const stream = await transport.createBidirectionalStream();
    this.#stream = stream;
    if (this.#terminated) return;

    const caps = params.capabilities;
    const capabilities = create(ParticipantCapabilitiesSchema, {
      // Public vocabulary → wire enum through the one oracle in codecMap.ts.
      // An unmappable value is dropped rather than sent as
      // `CODEC_UNSPECIFIED`, which is never valid on the wire (ADR-0036 §5).
      supportedCodecs: (caps?.supportedCodecs ?? [])
        .map(toWireCodec)
        .filter((c): c is Codec => c !== undefined),
      // Default: the codec's one version set — never a literal (`[3]`). An
      // explicit caller list still wins.
      supportedHeaderVersions: caps?.supportedHeaderVersions
        ? [...caps.supportedHeaderVersions]
        : [...SUPPORTED_HEADER_VERSIONS],
    });
    // Copied and frozen: the caller's array cannot change what this
    // membership publishes (story 3 R-2), and a future reconnect re-sends this.
    const publish = Object.freeze(params.publish.map((p) => Object.freeze({ ...p })));
    this.#publishKinds = Object.freeze(publish.map((p) => p.kind));
    const joinRequest = create(JoinRequestSchema, {
      meetingId: params.meetingId,
      joinToken: params.joinToken,
      participantName: params.participantName,
      capabilities,
      // First-time join: correlation/binding are empty (ADR-0023).
      correlationId: '',
      bindingToken: '',
      // ADR-0036 §4 step 2: the raw 32-byte Ed25519 identity signing public key.
      // NOT attested and NOT trusted by MC — it publishes what the client sent,
      // trust on first use. A signature verifying against it proves only that
      // every frame came from the same keyholder, never WHO. The client-validated
      // AC attestation that closes this is the attestation story (ADR-0036 addendum).
      ...(params.identityPublicKey !== undefined
        ? { identityPublicKey: params.identityPublicKey }
        : {}),
      // Story 3 R-2: what this participant publishes (with each kind's client
      // mute, so peers never see a joiner without a state) and its INITIAL
      // receive declaration ride the join, so MC's neither-publish-nor-receive
      // check runs here. Empty is receive-only. Closed wire kinds only.
      publishedKinds: publish.map((p) => ({
        mediaKind: wireMediaKind(p.kind),
        clientMuted: p.clientMuted,
      })),
      receiveCapability: receiveCapabilityMessage(params.receiveSlots),
    });
    const clientMessage = create(ClientMessageSchema, {
      message: { case: 'joinRequest', value: joinRequest },
    });

    // R-19: build+inject under the active span context so the W3C propagator
    // writes trace_parent/trace_state onto the ClientMessage. Injection happens
    // synchronously inside `context.with`; the write proceeds after.
    const span = this.#span;
    const ctx = span ? trace.setSpan(context.active(), span) : context.active();
    await context.with(ctx, () => this.#sendClientMessage(stream, clientMessage));

    // Long-lived read loop. Launched detached; it owns its own error routing and
    // can never produce an unhandled rejection.
    void this.#runReadLoop(stream);
  }

  /**
   * Thin private wrapper over the shared {@link sendFramedMessage} pipeline (the
   * extract-on-second-use: the SAME inject/frame/write core also serves the MH
   * `MhClientMessage` send in `MediaTransport`). Kept private so `join()` and
   * `sendMediaConnectionUpdate()` route their `ClientMessage` sends through
   * SignalingClient's own method; the single `injectIntoClientMessage` call lives
   * inside the shared leaf. Callers wrap this in `context.with(...)` for trace.
   */
  async #sendClientMessage(
    stream: WebTransportBidirectionalStream,
    clientMessage: ClientMessage,
  ): Promise<void> {
    // Encoded (and trace-injected) NOW, under the caller's context; only the
    // write is queued. Writes are SERIALISED: two sends in flight at once would
    // otherwise race for the stream's single writer lock, and the loser — a
    // best-effort mute report, say — would be lost silently.
    const frame = encodeFramedMessage(ClientMessageSchema, clientMessage);
    const write = this.#sendTail.then(() => writeFrame(stream, frame));
    // The chain continues past a failed write; the failure is the caller's.
    this.#sendTail = write.catch(() => undefined);
    await write;
  }

  /**
   * Run `fn` SYNCHRONOUSLY inside the active `dt_client.join` span context (R-58).
   * Lets a caller (e.g. `MediaTransport`'s dial) inject W3C trace context onto
   * an outbound MH envelope from the SAME join trace this client owns — WITHOUT
   * relocating span ownership. The wrap MUST be synchronous around the inject call
   * (the global StackContextManager does not survive an `await`). No-op (`fn()`
   * under the current context) when telemetry is unconfigured (`#span` undefined).
   */
  runInJoinContext<T>(fn: () => T): T {
    const span = this.#span;
    if (span === undefined) return fn();
    return context.with(trace.setSpan(context.active(), span), fn);
  }

  /**
   * Send one `MediaConnectionUpdate` over the existing MC stream, reporting
   * per-REF transitions (ADR-0039 §4: every transition, `handler_ref` +
   * `handler_set_version`). Maps the plain {@link MhConnectionStatusReport}s
   * to proto `MhConnectionStatus` internally (no generated type crosses the public
   * boundary). `failureReason`/`failureCode` are capped ≤256 UTF-8 bytes;
   * `observedAtMs` → proto `Timestamp`. Trace context is injected on the SAME single
   * path `join()` uses (inside `context.with(#span)`).
   *
   * @throws {SignalingError} `Transport` if called before join settled or after teardown.
   */
  async sendMediaConnectionUpdate(reports: readonly MhConnectionStatusReport[]): Promise<void> {
    const stream = this.#stream;
    if (stream === undefined || this.#terminated || this.#leaving || !this.#joinSettled) {
      throw new SignalingError(
        SignalingErrorCode.Transport,
        'sendMediaConnectionUpdate requires a settled, open join',
      );
    }
    const statuses = reports.map((r) =>
      create(MhConnectionStatusSchema, {
        handlerRef: r.handlerRef,
        handlerSetVersion: r.handlerSetVersion,
        state: CONNECTION_STATE_OF[r.state],
        ...(r.failureReason !== undefined ? { failureReason: capMhUrl(r.failureReason) } : {}),
        ...(r.failureCode !== undefined ? { failureCode: capMhUrl(r.failureCode) } : {}),
        observedAt: timestampFromDate(new Date(r.observedAtMs)),
      }),
    );
    const update = create(MediaConnectionUpdateSchema, { statuses });
    const clientMessage = create(ClientMessageSchema, {
      message: { case: 'mediaConnectionUpdate', value: update },
    });
    await this.runInJoinContext(() => this.#sendClientMessage(stream, clientMessage));
  }

  // ----------------------------------------------------------------------------
  // Internal: read loop + dispatch (cohesive, liftable for task #14)
  // ----------------------------------------------------------------------------

  async #runReadLoop(stream: WebTransportBidirectionalStream): Promise<void> {
    const reader = stream.readable.getReader();
    this.#reader = reader;
    const decoder = new FrameDecoder();
    try {
      for (;;) {
        const { value, done } = await reader.read();
        if (done) break;
        if (value === undefined) continue;
        let frames: Uint8Array[];
        try {
          frames = decoder.push(value);
        } catch (err) {
          // FramingError (oversize/empty/decode) — surface and stop.
          this.#terminate(this.#toSignalingError(err));
          return;
        }
        for (const frame of frames) {
          if (this.#terminated) return;
          const serverMessage = fromBinary(ServerMessageSchema, frame);
          this.#dispatch(serverMessage);
        }
      }
      // Peer closed the stream cleanly.
      this.#onStreamEnd();
    } catch (err) {
      this.#terminate(this.#toSignalingError(err));
    } finally {
      try {
        reader.releaseLock();
      } catch {
        // Reader already released/cancelled during teardown — ignore.
      }
    }
  }

  #dispatch(serverMessage: ServerMessage): void {
    // THE leave-window gate, ahead of every sink (see `#leaving`).
    if (this.#leaving) return;
    const message = serverMessage.message;
    switch (message.case) {
      case 'joinResponse': {
        const jr = message.value;
        // CONTRACT CHECK FIRST, before ANY side effect (KEK intake, roster keys,
        // stored ids): a malformed snapshot applies nothing and fails the join.
        const caps = decodeReceiveSlotCaps(jr.receiveSlotCaps);
        if (caps === undefined) {
          this.#contractFault(CONTRACT_FAULT_REASONS.ReceiveSlotCapsMalformed);
          return;
        }
        const existingParticipants: RosterParticipant[] = [];
        for (const p of jr.existingParticipants) {
          const mediaStates = decodeMediaStates(p.mediaStates);
          if (mediaStates === undefined) {
            this.#contractFault(CONTRACT_FAULT_REASONS.MediaStatesMalformed);
            return;
          }
          existingParticipants.push(rosterParticipantOf(p, mediaStates));
        }
        // R-17: store for future reconnection (storage only).
        this.#correlationId = jr.correlationId;
        this.#bindingToken = jr.bindingToken;
        this.#kekGeneration = jr.kekGeneration;
        // THE KEK LEAVES THE DECODED MESSAGE HERE, IMMEDIATELY. It goes into the
        // seam and the field is scrubbed, so no later stringify, structured
        // clone, or interpolation of this `ServerMessage` can print it. It is
        // never placed on `JoinedEvent`, which is a public payload.
        if (this.#kekSink) takeMeetingKek(jr, this.#kekSink, MEDIA_KEK_SOURCES.JoinResponse);
        // THE TOKENS LEAVE THE DECODED MESSAGE HERE (blanked by the intake);
        // the public event carries the token-free view only.
        const handlerSet = this.#takeHandlerSet(jr.mediaHandlerSet);
        this.#rosterKeys.joined(jr.existingParticipants);
        const event: JoinedEvent = {
          participantId: jr.participantId,
          // `optional uint32` → `number | undefined`. Absence is passed
          // through, never coerced to 0 (ADR-0036 §2: 0 is reserved-invalid).
          senderId: jr.senderId,
          // Required, one per kind; a present 0 stays 0 (video 0 is the
          // video-off lever).
          receiveSlotCaps: caps,
          existingParticipants,
          handlerSet,
          correlationId: jr.correlationId,
          bindingToken: jr.bindingToken,
        };
        // Every set, the join-time one included, is announced in wire order.
        this.emit('mediaHandlerSet', handlerSet);
        this.emit('joined', event);
        this.#settleJoinSuccess(event);
        return;
      }
      case 'participantJoined': {
        const participant = message.value.participant;
        if (participant !== undefined) {
          const mediaStates = decodeMediaStates(participant.mediaStates);
          // A fault ends the session: the participant is never added half-known
          // (and never silently dropped, which would hide them).
          if (mediaStates === undefined) {
            this.#contractFault(CONTRACT_FAULT_REASONS.MediaStatesMalformed);
            return;
          }
          this.#rosterKeys.joined([participant]);
          this.emit('participantJoined', {
            participant: rosterParticipantOf(participant, mediaStates),
          });
        }
        return;
      }
      case 'participantLeft': {
        const pl = message.value;
        // Forgets the leaver's roster key — a second cutoff beside the slot gate.
        this.#rosterKeys.left(pl.participantId);
        this.emit('participantLeft', {
          participantId: pl.participantId,
          reason: mapLeaveReason(pl.reason),
        });
        return;
      }
      case 'sendDirective': {
        const directive = message.value;
        const streams: SendStreamDirective[] = directive.streams.map((s) => ({
          streamNumber: s.streamNumber,
          // The one wire -> public kind map; `unknown` is never sent (fail closed).
          mediaKind: mediaKindToken(s.mediaKind),
          // Absent or zero means MC did not direct one; the SDK then applies its
          // configured default. Deliberately NOT coerced to a number here, so
          // "MC said nothing" stays distinguishable from "MC said 0".
          maxBitrateBps:
            s.encoding && s.encoding.maxBitrateBps > 0 ? s.encoding.maxBitrateBps : undefined,
          encoding: s.encoding
            ? {
                codec: fromWireCodec(s.encoding.codec),
                width: s.encoding.width,
                height: s.encoding.height,
                frameRate: s.encoding.frameRate,
                maxBitrateBps: s.encoding.maxBitrateBps,
                minKeyframeIntervalMs: s.encoding.minKeyframeIntervalMs,
              }
            : undefined,
          targets: this.#memberTargets(s.targets.map((target) => target.handlerRef)),
        }));
        this.emit('sendDirective', { streams, headerVersion: directive.headerVersion });
        return;
      }
      case 'streamAssignments': {
        // Copied out of the decoded message rather than aliased, so nothing
        // downstream holds a reference into the protobuf object graph.
        this.#lastWireAssignments = message.value.assignments.map((a) => ({
          slotId: a.slotId,
          // `optional uint32` -> `number | undefined`. Absence is passed through
          // and NEVER coerced to 0: 0 is a reserved-invalid sender id.
          senderId: a.senderId,
          mediaKind: mediaKindToken(a.mediaKind),
          handlerRef: a.handlerRef,
          slotState: a.slotState,
        }));
        // The client MARKS these roster entries distinctly (`signaling.proto`) —
        // never a spinner, never an empty slot, never inferred from silence.
        this.#lastUnreachable = [...message.value.unreachableSenderIds];
        this.#emitAssignments(true);
        return;
      }
      case 'mediaHandlerSet': {
        // ADR-0039 §4: a full-snapshot replacement — every membership change
        // and every token refresh. Validated, projected and blanked once.
        const before = [...this.#handlerUrls.keys()];
        const view = this.#takeHandlerSet(message.value);
        this.emit('mediaHandlerSet', view);
        // Membership moved: the held assignments are re-checked against it.
        // A RE-CHECK, not a receipt: assignments naming a ref the set just
        // removed are legitimately stale (MC sends the set BEFORE re-routing),
        // so they resolve to `undefined` SILENTLY. Membership faults are judged
        // only on an assignment's arrival.
        const moved = diffHandlerSet(before, [...this.#handlerUrls.keys()]);
        if (moved.added.length > 0 || moved.removed.length > 0) this.#emitAssignments(false);
        return;
      }
      case 'meetingKekUpdate': {
        // A rotation push. `MeetingKekUpdate` is sent only by MC's rotation
        // path (a reconnect re-issue rides the JoinResponse-shaped reconnect
        // result, so it is `join_response`). The rotation's CAUSE is not
        // visible here and is deliberately not a `source` value; it lives on
        // MC's `trigger` label. The KEK goes straight into the
        // holder and the decoded field is scrubbed, exactly as for the join
        // response; the holder decides whether it demotes, is a redelivery, or
        // is refused.
        if (this.#kekSink) {
          takeMeetingKek(message.value, this.#kekSink, MEDIA_KEK_SOURCES.KekUpdate);
        }
        return;
      }
      case 'participantMuteUpdate': {
        // A FULL per-kind snapshot (`ParticipantMuteEvent`), through the one
        // decoder; a contract fault ends the session and applies nothing. Ids
        // are MC-relayed: bounded before they leave the decode boundary, and an
        // empty one carries nothing renderable and is dropped (as for
        // `unmuteRequest` below).
        const update = message.value;
        const mediaStates = decodeMediaStates(update.mediaStates);
        if (mediaStates === undefined) {
          this.#contractFault(CONTRACT_FAULT_REASONS.MediaStatesMalformed);
          return;
        }
        const participantId = boundRelayedId(update.participantId);
        if (participantId === undefined) return;
        this.emit('participantMuteChanged', { participantId, mediaStates });
        return;
      }
      case 'unmuteRequest': {
        // MC's relay to the host. `participant_id` is MC-stamped from the
        // requester's authenticated connection; an empty one carries nothing
        // renderable and is dropped rather than shown as "someone".
        const requester = boundRelayedId(message.value.participantId);
        if (requester === undefined) return;
        const kinds = decodeRelayedKinds(message.value.mediaKinds);
        if (kinds === undefined) {
          this.#contractFault(CONTRACT_FAULT_REASONS.UnmuteRequestMalformed);
          return;
        }
        this.emit('unmuteRequested', { participantId: requester, kinds });
        return;
      }
      case 'error': {
        this.#handleErrorMessage(message.value);
        return;
      }
      default: {
        // R-17: decode succeeded; unhandled variant is debug-logged by CASE NAME
        // ONLY (never the server-controlled payload — R-23). Does not throw.
        this.#logger.debug(
          `SignalingClient: ignoring unhandled ServerMessage variant '${message.case ?? 'unset'}'`,
        );
        return;
      }
    }
  }

  /**
   * Declare what this client can receive (ADR-0036 §6).
   *
   * MUST BE SENT BEFORE A SEND DIRECTIVE IS EXPECTED. MC composes the directive
   * and the slot assignments from one meeting-state snapshot when the capability
   * arrives, not at join — so a client that never declares is never told to send,
   * and the connection looks healthy in every other respect. A send-only client
   * still declares, with an empty slot list.
   *
   * A client declares what it can DECODE, never who appears where: which
   * participant lands in which slot is MC's decision, from meeting state the
   * client does not have. That is also a security property —
   * resource-amplification-by-request becomes structurally impossible rather than
   * rate-limited.
   *
   * @throws {SignalingError} `Transport` if called before join settled or after teardown.
   */
  async sendReceiveCapability(slots: readonly ReceiveSlotDeclaration[]): Promise<void> {
    const stream = this.#requireOpenStream('sendReceiveCapability');
    const clientMessage = create(ClientMessageSchema, {
      message: { case: 'receiveCapability', value: receiveCapabilityMessage(slots) },
    });
    await this.runInJoinContext(() => this.#sendClientMessage(stream, clientMessage));
  }

  /**
   * Report client mute to MC (ADR-0036 §5).
   *
   * Client mute is enforced at capture and must not depend on the server
   * honouring it; this report is what keeps MC's view accurate: MC pauses the
   * kind at MH and lets other participants render the state. The send
   * directive NEVER depends on client mute, which keeps "MC has not asked you
   * to send" distinguishable from "you have muted yourself"; a server mute or
   * an unwatched kind withdraws it (signaling.proto `SendDirective`; ADR-0036
   * §5, amendments 2026-10-13 and 2026-10-23).
   *
   * ONE KIND PER REQUEST (story 3 R-15): one `MuteChange` for `kind` at
   * `muted`; a kind absent from `changes` is "unchanged" at MC. See
   * `muteRequest.ts`. A kind this participant does not publish is refused
   * WHOLE by MC (`not_published`), so the session never sends one
   * (`mediaWiring.ts:bestEffortMuteReport`).
   *
   * @throws {SignalingError} `Transport` if called before join settled or after teardown.
   */
  async sendMuteRequest(kind: MediaKindToken, muted: boolean): Promise<void> {
    const stream = this.#requireOpenStream('sendMuteRequest');
    const clientMessage = create(ClientMessageSchema, {
      message: {
        case: 'muteRequest',
        value: create(MuteRequestSchema, { changes: singleKindMuteChanges(kind, muted) }),
      },
    });
    await this.runInJoinContext(() => this.#sendClientMessage(stream, clientMessage));
  }

  /**
   * Ask MC to server-mute or lift a server mute on another participant
   * (ADR-0036 §5, story 2 R-8).
   *
   * TARGET AND ACTION ONLY. The message has no requester field, and none is
   * invented: MC identifies the requester from this authenticated connection and
   * decides authority itself. `reason` is left empty (it is client-controlled and
   * MC does not relay it). ONE KIND PER REQUEST (story 3 R-15): one
   * `MuteChange` for the target's `kind` at `muted`; MC leaves every kind
   * absent from `changes` exactly as it is (`muteRequest.ts`). A
   * refusal arrives as a post-join `FORBIDDEN` session error, which does NOT
   * close the connection (`errorCodeMap.closesConnection`).
   *
   * @throws {SignalingError} `Transport` if called before join settled or after teardown.
   */
  async sendServerMuteRequest(
    targetParticipantId: string,
    kind: MediaKindToken,
    muted: boolean,
  ): Promise<void> {
    const stream = this.#requireOpenStream('sendServerMuteRequest');
    const clientMessage = create(ClientMessageSchema, {
      message: {
        case: 'serverMuteRequest',
        value: create(ServerMuteRequestSchema, {
          participantId: targetParticipantId,
          changes: singleKindMuteChanges(kind, muted),
        }),
      },
    });
    await this.runInJoinContext(() => this.#sendClientMessage(stream, clientMessage));
  }

  /**
   * Ask the host to lift this participant's server mute (R-10) for `kinds` —
   * the kinds this participant's own copy says ARE server-muted (MC relays only
   * when the requester is server-muted in a kind it names, and refuses an empty
   * list as `no_kind_named`).
   *
   * NOTIFIES ONLY: MC relays it to the host and never clears the mute on it. No
   * `participant_id` is sent — MC stamps the requester from this connection and
   * overwrites any client value anyway.
   *
   * @throws {SignalingError} `InvalidRequest` (local, nothing sent) for an empty
   *   or duplicated `kinds`; `Transport` if called before join settled or after
   *   teardown.
   */
  async sendUnmuteRequest(kinds: readonly MediaKindToken[]): Promise<void> {
    const stream = this.#requireOpenStream('sendUnmuteRequest');
    if (kinds.length === 0 || new Set(kinds).size !== kinds.length) {
      throw new SignalingError(
        SignalingErrorCode.InvalidRequest,
        'an unmute request names each server-muted kind once, and at least one',
      );
    }
    const clientMessage = create(ClientMessageSchema, {
      message: {
        case: 'unmuteRequest',
        value: create(UnmuteRequestSchema, { mediaKinds: kinds.map(wireMediaKind) }),
      },
    });
    await this.runInJoinContext(() => this.#sendClientMessage(stream, clientMessage));
  }

  /**
   * Map the latest wire assignments onto the public event and emit it. The
   * flat tokens come from `slotStateMap.ts`; any wire value it does not name
   * maps to `unspecified`, never to `active`.
   */
  #emitAssignments(fresh: boolean): void {
    const assignments: StreamAssignmentEvent[] = this.#lastWireAssignments.map((a) => ({
      slotId: a.slotId,
      mediaKind: a.mediaKind,
      senderId: a.senderId,
      handlerRef: this.#assignmentRef(a, fresh),
      slotState: slotStateToken(a.slotState),
    }));
    const event: StreamAssignmentsEvent = {
      assignments,
      unreachableSenderIds: [...this.#lastUnreachable],
    };
    this.emit('streamAssignments', event);
  }

  /**
   * Validate, project and blank one decoded handler set (the ONE intake,
   * `handlerSetIntake.ts`), update the membership copy FROM THAT SAME intake,
   * THEN hand it to the transport sink. Returns the token-free view.
   */
  #takeHandlerSet(wire: Parameters<typeof takeHandlerSet>[0]): HandlerSetView {
    const intake = takeHandlerSet(wire, this.#handlerUrls, (reason) =>
      this.#contractNotice(reason),
    );
    this.#handlerUrls = new Map(intake.view.handlers.map((h) => [h.ref, h.url]));
    this.#handlerSetSink?.(intake);
    return intake.view;
  }

  /** Keep only refs that are members of the current set; a non-member is noticed once. */
  #memberTargets(refs: readonly number[]): HandlerRef[] {
    const members: HandlerRef[] = [];
    for (const wire of refs) {
      const ref = handlerRef(wire);
      if (this.#handlerUrls.has(ref)) members.push(ref);
      else {
        this.#onNonMemberRef?.('send_directive');
        this.#contractNotice(NON_MEMBER_TARGET);
      }
    }
    return members;
  }

  /**
   * An assignment's handler: a member ref, or `undefined`. A 0 on a no-edge
   * state is silent; a 0 or non-member anywhere else is noticed once — but only
   * when the assignment is `fresh` (just received). On a re-check after a set
   * change, a ref the set removed is stale, not a fault, and resolves silently.
   */
  #assignmentRef(a: WireAssignment, fresh: boolean): HandlerRef | undefined {
    if (a.handlerRef === 0 && NO_EDGE_SLOT_STATES.has(a.slotState)) return undefined;
    const ref = handlerRef(a.handlerRef);
    if (this.#handlerUrls.has(ref)) return ref;
    if (fresh) {
      this.#onNonMemberRef?.('stream_assignment');
      this.#contractNotice(NON_MEMBER_ASSIGNMENT);
    }
    return undefined;
  }

  /**
   * A NON-FATAL contract fault: counted-and-ignored input (ADR-0039 §4). One
   * bounded `[dt-signaling-contract]` WARN per distinct reason per session (a
   * fixed literal; never a ref, url or token). The session continues.
   */
  #contractNotice(
    reason: HandlerSetFault | typeof NON_MEMBER_TARGET | typeof NON_MEMBER_ASSIGNMENT,
  ): void {
    if (this.#notices.report('handler-set', reason)) {
      console.warn('[dt-signaling-contract]', reason);
    }
  }

  /**
   * END the session on a malformed kind-keyed snapshot (`mediaKindStates.ts`):
   * WARN with the bounded reason (a fixed literal and a closed vocabulary — no
   * identifier, no wire content), then terminate with the typed `ContractFault`
   * error — `join()` rejects with it during the join, `error` is emitted after
   * it, and the connection closes either way. The caller applies nothing.
   */
  #contractFault(reason: ContractFaultReason): void {
    console.warn('[dt-signaling-contract]', `malformed kind-keyed snapshot from MC: ${reason}`);
    this.#terminate(contractFaultError(reason));
  }

  #requireOpenStream(what: string): WebTransportBidirectionalStream {
    const stream = this.#stream;
    if (stream === undefined || this.#terminated || this.#leaving || !this.#joinSettled) {
      throw new SignalingError(
        SignalingErrorCode.Transport,
        `${what} requires a settled, open join`,
      );
    }
    return stream;
  }

  #handleErrorMessage(errorMessage: ErrorMessage): void {
    const signalingCode = mapErrorCode(errorMessage.code);
    // Proto enum NAME (e.g. "UNAUTHORIZED") for the non-secret `serverCode`.
    const serverCode: string | undefined = ErrorCode[errorMessage.code];
    // Server `message` is allowed on `SdkError.message` (transitive-PII contract);
    // fall back to a static message when empty. The `details` map is dropped.
    const text =
      errorMessage.message !== '' ? errorMessage.message : staticMessageFor(signalingCode);
    const error = new SignalingError(signalingCode, text, {
      ...(serverCode !== undefined ? { serverCode } : {}),
    });
    this.#raise(error, closesConnection(signalingCode, this.#joinSettled ? 'joined' : 'joining'));
  }

  // ----------------------------------------------------------------------------
  // Internal: settle / terminate / teardown
  // ----------------------------------------------------------------------------

  /** Surface a SignalingError; auth-class additionally closes the connection. */
  #raise(error: SignalingError, closeConnection: boolean): void {
    if (!this.#joinSettled) {
      this.#settleJoinFailure(error);
    } else {
      this.emit('error', error);
    }
    if (closeConnection) {
      // R-18: typed close reason. Triggers `transport.closed` → #onTransportClosed
      // (guarded), which tears the read loop down.
      this.#transport?.close({ closeCode: AUTH_CLOSE_CODE, reason: AUTH_CLOSE_REASON });
    }
  }

  #onTransportClosed(info: WebTransportCloseInfo | undefined, err: unknown): void {
    if (this.#terminated) return;
    const closeCode = info?.closeCode;
    if (!this.#joinSettled) {
      this.#terminate(this.#transportError(closeCode, err));
    } else if (err !== undefined) {
      this.#terminate(this.#transportError(closeCode, err));
    } else {
      // Graceful post-join close — tear down without surfacing an error.
      this.#terminate();
    }
  }

  #onStreamEnd(): void {
    if (this.#terminated) return;
    if (!this.#joinSettled) {
      this.#terminate(this.#transportError(undefined, undefined));
    } else {
      this.#terminate();
    }
  }

  /**
   * Single terminal path. Idempotent. When `error` is present: reject `join()` if
   * still pending, otherwise emit `'error'`. Always tears down the transport +
   * reader.
   */
  #terminate(error?: SignalingError): void {
    if (this.#terminated) return;
    this.#terminated = true;
    // Inside the leave window MC's close, a failed write or a stream end is
    // the expected ending, never an error to surface.
    if (this.#leaving) error = undefined;
    this.#bindingToken = undefined;
    this.#correlationId = undefined;
    // MC's close or stream end reached the read loop first: acknowledged (the
    // same deliberate over-claim as `awaitLeaveAck`).
    this.#resolveTerminated(this.#leaveOutcome ?? (this.#leaving ? 'acknowledged' : 'not_sent'));
    if (error !== undefined) {
      if (this.#started && !this.#joinSettled) {
        this.#settleJoinFailure(error);
      } else if (this.#joinSettled) {
        this.emit('error', error);
      }
    } else if (this.#started && !this.#joinSettled) {
      // Graceful teardown before join completed → reject the pending join.
      this.#settleJoinFailure(this.#transportError(undefined, undefined));
    }
    this.#teardown();
  }

  #teardown(): void {
    const reader = this.#reader;
    if (reader !== undefined) {
      try {
        const cancelled = reader.cancel();
        // Swallow cancel rejection (e.g. stream already errored).
        void cancelled.catch(() => {});
      } catch {
        // Reader already released — ignore.
      }
    }
    // Idempotent: a no-op if already closed (e.g. an auth-class `#raise` close).
    this.#transport?.close();
  }

  #clearJoinTimer(): void {
    if (this.#joinTimer !== undefined) {
      clearTimeout(this.#joinTimer);
      this.#joinTimer = undefined;
    }
  }

  #settleJoinSuccess(event: JoinedEvent): void {
    if (this.#joinSettled) return;
    this.#joinSettled = true;
    this.#clearJoinTimer();
    const span = this.#span;
    if (span !== undefined) {
      span.setStatus({ code: SpanStatusCode.OK });
      span.end();
    }
    this.#join.resolve(event);
  }

  #settleJoinFailure(error: SignalingError): void {
    if (this.#joinSettled) return;
    this.#joinSettled = true;
    this.#clearJoinTimer();
    const span = this.#span;
    if (span !== undefined) {
      // Token + PII safety (R-23/R-26): record a BOUNDED exception carrying only the
      // stable `signalingCode` — NOT `error` itself. For an `ErrorMessage`-derived
      // failure `error.message` is the server-authored free-form string (and
      // `error.stack`'s first line repeats it), which `recordException(error)` would
      // ship to the telemetry backend via `exception.message`. The verbose server
      // message stays ONLY on the caller-facing SignalingError (transitive-PII
      // contract). No token is ever on the error or the JoinRequest is recorded here.
      span.recordException({ name: error.name, message: error.signalingCode });
      span.setStatus({ code: SpanStatusCode.ERROR, message: error.signalingCode });
      span.end();
    }
    this.#join.reject(error);
  }

  #toSignalingError(err: unknown): SignalingError {
    if (err instanceof SignalingError) {
      return err;
    }
    if (err instanceof FramingError) {
      return new SignalingError(
        SignalingErrorCode.Framing,
        staticMessageFor(SignalingErrorCode.Framing),
        {
          cause: err,
        },
      );
    }
    return new SignalingError(
      SignalingErrorCode.Transport,
      staticMessageFor(SignalingErrorCode.Transport),
      {
        cause: err,
      },
    );
  }

  #transportError(closeCode: number | undefined, cause: unknown): SignalingError {
    return new SignalingError(
      SignalingErrorCode.Transport,
      staticMessageFor(SignalingErrorCode.Transport),
      {
        ...(closeCode !== undefined ? { closeCode } : {}),
        ...(cause !== undefined ? { cause } : {}),
      },
    );
  }
}

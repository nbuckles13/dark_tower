//! Stream-per-group VIDEO forwarding at MH (story 3 MH-A2; R-10, R-12, R-16,
//! R-17, R-20, R-21, R-33).
//!
//! One meeting of three real participants (A publishes, B and C receive),
//! each joined through GC -> MC and connected to BOTH of the meeting's MH handlers. The
//! forwarding policy is INJECTED on every MH pod in the meeting's handler set through
//! `env_tests::fixtures::injection` acting as MC, at a generation above MC's:
//! A declares audio (send id 0, DATAGRAM) and video (send id 1,
//! STREAM_PER_GROUP); B and C declare audio. B and C hold MC's own audio
//! slots plus one injected VIDEO slot of A. Video comes from T-A's keyless
//! `VideoPublisher` (one uni stream per group, group starts from the
//! fixture-only `GroupStartSource::Periodic`, never a production keyframe
//! interval) and is read by T-A's `VideoSubscriber`; audio from
//! `fixtures/media.rs`. Every phase runs on BOTH pods (A publishes on each of
//! its two connections).
//!
//! Phases, run SEQUENTIALLY inside ONE test fn:
//!
//! (a) MIXED: audio and video forward each to its own kind's slots only;
//! (b) LATE SUBSCRIBER: C's video edge is installed while A is mid-group — C's
//!     first frame on every stream is a group start (never mid-group);
//! (c) SERVER VIDEO MUTE: A's video DROP_AT_INGRESS, the patched publisher
//!     keeps sending and MH stops none of its streams before the group's end;
//!     A's audio forwards; the mute is then lifted under the SAME publishers —
//!     no group MH READ while muted ever reaches a receiver, and each
//!     receiver's first video frame is a group START (never the middle of the
//!     group that was open when the mute lifted);
//! (d) TRANSPORT MISMATCH: A labels its uni streams with the AUDIO (DATAGRAM)
//!     send id — MH stops A's own streams (STOP_SENDING) and nothing lands;
//! (e) PAUSED: A's video PAUSED (client mute) still forwards;
//! (f) BACKLOG: B's readers are HELD until C — same publisher, same handler —
//!     has finished a group carrying more bytes than a held destination can
//!     absorb (the deployed backlog cap plus both flow-control windows); B,
//!     once released, finds a group RESET and resumes at a LATER one, while C
//!     receives every group, contiguous, finished, never reset — and B's
//!     audio keeps arriving while its video is held.
//!
//! # Evidence (crates/env-tests/README.md evidence rule)
//!
//! PRIMARY is per entity: what B's and C's OWN connections receive — each
//! downlink stream's frames (slot, key-id sender, group start, GoP) and how it
//! ended (FIN / RESET) — and, in (d), what A's OWN publishers observe (MH
//! stopping their streams). Phases (d) and (e) read NO counter: a drop or
//! arrival counter is process-wide, so it is not evidence about this meeting.
//! So the (d) absence at B and C is ordered by traffic, never by a counter or
//! a quiet interval: every mislabelled group stream A opened was STOPPED by MH
//! (one `StreamStoppedByPeer` per group start, on each publisher), and only
//! then does A send a correctly-labelled CONTROL run on the same connections.
//! Each receiver must end exactly the control's streams — its groups, its
//! frame count — with nothing else reported before the last of them. What MH
//! COUNTED in (d) and (e) (`transport_mismatch` per stream, paused-source
//! arrivals) is proven in-process:
//! `crates/mh-service/tests/media_stream_forward_integration.rs::stream_path_attribution_rows`
//! and
//! `media_attribution_integration.rs::a_paused_stream_forwards_and_is_counted_as_a_paused_arrival`.
//! Phase (f) reads no counter either: B is released on what C's own
//! connection received, and the reset is what B's own streams report (that MH
//! counted it as `subscriber_backlog` is proven in-process:
//! `crates/mh-service/tests/media_stream_abandonment_integration.rs`).
//! Phase (c) reads no counter either, and BOTH ends of its absence are
//! ordered by what this test's own connections observe, never by elapsed time.
//!
//! * Start — which groups were muted. MH reads each uni stream in its own
//!   task, so nothing A sends afterwards (audio, a later stream) orders
//!   against MH's read of a muted group's start, and a FIN's acknowledgement
//!   is only transport receipt. The muted publishers therefore end each group
//!   with [`GroupEnd::ReadProof`]: one frame of a different label, at which MH
//!   — reading the stream in order — stops it. That STOP_SENDING, on A's own
//!   stream, proves MH read every frame of that group before it, the group
//!   start included; and the mute is lifted only after it, so each such group
//!   was read UNDER the mute. Those are the groups that must not arrive. (It
//!   is also the in-env evidence that MH kept READING a muted stream: a stream
//!   MH had stopped or abandoned earlier reports a stop before its label
//!   change, which is asserted absent.)
//! * The BOUNDARY group — the one still open when the mute lifts — is
//!   deliberately NOT in that set: nothing A can observe says whether MH read
//!   its start before or after the unmute applied, and both are correct MH
//!   behaviour (dropped; or forwarded from its start). What is asserted about
//!   it is the part that holds either way: a receiver's first frame after the
//!   unmute is a group START, never that group's middle.
//! * End — the same publishers keep sending across the unmute, and every
//!   receiver must end the last group they sent after it. Everything a
//!   receiver reported from the mute to that stream end is checked.
//!
//! So (c) claims: no group MH read in full while muted is delivered, and
//! delivery resumes at a group start. That each muted frame was COUNTED
//! `server_muted` is proven in-process:
//! `crates/mh-service/tests/media_stream_forward_integration.rs::stream_path_attribution_rows`
//! (the uni-stream path: `server_muted` per frame, the stream kept reading,
//! the lifted mute resuming at the next group start) and
//! `media_attribution_integration.rs::a_relabelled_frame_while_video_is_server_muted_reaches_audio_slots_only`.
//! The story-2 audio suites are untouched by this file.
//!
//! No wall-clock pass condition anywhere: every bound below is a FAILURE
//! bound or a send cadence.
//!
//! # Edge sum (README per-file edge-sum header rule)
//!
//! One test fn; P = 3 participants, each with N = 2 audio slots and at most
//! M = 1 video slot: 3 x (2 + 1) = 9 (planned at most 30).
//!
//! Edge-sum (concurrent Σ P×(N+M)): 9

#![cfg(feature = "flows")]

use env_tests::cluster::ClusterConnection;
use env_tests::fixtures::injection::{
    self, assert_mc_programmed_a_carrying_pod, injectable_handlers, install_all, Injection,
};
use env_tests::fixtures::media::{audio_datagram, AUDIO_SEND_ID, VIDEO_SEND_ID};
use env_tests::fixtures::metrics::gauge_by_pods;
use env_tests::fixtures::mh_grpc::{self, ReleaseOnDrop};
use env_tests::fixtures::participant::{self, open_sessions, AUDIO};
use env_tests::fixtures::video::{
    GroupEnd, GroupStartSource, PublisherEvent, PublisherMode, ReceivedStream, StreamEnd,
    SubscriberEvent, UplinkLabel, VideoPublisher, VideoPublisherConfig, VideoSubscriber,
    VideoTransport,
};
use env_tests::fixtures::{AuthClient, GcClient, PrometheusClient};
use proto_gen::dark_tower::internal::v1::SourceDisposition;
use proto_gen::dark_tower::signaling::v1::TransportMode;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const MARK_A: u8 = 0xA8;

/// The publisher's frame cadence: a real camera's, on tokio time.
const FRAME_INTERVAL: Duration = Duration::from_millis(20);
/// The fixture-only group cadence (NOT a production keyframe interval).
const GROUP_INTERVAL: Duration = Duration::from_millis(400);
/// Ticks per publishing phase: five groups.
const PHASE_TICKS: u32 = 100;
/// Ticks of the (d) control run: two groups.
const CONTROL_TICKS: u32 = 40;
/// Failure bounds only — never pass conditions.
const PHASE_DEADLINE: Duration = Duration::from_secs(60);
/// How long a subscriber's event channel must stay empty for a drain to end.
/// A drain BOUND, never a pass condition: (c) and (d) conclude no absence from
/// a drain (each is bounded by a later run every receiver must end).
const QUIET: Duration = Duration::from_millis(500);
/// The most one [`drain`] call reads before returning to its caller's
/// deadline check (a drain bound, never a pass condition).
const DRAIN_SLICE: Duration = Duration::from_secs(2);

/// The injected VIDEO slot ids B and C hold for A.
const B_VIDEO_SLOT: u32 = 700;
const C_VIDEO_SLOT: u32 = 701;
const SEQ_A: u32 = 1_400_000;
const _: () = assert!(SEQ_A >= env_tests::fixtures::media::AUDIO_SEQUENCE_CEILING);

/// Group cadence for the backlog row and the late-subscriber row: long groups,
/// so "mid-group" is wide and each backlog group carries the sized byte count
/// at a modest rate.
const BACKLOG_GROUP_INTERVAL: Duration = Duration::from_secs(2);
const BACKLOG_FRAMES_PER_GROUP: u64 = 100;

/// Every subscriber drain in this file: the shared fixture drain at this
/// file's bounds.
async fn drain(sub: &mut VideoSubscriber) -> Vec<SubscriberEvent> {
    sub.drain(QUIET, DRAIN_SLICE).await
}

fn ended(events: &[SubscriberEvent]) -> Vec<ReceivedStream> {
    events
        .iter()
        .filter_map(|e| match e {
            SubscriberEvent::StreamEnded { report, .. } => Some(report.clone()),
            _ => None,
        })
        .collect()
}

/// Wait until `sub` has reported at least `n` ended streams, accumulating
/// every event; the deadline is a FAILURE.
async fn until_streams(
    phase: &str,
    who: &str,
    sub: &mut VideoSubscriber,
    seen: &mut Vec<SubscriberEvent>,
    n: usize,
) {
    let deadline = Instant::now() + PHASE_DEADLINE;
    while ended(seen).len() < n {
        assert!(
            Instant::now() < deadline,
            "VIDEO-NOT-OBSERVED: {phase}: {who} reported {} ended video streams within \
             {PHASE_DEADLINE:?}, expected at least {n}. Check mh_media_group_starts_total and \
             mh_media_frames_dropped_total on both pods.",
            ended(seen).len()
        );
        seen.extend(drain(sub).await);
    }
}

/// Wait until `sub` has reported the END of the stream carrying group `gop`
/// (a stream whose first frame carries that GoP counter), accumulating every
/// event; the deadline is a FAILURE. A traffic bound: everything `sub`
/// reported before that end is in `seen`.
async fn until_group_ended(
    phase: &str,
    who: &str,
    sub: &mut VideoSubscriber,
    seen: &mut Vec<SubscriberEvent>,
    gop: u32,
) {
    let deadline = Instant::now() + PHASE_DEADLINE;
    while !ended(seen)
        .iter()
        .any(|s| s.frames.first().map(|f| f.gop_counter) == Some(gop))
    {
        assert!(
            Instant::now() < deadline,
            "VIDEO-NOT-OBSERVED: {phase}: {who} did not end the stream of the group the \
             publisher sent last within {PHASE_DEADLINE:?} ({} stream(s) ended).",
            ended(seen).len()
        );
        seen.extend(drain(sub).await);
    }
}

/// The GoP counters of the groups `publisher` has started, in order.
fn groups_started(publisher: &VideoPublisher<wtransport::Connection>) -> Vec<u32> {
    publisher
        .events()
        .iter()
        .filter_map(|e| match e {
            PublisherEvent::GroupStart { gop_counter, .. } => Some(*gop_counter),
            _ => None,
        })
        .collect()
}

/// Drive every publisher concurrently for `ticks` and hand them back with
/// their group streams still OPEN (phase (c) keeps ONE publisher per
/// connection across the unmute, so its GoP counter never restarts).
async fn run_all(
    publishers: Vec<VideoPublisher<wtransport::Connection>>,
    ticks: u32,
) -> Vec<VideoPublisher<wtransport::Connection>> {
    let tasks: Vec<_> = publishers
        .into_iter()
        .map(|mut publisher| {
            tokio::spawn(async move {
                publisher.run(ticks).await;
                publisher
            })
        })
        .collect();
    let mut out = Vec::new();
    for t in tasks {
        out.push(t.await.expect("a publisher task panicked"));
    }
    out
}

/// Ticks per backlog-row group.
fn group_ticks() -> u32 {
    u32::try_from(BACKLOG_FRAMES_PER_GROUP).expect("a small frame count")
}

/// The group the publisher is inside right now, read off `sub` (the shared
/// fixture helper at this file's bounds).
async fn until_mid_group_frame(phase: &str, who: &str, sub: &mut VideoSubscriber) -> u32 {
    sub.mid_group_counter(&format!("{phase}: {who}"), None, QUIET, PHASE_DEADLINE)
        .await
}

/// Every stream a receiver got for A carries A's frames on `slot` only, opens
/// on a group start, and carries one slot.
fn assert_clean_streams(phase: &str, who: &str, streams: &[ReceivedStream], a: u32, slot: u32) {
    for s in streams {
        assert_eq!(
            s.first_frame_group_start,
            s.frames.first().map(|_| true),
            "{phase}: {who} got a stream that did not open on a group start (never mid-group)"
        );
        assert!(
            !s.slot_changed_within_stream,
            "{phase}: one downlink stream, one slot"
        );
        for f in &s.frames {
            assert_eq!(
                u32::from(f.slot_id),
                slot,
                "{phase}: {who}: video only on its video slot"
            );
            assert_eq!(u32::from(f.key_id_sender), a, "{phase}: {who}: A's video");
        }
    }
}

/// Run one A publisher per connection concurrently for `ticks`, then FIN.
async fn publish(
    a: u32,
    conns: &[wtransport::Connection],
    cfg: impl Fn(VideoPublisherConfig) -> VideoPublisherConfig,
    ticks: u32,
) -> Vec<VideoPublisher<wtransport::Connection>> {
    let mut tasks = Vec::new();
    for conn in conns {
        let config = cfg(VideoPublisherConfig {
            group_start: GroupStartSource::Periodic(GROUP_INTERVAL),
            frame_interval: FRAME_INTERVAL,
            ..VideoPublisherConfig::new(a)
        });
        let conn = conn.clone();
        tasks.push(tokio::spawn(async move {
            let mut publisher = VideoPublisher::new(conn, config);
            publisher.run(ticks).await;
            publisher.finish().await;
            publisher
        }));
    }
    let mut out = Vec::new();
    for t in tasks {
        out.push(t.await.expect("a publisher task panicked"));
    }
    out
}

/// How many group starts and MH stops a publisher logged.
fn groups_and_stops(publisher: &VideoPublisher<wtransport::Connection>) -> (usize, usize) {
    let count =
        |want: fn(&PublisherEvent) -> bool| publisher.events().iter().filter(|e| want(e)).count();
    (
        count(|e| matches!(e, PublisherEvent::GroupStart { .. })),
        count(|e| matches!(e, PublisherEvent::StreamStoppedByPeer)),
    )
}

/// Phase (d)'s publishers: one per A connection, every uni stream labelled
/// with the DATAGRAM audio id, each driven until MH has stopped EVERY group
/// stream it opened (the deadline is a FAILURE). Returns the fewest groups any
/// of them started. One connection after the other: each pod's refusals are
/// its own.
async fn publish_mislabelled_until_all_stopped(a: u32, conns: &[wtransport::Connection]) -> usize {
    let mut fewest = usize::MAX;
    for (pod, conn) in conns.iter().enumerate() {
        let mut publisher = VideoPublisher::new(
            conn.clone(),
            VideoPublisherConfig {
                label: UplinkLabel::Override(AUDIO_SEND_ID),
                transport: VideoTransport::StreamPerGroup,
                group_start: GroupStartSource::Periodic(GROUP_INTERVAL),
                frame_interval: FRAME_INTERVAL,
                ..VideoPublisherConfig::new(a)
            },
        );
        publisher.run(PHASE_TICKS).await;
        // Never `finish`ed: a stopped stream is already gone, and a publisher
        // with no stream would open an undecided one on its next frame.
        // `send_frame` alone never decides a group start (only `run` polls the
        // cadence), so the group count is fixed from here: these ticks only
        // open a group that was decided but not yet sent, and write to the
        // last stream until MH's STOP_SENDING for it is observed.
        let deadline = Instant::now() + PHASE_DEADLINE;
        loop {
            publisher.send_frame().await;
            let (groups, stops) = groups_and_stops(&publisher);
            assert!(
                stops <= groups,
                "VIDEO (d): pod {pod}: {stops} stops for {groups} group streams"
            );
            if stops == groups {
                fewest = fewest.min(groups);
                break;
            }
            assert!(
                Instant::now() < deadline,
                "VIDEO (d): pod {pod}: MH must STOP_SENDING EVERY uni stream labelled with the \
                 DATAGRAM audio id — it stopped {stops} of the {groups} A opened within \
                 {PHASE_DEADLINE:?}"
            );
            tokio::time::sleep(FRAME_INTERVAL).await;
        }
    }
    fewest
}

/// Phase (d)'s traffic bound. `seen` is EVERYTHING `who` reported since the
/// phase began, through the control run's last stream end: it must be the
/// control run and nothing else. A mislabelled stream MH forwarded (to any
/// slot) would be an extra stream index, or extra frames, ahead of that end.
fn assert_only_the_control_run(
    who: &str,
    seen: &[SubscriberEvent],
    control: &VideoPublisher<wtransport::Connection>,
    a: u32,
    slot: u32,
) {
    let (groups, stops) = groups_and_stops(control);
    assert_eq!(
        stops, 0,
        "VIDEO (d): MH stopped a correctly-labelled control stream"
    );
    let mut indices = BTreeSet::new();
    let mut frames = 0_u32;
    for event in seen {
        match event {
            SubscriberEvent::Frame { stream, .. } => {
                indices.insert(*stream);
                frames += 1;
            }
            SubscriberEvent::StreamEnded { stream, .. } => {
                indices.insert(*stream);
            }
            other => panic!("VIDEO (d): {who}: unexpected subscriber event {other:?}"),
        }
    }
    let streams = ended(seen);
    assert_clean_streams("VIDEO (d) CONTROL", who, &streams, a, slot);
    assert!(
        streams.iter().all(|s| s.end == StreamEnd::Finished),
        "VIDEO (d): {who}: every control group ends on a FIN"
    );
    assert_eq!(
        (indices.len(), streams.len(), frames),
        (groups, groups, CONTROL_TICKS),
        "VIDEO (d): {who} must have received exactly the control run (streams seen, streams \
         ended, frames) — anything more is a wrong-transport stream that was delivered"
    );
}

/// A's audio, paced, on every A connection; returns the last sequence.
async fn send_a_audio(conns: &[wtransport::Connection], floor: u32, n: u32) -> u32 {
    let mut tick = tokio::time::interval(FRAME_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    for i in 1..=n {
        tick.tick().await;
        for conn in conns {
            conn.send_datagram(audio_datagram(floor + i, MARK_A))
                .unwrap_or_else(|e| panic!("A could not send audio: {e}"));
        }
    }
    floor + n
}

/// A's audio datagrams `conn` received above `floor`, on which slots.
async fn a_audio_slots(conn: &wtransport::Connection, floor: u32) -> (usize, BTreeSet<u32>) {
    let mut n = 0;
    let mut slots = BTreeSet::new();
    while let Ok(Ok(d)) =
        tokio::time::timeout(Duration::from_millis(50), conn.receive_datagram()).await
    {
        let payload = d.payload();
        let view = media_protocol::codec::decode_datagram(&payload)
            .unwrap_or_else(|_| panic!("a receiver got a malformed datagram"));
        if view.payload().first() == Some(&MARK_A) && view.stream_sequence() > floor {
            n += 1;
            slots.insert(u32::from(view.stream_id()));
        }
    }
    (n, slots)
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn test_stream_per_group_video_forwarding() {
    let cluster = ClusterConnection::new()
        .await
        .expect("PRECONDITION: cluster connection (ENV_TEST_* URLs)");
    let prom = PrometheusClient::new(&cluster.prometheus_base_url);
    // Ends through the Loki-proved end path: fail at once without Loki.
    env_tests::fixtures::loki::require_loki(&cluster).await;
    let window = participant::settle_window(&cluster).await;
    let auth = AuthClient::new(&cluster.ac_base_url);
    let gc = GcClient::new(&cluster.gc_base_url);
    let mut ps = participant::meeting_of(&auth, &gc, "Video Forwarding 38", &["A", "B", "C"]).await;
    let (x, y) = participant::two_offered_handlers("VIDEO", &ps);
    let (a, b, c) = (ps[0].sender_id(), ps[1].sender_id(), ps[2].sender_id());
    let sessions = open_sessions("VIDEO", &ps, &[&x, &y]).await;

    ps[0].declare(&[11, 12], &[]).await;
    ps[1].declare(&[21, 22], &[]).await;
    ps[2].declare(&[31, 32], &[]).await;
    let bound = window + participant::VIEW_MARGIN;
    for (i, others) in [(0, [b, c]), (1, [a, c]), (2, [a, b])] {
        let want: BTreeSet<u32> = others.into_iter().collect();
        ps[i]
            .converge("VIDEO", bound, |v, d| {
                v.is_some_and(|v| {
                    participant::filled_senders(v, AUDIO)
                        .into_iter()
                        .collect::<BTreeSet<_>>()
                        == want
                }) && d.is_some()
            })
            .await;
    }
    let slot = |i: usize, from: u32| ps[i].slot_for(from, AUDIO);

    let handlers = injectable_handlers(&ps[0]).await;
    let token = mh_grpc::mc_service_token(&cluster.ac_base_url).await;
    let cleanup = ReleaseOnDrop::new(token.clone());
    let mut injections = Vec::new();
    for handler in &handlers {
        injections.push(Injection::open(handler, &token, &cleanup, &ps[0], &prom).await);
    }
    assert_mc_programmed_a_carrying_pod(&injections);

    let edges = |with_c_video: bool| {
        let mut e = Vec::new();
        for (i, subscriber) in [(0_usize, a), (1, b), (2, c)] {
            for (ordinal, from) in [a, b, c]
                .into_iter()
                .filter(|s| *s != subscriber)
                .enumerate()
            {
                let ordinal = u32::try_from(ordinal).expect("two sources");
                e.push(injection::declared_edge(
                    (subscriber << 8) | ordinal,
                    subscriber,
                    slot(i, from),
                    from,
                    AUDIO_SEND_ID,
                ));
            }
        }
        e.push(injection::declared_edge(
            (b << 8) | 9,
            b,
            B_VIDEO_SLOT,
            a,
            VIDEO_SEND_ID,
        ));
        if with_c_video {
            e.push(injection::declared_edge(
                (c << 8) | 9,
                c,
                C_VIDEO_SLOT,
                a,
                VIDEO_SEND_ID,
            ));
        }
        e
    };
    let sources = |video: SourceDisposition| {
        vec![
            injection::declared_source(
                a,
                AUDIO_SEND_ID,
                TransportMode::Datagram,
                SourceDisposition::Forward,
            ),
            injection::declared_source(a, VIDEO_SEND_ID, TransportMode::StreamPerGroup, video),
            injection::declared_source(
                b,
                AUDIO_SEND_ID,
                TransportMode::Datagram,
                SourceDisposition::Forward,
            ),
            injection::declared_source(
                c,
                AUDIO_SEND_ID,
                TransportMode::Datagram,
                SourceDisposition::Forward,
            ),
        ]
    };

    let conns = |i: usize| -> Vec<wtransport::Connection> {
        [&x, &y]
            .iter()
            .map(|u| sessions[i][*u].connection().clone())
            .collect()
    };
    let (a_conns, b_conns, c_conns) = (conns(0), conns(1), conns(2));
    let mut b_subs: Vec<VideoSubscriber> = b_conns
        .iter()
        .cloned()
        .map(VideoSubscriber::spawn)
        .collect();
    let mut c_subs: Vec<VideoSubscriber> = c_conns
        .iter()
        .cloned()
        .map(VideoSubscriber::spawn)
        .collect();

    eprintln!("[38] phase (a) MIXED: start");
    // (a) MIXED: audio and video each to their own slots only.
    install_all(
        &mut injections,
        0,
        edges(false),
        sources(SourceDisposition::Forward),
    )
    .await;
    let (_, last_audio) = tokio::join!(
        publish(a, &a_conns, |c| c, PHASE_TICKS),
        send_a_audio(&a_conns, SEQ_A, 50)
    );
    let mut b_seen: Vec<Vec<SubscriberEvent>> = vec![Vec::new(), Vec::new()];
    for (sub, seen) in b_subs.iter_mut().zip(b_seen.iter_mut()) {
        until_streams("VIDEO (a) MIXED", "B", sub, seen, 2).await;
        let streams = ended(seen);
        assert_clean_streams("VIDEO (a) MIXED", "B", &streams, a, B_VIDEO_SLOT);
        assert!(
            streams.iter().all(|s| s.end == StreamEnd::Finished),
            "VIDEO (a): groups end cleanly at a frame boundary"
        );
    }
    for (i, conn) in b_conns.iter().enumerate() {
        let (n, slots) = a_audio_slots(conn, SEQ_A).await;
        assert!(n > 0, "VIDEO (a): B (pod {i}) receives A's audio");
        assert_eq!(
            slots,
            BTreeSet::from([slot(1, a)]),
            "VIDEO (a): A's audio lands on B's audio slot only, never the video slot"
        );
    }
    let _ = last_audio;

    eprintln!("[38] phase (b) LATE: start");
    // (b) LATE SUBSCRIBER: C's video edge goes in while A is mid-group.
    // Long groups (`BACKLOG_GROUP_INTERVAL`), so "mid-group" is wide.
    for sub in &mut b_subs {
        let _ = drain(sub).await;
    }
    let late = {
        let a_conns = a_conns.clone();
        tokio::spawn(async move {
            publish(
                a,
                &a_conns,
                |c| VideoPublisherConfig {
                    group_start: GroupStartSource::Periodic(BACKLOG_GROUP_INTERVAL),
                    ..c
                },
                3 * group_ticks(),
            )
            .await
        })
    };
    // Event-driven, never a sleep: per pod, B's first NON-start frame of this
    // run names the group A is inside; C's edge is installed right after.
    let mut in_flight = Vec::new();
    for sub in &mut b_subs {
        in_flight.push(until_mid_group_frame("VIDEO (b) LATE", "B", sub).await);
    }
    install_all(
        &mut injections,
        1,
        edges(true),
        sources(SourceDisposition::Forward),
    )
    .await;
    let late = late.await.expect("publisher task");
    // C's video events of the (b) run, per pod (C had no video edge before).
    let mut c_seen_b: Vec<Vec<SubscriberEvent>> = vec![Vec::new(), Vec::new()];
    for (pod, sub) in c_subs.iter_mut().enumerate() {
        let seen = &mut c_seen_b[pod];
        until_streams("VIDEO (b) LATE", "C", sub, seen, 1).await;
        let first = seen.iter().find_map(|e| match e {
            SubscriberEvent::Frame {
                first_in_stream,
                frame,
                ..
            } => Some((
                *first_in_stream,
                frame.independently_decodable,
                frame.gop_counter,
            )),
            _ => None,
        });
        let (first_in_stream, group_start, gop) = first.expect("VIDEO (b): C received A's video");
        assert!(
            first_in_stream && group_start,
            "VIDEO (b): C's (pod {pod}) FIRST video frame is a group start — never mid-group"
        );
        assert!(
            gop > in_flight[pod],
            "VIDEO (b): C (pod {pod}) received nothing of the group A was inside when C's edge \
             went in — it starts at a LATER group"
        );
        assert_clean_streams("VIDEO (b) LATE", "C", &ended(seen), a, C_VIDEO_SLOT);
    }
    // Everything of the (b) run is consumed BEFORE (c), by traffic: each
    // receiver has ended the last group that run sent (its publishers have
    // finished). A (b) frame left unread would carry a low GoP counter and
    // FAIL (c)'s muted-range check — never pass it.
    for (pod, publisher) in late.iter().enumerate() {
        let last = *groups_started(publisher)
            .last()
            .expect("VIDEO (b): the publisher started a group");
        let (b_rest, c_rest) = (&mut b_seen[pod], &mut c_seen_b[pod]);
        b_rest.clear(); // (a)'s streams: only the (b) run's are awaited here
        until_group_ended("VIDEO (b) LATE", "B", &mut b_subs[pod], b_rest, last).await;
        until_group_ended("VIDEO (b) LATE", "C", &mut c_subs[pod], c_rest, last).await;
    }

    eprintln!("[38] phase (c) MUTE: start");
    // (c) SERVER VIDEO MUTE, then unmute, under ONE publisher per connection
    // (the GoP counter runs on across the unmute). Module doc "Evidence".
    install_all(
        &mut injections,
        2,
        edges(true),
        sources(SourceDisposition::DropAtIngress),
    )
    .await;
    let muted_publishers: Vec<VideoPublisher<wtransport::Connection>> = a_conns
        .iter()
        .map(|conn| {
            VideoPublisher::new(
                conn.clone(),
                VideoPublisherConfig {
                    mode: PublisherMode::KeepSendingWhileMuted,
                    group_start: GroupStartSource::Periodic(GROUP_INTERVAL),
                    frame_interval: FRAME_INTERVAL,
                    // Each muted group ends on a label change MH must stop it
                    // at, having read all of it (module doc "Evidence").
                    group_end: GroupEnd::ReadProof,
                    ..VideoPublisherConfig::new(a)
                },
            )
        })
        .collect();
    let mut publishers = run_all(muted_publishers, PHASE_TICKS).await;
    // The muted range, per pod: the groups MH provably READ under the mute
    // (its stop at each one's label change, on A's own stream). The group
    // still open here — the boundary group — is not among them.
    let muted: Vec<Vec<u32>> = publishers
        .iter()
        .map(|p| p.groups_read_by_peer().to_vec())
        .collect();
    for (pod, publisher) in publishers.iter().enumerate() {
        let started = groups_started(publisher);
        let (_, stops) = groups_and_stops(publisher);
        assert_eq!(
            stops, 0,
            "VIDEO (c): MH stopped a server-muted publisher's stream (pod {pod}) BEFORE its \
             group's closing label change; a muted stream is kept open and read, so a lifted \
             mute resumes"
        );
        let (_boundary, ended) = started.split_last().expect("the publisher ran");
        assert!(
            !ended.is_empty(),
            "VIDEO (c): positive control — A (pod {pod}) ended no group while muted; an absence \
             with nothing sent would prove nothing"
        );
        assert_eq!(
            muted[pod], ended,
            "VIDEO (c): MH read (and stopped at the closing label change of) every group A \
             ended while muted (pod {pod})"
        );
    }
    // A's audio, sent still under the mute: it forwards while the video does
    // not. (It orders nothing: the muted range above is already fixed by MH's
    // own stops.)
    send_a_audio(&a_conns, SEQ_A + 10_000, 50).await;
    for conn in b_conns.iter().chain(c_conns.iter()) {
        let (n, _) = a_audio_slots(conn, SEQ_A + 10_000).await;
        assert!(
            n > 0,
            "VIDEO (c): A's audio still forwards while its video is muted"
        );
    }
    // UNMUTE (the synchronous echo proves each pod applied it), then the SAME
    // publishers send on: the boundary group's stream is still open, and the
    // cadence starts new groups, which forward. Groups end on a FIN from here.
    install_all(
        &mut injections,
        3,
        edges(true),
        sources(SourceDisposition::Forward),
    )
    .await;
    for publisher in &mut publishers {
        publisher.set_group_end(GroupEnd::Fin);
    }
    let mut publishers = run_all(publishers, CONTROL_TICKS).await;
    for publisher in &mut publishers {
        publisher.finish().await;
    }
    for (pod, publisher) in publishers.iter().enumerate() {
        let newest_muted = *muted[pod].last().expect("checked above");
        let boundary = newest_muted + 1;
        let last = *groups_started(publisher).last().expect("checked above");
        assert!(
            last > boundary,
            "VIDEO (c): A (pod {pod}) started no group after the unmute, so nothing bounds the \
             absence"
        );
        for (who, sub, slot_id) in [
            ("B", &mut b_subs[pod], B_VIDEO_SLOT),
            ("C", &mut c_subs[pod], C_VIDEO_SLOT),
        ] {
            // THE BOUND: the last group A sent after the unmute, ended at this
            // receiver. `seen` is everything it reported since the mute.
            let mut seen = Vec::new();
            until_group_ended("VIDEO (c) UNMUTE", who, sub, &mut seen, last).await;
            let frames: Vec<(bool, &env_tests::fixtures::video::ReceivedFrame)> = seen
                .iter()
                .filter_map(|e| match e {
                    SubscriberEvent::Frame {
                        first_in_stream,
                        frame,
                        ..
                    } => Some((*first_in_stream, frame)),
                    _ => None,
                })
                .collect();
            for (_, frame) in &frames {
                assert!(
                    frame.gop_counter > newest_muted,
                    "VIDEO (c): {who} (pod {pod}) received a frame of a group MH had read to its \
                     end while A's video was DROP_AT_INGRESS — a muted group was delivered"
                );
            }
            let (first_in_stream, first) = frames
                .first()
                .expect("the awaited group's stream ended with a frame");
            assert!(
                *first_in_stream && first.independently_decodable,
                "VIDEO (c): {who} (pod {pod})'s first video frame after the unmute is a group \
                 start — never the middle of the group A was inside when the mute lifted"
            );
            assert_clean_streams("VIDEO (c) UNMUTE", who, &ended(&seen), a, slot_id);
        }
    }

    eprintln!("[38] phase (d) MISMATCH: start");
    // (d) TRANSPORT MISMATCH: uni streams labelled with the DATAGRAM audio id.
    install_all(
        &mut injections,
        4,
        edges(true),
        sources(SourceDisposition::Forward),
    )
    .await;
    // Per entity: MH stopped EVERY wrong-transport stream each publisher
    // opened, so each was refused before the control run below is sent.
    let mislabelled = publish_mislabelled_until_all_stopped(a, &a_conns).await;
    assert!(
        mislabelled > 0,
        "VIDEO (d): positive control — A opened a mislabelled stream on every pod (an absence \
         with nothing sent would prove nothing)"
    );
    // The bound is traffic, not time: a correctly-labelled run sent AFTER the
    // last stop, on the same connections, which every receiver must end — and
    // which must be all it has reported since the phase began.
    let control = publish(a, &a_conns, |c| c, CONTROL_TICKS).await;
    for (who, subs, slot_id) in [
        ("B", &mut b_subs, B_VIDEO_SLOT),
        ("C", &mut c_subs, C_VIDEO_SLOT),
    ] {
        for (sub, control) in subs.iter_mut().zip(&control) {
            let (groups, _) = groups_and_stops(control);
            let mut seen = Vec::new();
            until_streams("VIDEO (d) CONTROL", who, sub, &mut seen, groups).await;
            assert_only_the_control_run(who, &seen, control, a, slot_id);
        }
    }

    eprintln!("[38] phase (e) PAUSED: start");
    // (e) PAUSED: client-muted video still forwards.
    install_all(
        &mut injections,
        5,
        edges(true),
        sources(SourceDisposition::Paused),
    )
    .await;
    publish(a, &a_conns, |c| c, PHASE_TICKS).await;
    for (who, subs, slot_id) in [
        ("B", &mut b_subs, B_VIDEO_SLOT),
        ("C", &mut c_subs, C_VIDEO_SLOT),
    ] {
        for sub in subs.iter_mut() {
            let mut seen = Vec::new();
            until_streams("VIDEO (e) PAUSED", who, sub, &mut seen, 1).await;
            assert_clean_streams("VIDEO (e) PAUSED", who, &ended(&seen), a, slot_id);
        }
    }

    eprintln!("[38] phase (f) BACKLOG: start");
    // (f) BACKLOG: B HELD; C normal.
    install_all(
        &mut injections,
        6,
        edges(true),
        sources(SourceDisposition::Forward),
    )
    .await;
    // Read from EACH live MH pod, never a terminated predecessor's series
    // (which after a roll still carries the OLD cap), and they must all agree:
    // the cap comes from one ConfigMap, so a disagreement is a pod that
    // predates the config — never resolved by taking the larger.
    let backlog_gauge = gauge_by_pods(
        &prom,
        "mh_media_egress_stream_backlog_limit_bytes",
        &mh_grpc::pins(&handlers),
        env_tests::fixtures::metrics::PINNED_METRIC_BOUND,
    )
    .await;
    let mut caps: Vec<f64> = backlog_gauge.values().copied().collect();
    caps.sort_by(f64::total_cmp);
    caps.dedup();
    assert!(
        caps.len() == 1,
        "PRECONDITION: the live MH pods publish different backlog caps {backlog_gauge:?}: one \
         predates the config; {}",
        env_tests::fixtures::kube::REDEPLOY_HINT
    );
    let backlog = caps[0];
    assert!(
        backlog > 0.0,
        "PRECONDITION: the deployed backlog cap must be published"
    );
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let backlog = backlog as u64;
    let payload_len =
        env_tests::fixtures::video::backlog::backlog_payload_len(backlog, BACKLOG_FRAMES_PER_GROUP);
    // What a held destination can absorb of one stream before MH's cap trips
    // (derived from the deployed cap just read, never a literal).
    let absorbable = env_tests::fixtures::video::backlog::absorbable_bytes(backlog);
    for sub in &mut b_subs {
        let _ = drain(sub).await;
    }
    for sub in &mut c_subs {
        let _ = drain(sub).await;
    }
    drop(b_subs);
    let mut b_held: Vec<VideoSubscriber> = b_conns
        .iter()
        .cloned()
        .map(VideoSubscriber::spawn_held)
        .collect();
    let backlog_cfg = move |c: VideoPublisherConfig| VideoPublisherConfig {
        group_start: GroupStartSource::Periodic(BACKLOG_GROUP_INTERVAL),
        payload_len,
        ..c
    };
    // ONE publisher run spanning held -> released (its GoP counter never
    // restarts), group by group until told to stop.
    let stop = Arc::new(AtomicBool::new(false));
    let mut runs = Vec::new();
    for conn in &a_conns {
        let (conn, stop) = (conn.clone(), Arc::clone(&stop));
        let cfg = backlog_cfg(VideoPublisherConfig {
            frame_interval: FRAME_INTERVAL,
            ..VideoPublisherConfig::new(a)
        });
        runs.push(tokio::spawn(async move {
            let mut publisher = VideoPublisher::new(conn, cfg);
            while !stop.load(Ordering::Acquire) {
                publisher.run(group_ticks()).await;
            }
            publisher.finish().await;
            publisher
        }));
    }
    eprintln!("[38] phase (f): publishers running, B held");
    send_a_audio(&a_conns, SEQ_A + 20_000, 50).await;
    for (i, conn) in b_conns.iter().enumerate() {
        let (n, _) = a_audio_slots(conn, SEQ_A + 20_000).await;
        assert!(
            n > 0,
            "VIDEO (f): B (pod {i})'s AUDIO keeps arriving while its video is held"
        );
    }
    // Release B only once C — fed the SAME frames by the same handler — has
    // FINISHED a group carrying more than a held destination can absorb: MH
    // was by then handed more of that group for B than B's windows plus the
    // cap hold, so it has abandoned it there. What C received on its own
    // connection is the ordering; the reset itself is asserted below on what
    // B's own streams report once released.
    let mut c_seen_f: Vec<Vec<SubscriberEvent>> = vec![Vec::new(), Vec::new()];
    for (pod, (sub, seen)) in c_subs.iter_mut().zip(c_seen_f.iter_mut()).enumerate() {
        let deadline = Instant::now() + PHASE_DEADLINE;
        while !ended(seen).iter().any(|s| {
            s.end == StreamEnd::Finished && s.frames.len() as u64 * payload_len as u64 > absorbable
        }) {
            assert!(
                Instant::now() < deadline,
                "VIDEO-NOT-OBSERVED: VIDEO (f): C (pod {pod}) finished no group of more than \
                 {absorbable} B ({payload_len} B per frame) within {PHASE_DEADLINE:?} while B was \
                 held; {} stream(s) ended",
                ended(seen).len()
            );
            seen.extend(drain(sub).await);
        }
    }
    eprintln!("[38] phase (f): C finished a group past what held B can absorb; releasing B");
    for sub in &b_held {
        sub.release();
    }
    // Event-driven stop: once each released B has finished two groups.
    let mut b_seen_f: Vec<Vec<SubscriberEvent>> = vec![Vec::new(), Vec::new()];
    for (sub, seen) in b_held.iter_mut().zip(b_seen_f.iter_mut()) {
        let deadline = Instant::now() + PHASE_DEADLINE;
        while ended(seen)
            .iter()
            .filter(|s| s.end == StreamEnd::Finished)
            .count()
            < 2
        {
            assert!(
                Instant::now() < deadline,
                "VIDEO-NOT-OBSERVED: VIDEO (f): a released B finished fewer than two groups"
            );
            seen.extend(drain(sub).await);
        }
    }
    eprintln!("[38] phase (f): released B finished two groups; stopping publishers");
    stop.store(true, Ordering::Release);
    let mut publishers = Vec::new();
    for run in runs {
        publishers.push(run.await.expect("a publisher task panicked"));
    }

    eprintln!("[38] phase (f): publishers stopped; checking evidence");
    for pod in 0..publishers.len() {
        let sent: BTreeSet<u32> = publishers[pod]
            .events()
            .iter()
            .filter_map(|e| match e {
                PublisherEvent::GroupStart { gop_counter, .. } => Some(*gop_counter),
                _ => None,
            })
            .collect();
        // C: every group the publisher sent, contiguous, all finished.
        let mut c_seen = std::mem::take(&mut c_seen_f[pod]);
        let deadline = Instant::now() + PHASE_DEADLINE;
        while ended(&c_seen).len() < sent.len() {
            assert!(
                Instant::now() < deadline,
                "VIDEO-NOT-OBSERVED: VIDEO (f): C (pod {pod}) did not receive every group"
            );
            c_seen.extend(drain(&mut c_subs[pod]).await);
        }
        let c_streams = ended(&c_seen);
        assert!(
            c_streams.iter().all(|s| s.end == StreamEnd::Finished),
            "VIDEO (f): C (pod {pod}) is unaffected by B — never reset"
        );
        let c_gops: BTreeSet<u32> = c_streams
            .iter()
            .filter_map(|s| s.frames.first().map(|f| f.gop_counter))
            .collect();
        assert_eq!(
            c_gops, sent,
            "VIDEO (f): C (pod {pod}) receives every group A sent"
        );
        assert_clean_streams("VIDEO (f) BACKLOG", "C", &c_streams, a, C_VIDEO_SLOT);

        // B: reset while held; resumed at a LATER group, never mid-group.
        b_seen_f[pod].extend(drain(&mut b_held[pod]).await);
        let b_streams = ended(&b_seen_f[pod]);
        assert!(
            b_streams.iter().any(|s| s.end == StreamEnd::Reset),
            "VIDEO (f): B (pod {pod}) was reset past its backlog cap"
        );
        let b_finished: Vec<&ReceivedStream> = b_streams
            .iter()
            .filter(|s| s.end == StreamEnd::Finished)
            .collect();
        let b_gops: BTreeSet<u32> = b_finished
            .iter()
            .filter_map(|s| s.frames.first().map(|f| f.gop_counter))
            .collect();
        assert!(
            b_gops.is_subset(&c_gops),
            "VIDEO (f): B (pod {pod}) only got groups A sent"
        );
        let missing: BTreeSet<u32> = c_gops.difference(&b_gops).copied().collect();
        let (Some(&last_missing), Some(&first_resumed)) = (missing.last(), b_gops.first()) else {
            panic!("VIDEO (f): B (pod {pod}) must miss the abandoned group and resume after it");
        };
        assert!(
            first_resumed > last_missing,
            "VIDEO (f): B (pod {pod}) resumes at a group LATER than every one it missed"
        );
        assert!(
            b_finished
                .iter()
                .all(|s| s.first_frame_group_start == Some(true)),
            "VIDEO (f): B (pod {pod}) resumes on a group start"
        );
    }

    eprintln!("[38] phase CLEANUP: start");
    // CLEANUP: release PROVED before any session closes, then every
    // participant leaves and THIS meeting is proved ended on MC.
    injection::release_and_end_meeting("VIDEO CLEANUP", injections, &cleanup, &cluster, &prom, ps)
        .await;
    drop(b_held);
    drop(c_subs);
    drop(sessions);
}

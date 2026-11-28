//! The keyless video publisher: one uni stream per group (or one datagram per
//! frame), driven by a [`GroupScheduler`], over any [`UplinkTransport`].

use std::time::Duration;
use tokio::time::Instant;

use media_protocol::frame::KEY_ID_BYTES;

use super::encode::{encode_video_frame, VideoFrameSpec};
use super::schedule::{Decision, GroupScheduler, GroupStartSource, PublisherEvent};
use super::transport::{UplinkError, UplinkStream, UplinkTransport};
use crate::fixtures::media::VIDEO_SEND_ID;

/// The uplink relay `stream_id` knob. `Debug` omits the overriding id.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum UplinkLabel {
    /// The send id MC directed for this stream.
    #[default]
    Directed,
    /// Any other id: `AUDIO_SEND_ID` relabels, anything undeclared is unknown.
    Override(u16),
}

impl std::fmt::Debug for UplinkLabel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Directed => f.write_str("Directed"),
            Self::Override(_) => f.write_str("Override(..)"),
        }
    }
}

/// The transport knob.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoTransport {
    /// One unidirectional QUIC stream per group (video's declared transport).
    #[default]
    StreamPerGroup,
    /// One ≤MTU datagram per frame.
    Datagram,
}

/// Whether the publisher honours its directive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PublisherMode {
    /// Sends only while directed ([`VideoPublisher::set_directed`]).
    #[default]
    Compliant,
    /// Ignores withdrawal and mute: the patched client for R-16.
    KeepSendingWhileMuted,
}

/// How the publisher ends a group's uni stream when the next group starts (or
/// at [`VideoPublisher::finish`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GroupEnd {
    /// FIN at the frame boundary: what a real publisher does.
    #[default]
    Fin,
    /// FIXTURE-ONLY: instead of a FIN, write ONE more frame whose uplink label
    /// differs from the stream's own, and wait for MH's STOP_SENDING. MH reads
    /// a stream in order and stops it at a label change (a group is one
    /// source), so the stop is per-stream evidence, on the publisher's own
    /// connection, that MH has READ every frame the publisher wrote before it
    /// — the group start included. A QUIC acknowledgement (what a FIN waits
    /// for) says only that MH's transport received the bytes. The proven
    /// groups are [`VideoPublisher::groups_read_by_peer`].
    ReadProof,
}

/// A publisher's configuration. Build with [`Self::new`] and struct update.
/// `Debug` omits the sender id, send id and label (stream identity, R-30).
#[derive(Clone, Copy)]
pub struct VideoPublisherConfig {
    /// Meeting-scoped sender id (`JoinResponse.sender_id`), for the key id.
    pub sender_id: u16,
    /// The send id MC directed for this stream (default [`VIDEO_SEND_ID`]).
    pub directed_send_id: u16,
    /// What starts groups after the first.
    pub group_start: GroupStartSource,
    /// The uplink relay label.
    pub label: UplinkLabel,
    /// Stream-per-group or datagram.
    pub transport: VideoTransport,
    /// Compliant or patched.
    pub mode: PublisherMode,
    /// Frame cadence on tokio time.
    pub frame_interval: Duration,
    /// Payload bytes per frame (at least `KEY_ID_BYTES`).
    pub payload_len: usize,
    /// How a group's stream is ended (default [`GroupEnd::Fin`]).
    pub group_end: GroupEnd,
}

impl std::fmt::Debug for VideoPublisherConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VideoPublisherConfig")
            .field("group_start", &self.group_start)
            .field("transport", &self.transport)
            .field("mode", &self.mode)
            .field("frame_interval", &self.frame_interval)
            .finish_non_exhaustive()
    }
}

impl VideoPublisherConfig {
    /// Default knobs for `sender_id` (a `JoinResponse.sender_id`).
    ///
    /// # Panics
    ///
    /// If `sender_id` does not fit the key id's 16-bit field (never masked).
    #[must_use]
    pub fn new(sender_id: u32) -> Self {
        Self {
            sender_id: u16::try_from(sender_id)
                .expect("sender_id must fit the key id's 16-bit sender field"),
            directed_send_id: VIDEO_SEND_ID,
            group_start: GroupStartSource::None,
            label: UplinkLabel::Directed,
            transport: VideoTransport::StreamPerGroup,
            mode: PublisherMode::Compliant,
            frame_interval: Duration::from_millis(20),
            payload_len: 200,
            group_end: GroupEnd::Fin,
        }
    }

    fn validate(&self) {
        assert!(self.sender_id != 0, "sender id 0 never names a sender");
        assert!(
            self.payload_len >= KEY_ID_BYTES,
            "video publisher payload_len must hold at least the key id"
        );
    }
}

/// Failure bound on MH's STOP_SENDING for a [`GroupEnd::ReadProof`] frame
/// (never a pass condition).
const READ_PROOF_BOUND: Duration = Duration::from_secs(30);

/// What one frame tick did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameOutcome {
    /// A frame went out.
    Sent {
        /// Whether it started a group.
        group_start: bool,
    },
    /// Compliant and not directed: nothing sent.
    NotDirected,
    /// The publisher has stopped (the counter is exhausted).
    Stopped,
    /// MH stopped the group stream (STOP_SENDING) on this write: the frame was
    /// not delivered, the stream is dropped, and frames are withheld until the
    /// next decided group start (the periodic cadence or a resume).
    StoppedByPeer,
    /// Withheld: the last group stream was stopped by MH and no new group has
    /// been decided yet (never a mid-group frame on a fresh stream).
    AwaitingGroupStart,
}

/// The keyless video publisher.
pub struct VideoPublisher<T: UplinkTransport> {
    cfg: VideoPublisherConfig,
    transport: T,
    sched: GroupScheduler,
    stream: Option<T::Stream>,
    /// The group the open stream carries.
    stream_group: Option<u32>,
    /// Groups whose stream ended in a [`GroupEnd::ReadProof`] stop.
    read_by_peer: Vec<u32>,
    /// A decided group start whose first frame has not gone out yet.
    pending_group: bool,
    seq: u32,
    directed: bool,
    stopped: bool,
    /// The group stream was stopped by MH; withhold until a group start.
    awaiting_group: bool,
    /// A compliant publisher was withdrawn after starting: its next frame
    /// starts a new group (a resume).
    resume_pending: bool,
}

impl<T: UplinkTransport> VideoPublisher<T> {
    /// A publisher over `transport`, directed from the start.
    ///
    /// # Panics
    ///
    /// On an invalid configuration.
    pub fn new(transport: T, cfg: VideoPublisherConfig) -> Self {
        cfg.validate();
        Self {
            sched: GroupScheduler::new(cfg.group_start),
            cfg,
            transport,
            stream: None,
            stream_group: None,
            read_by_peer: Vec::new(),
            pending_group: false,
            seq: 0,
            directed: true,
            stopped: false,
            awaiting_group: false,
            resume_pending: false,
        }
    }

    /// What the publisher's directive says now (withdrawal or mute stops the
    /// camera). A COMPLIANT publisher:
    /// * on withdrawal finishes the current group stream at the frame boundary;
    /// * on re-direction starts a NEW group with the next counter
    ///   ([`GroupStartCause::Resume`](super::schedule::GroupStartCause::Resume)),
    ///   never resuming mid-group — MH forwards a paused or waiting source from
    ///   the next group start.
    ///
    /// The patched `KeepSendingWhileMuted` publisher ignores all of this.
    pub async fn set_directed(&mut self, directed: bool) {
        let was = self.directed;
        self.directed = directed;
        if self.cfg.mode != PublisherMode::Compliant {
            return;
        }
        if was && !directed {
            self.finish_stream().await;
            self.pending_group = false;
            self.resume_pending = self.sched.current().is_some();
        }
    }

    /// End the current group stream as [`GroupEnd`] says. A STOP_SENDING the
    /// publisher did not ask for (on the FIN, or on the read-proof frame's
    /// write) is recorded, not fatal (the stream is gone either way).
    async fn finish_stream(&mut self) {
        let Some(mut s) = self.stream.take() else {
            return;
        };
        let group = self.stream_group.take();
        let ended = match self.cfg.group_end {
            GroupEnd::Fin => s.finish().await,
            GroupEnd::ReadProof => {
                let group = group.expect("an open stream carries a group");
                self.seq = self.seq.wrapping_add(1);
                let frame = encode_video_frame(&VideoFrameSpec {
                    sender_id: self.cfg.sender_id,
                    key_id_stream: self.cfg.directed_send_id,
                    // Any label but the stream's own.
                    label: !self.label(),
                    stream_sequence: self.seq,
                    gop_counter: group,
                    group_start: false,
                    payload_len: self.cfg.payload_len,
                });
                match s.write_all(&frame).await {
                    // Stopped BEFORE the label change: not a proof.
                    Err(e) => Err(e),
                    Ok(()) => match tokio::time::timeout(READ_PROOF_BOUND, s.stopped()).await {
                        Ok(Ok(_code)) => {
                            self.read_by_peer.push(group);
                            return;
                        }
                        Ok(Err(e)) => Err(e),
                        Err(_) => panic!(
                            "video publisher: the peer did not stop a group stream within \
                             {READ_PROOF_BOUND:?} of a frame whose label differs from the \
                             stream's first (MH stops a stream at a label change)"
                        ),
                    },
                }
            }
        };
        match ended {
            Ok(()) => {}
            Err(UplinkError::Stopped(_)) => self.sched.record_stopped_by_peer(),
            Err(UplinkError::Other(e)) => panic!("video publisher: ending a group failed: {e}"),
        }
    }

    /// Change how the following group streams end (the open one included).
    pub fn set_group_end(&mut self, group_end: GroupEnd) {
        self.cfg.group_end = group_end;
    }

    /// The GoP counters of the groups whose stream ended in a
    /// [`GroupEnd::ReadProof`] stop, in order: MH read every frame of each.
    #[must_use]
    pub fn groups_read_by_peer(&self) -> &[u32] {
        &self.read_by_peer
    }

    /// MH stopped the stream under a write: record it, drop the stream, and
    /// withhold frames until the next group start.
    fn stopped_by_peer(&mut self) -> FrameOutcome {
        self.sched.record_stopped_by_peer();
        self.stream = None;
        self.stream_group = None;
        self.awaiting_group = true;
        FrameOutcome::StoppedByPeer
    }

    /// The ordered group-start log.
    #[must_use]
    pub fn events(&self) -> &[PublisherEvent] {
        self.sched.events()
    }

    /// Whether the publisher has stopped.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.stopped
    }

    /// The transport, e.g. to read a recorder.
    pub fn transport(&self) -> &T {
        &self.transport
    }

    fn label(&self) -> u16 {
        match self.cfg.label {
            UplinkLabel::Directed => self.cfg.directed_send_id,
            UplinkLabel::Override(id) => id,
        }
    }

    fn apply(&mut self, decision: Option<Decision>) {
        match decision {
            Some(Decision::GroupStart { .. }) => self.pending_group = true,
            Some(Decision::Exhausted) => self.stopped = true,
            None => {}
        }
    }

    /// Fire whatever the scheduler has due now (the periodic cadence).
    pub fn poll(&mut self) {
        let d = self.sched.poll(Instant::now());
        self.apply(d);
    }

    /// Send one frame (one tick), starting the first group if needed and
    /// rolling the stream over on a decided group start.
    ///
    /// # Panics
    ///
    /// On a transport failure, or a datagram larger than the peer accepts.
    pub async fn send_frame(&mut self) -> FrameOutcome {
        if self.stopped {
            return FrameOutcome::Stopped;
        }
        if self.cfg.mode == PublisherMode::Compliant && !self.directed {
            return FrameOutcome::NotDirected;
        }
        if self.sched.current().is_none() {
            let d = self.sched.start(Instant::now());
            self.apply(d);
        }
        if std::mem::take(&mut self.resume_pending) {
            let d = self.sched.resume(Instant::now());
            self.apply(d);
        }
        if self.stopped {
            return FrameOutcome::Stopped;
        }
        if self.awaiting_group {
            if !self.pending_group {
                return FrameOutcome::AwaitingGroupStart;
            }
            self.awaiting_group = false;
        }
        let group_start = std::mem::take(&mut self.pending_group);
        let gop_counter = self.sched.current().expect("a group has started");
        self.seq = self.seq.wrapping_add(1);
        let bytes = encode_video_frame(&VideoFrameSpec {
            sender_id: self.cfg.sender_id,
            key_id_stream: self.cfg.directed_send_id,
            label: self.label(),
            stream_sequence: self.seq,
            gop_counter,
            group_start,
            payload_len: self.cfg.payload_len,
        });

        if self.cfg.transport == VideoTransport::Datagram {
            let max = self
                .transport
                .max_datagram_size()
                .expect("video publisher: the peer accepts no datagrams");
            assert!(
                bytes.len() <= max,
                "video publisher: a frame does not fit one datagram (never truncated or split); \
                 lower payload_len"
            );
            self.transport
                .send_datagram(bytes)
                .unwrap_or_else(|e| panic!("video publisher: datagram send failed: {e}"));
            return FrameOutcome::Sent { group_start };
        }

        if group_start || self.stream.is_none() {
            self.finish_stream().await;
            self.stream =
                Some(self.transport.open_uni().await.unwrap_or_else(|e| {
                    panic!("video publisher: opening a group stream failed: {e}")
                }));
            self.stream_group = Some(gop_counter);
        }
        let stream = self.stream.as_mut().expect("a group stream is open");

        match stream.write_all(&bytes).await {
            Ok(()) => {}
            Err(UplinkError::Stopped(_)) => return self.stopped_by_peer(),
            Err(UplinkError::Other(e)) => panic!("video publisher: frame write failed: {e}"),
        }
        FrameOutcome::Sent { group_start }
    }

    /// Run `ticks` frame ticks at `frame_interval` on tokio time, firing
    /// scheduler deadlines between ticks. Returns early if the publisher
    /// stops. The current group's stream stays OPEN afterwards (call
    /// [`Self::finish`] to end it).
    pub async fn run(&mut self, ticks: u32) {
        let mut tick = tokio::time::interval(self.cfg.frame_interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut done = 0;
        while done < ticks && !self.stopped {
            let deadline = self.sched.next_deadline();
            tokio::select! {
                // Deadlines first, then the tick: deterministic under paused
                // time when they coincide.
                biased;
                () = sleep_until_opt(deadline) => self.poll(),
                _ = tick.tick() => {
                    self.send_frame().await;
                    done += 1;
                }
            }
        }
    }

    /// Finish the current group's stream (FIN). A STOP_SENDING is recorded.
    ///
    /// # Panics
    ///
    /// On any other transport failure.
    pub async fn finish(&mut self) {
        self.finish_stream().await;
    }
}

async fn sleep_until_opt(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::media::AUDIO_SEND_ID;
    use crate::fixtures::video::reader::StreamFrameReader;
    use crate::fixtures::video::schedule::GroupStartCause;
    use crate::fixtures::video::transport::memory::{MemoryTransport, Wire};
    use media_protocol::codec::decode_datagram;

    fn publisher(cfg: VideoPublisherConfig) -> VideoPublisher<MemoryTransport> {
        VideoPublisher::new(MemoryTransport::new(Some(1200)), cfg)
    }

    fn opened(t: &MemoryTransport) -> Vec<usize> {
        t.wire()
            .into_iter()
            .filter_map(|w| match w {
                Wire::Opened(id) => Some(id),
                _ => None,
            })
            .collect()
    }

    fn parse(t: &MemoryTransport, id: usize) -> crate::fixtures::video::ReceivedStream {
        let mut r = StreamFrameReader::new();
        r.feed(&t.stream_bytes(id)).expect("publisher bytes decode");
        r.finish(false)
    }

    #[tokio::test(start_paused = true)]
    async fn default_publisher_sends_one_group_on_one_open_stream() {
        let mut p = publisher(VideoPublisherConfig::new(0x8001));
        p.run(10).await;
        let t = p.transport().clone();
        assert_eq!(opened(&t), vec![1], "None: one group, one stream");
        let s = parse(&t, 1);
        assert_eq!(s.frames.len(), 10);
        assert_eq!(s.first_frame_group_start, Some(true));
        assert!(s.frames[1..].iter().all(|f| !f.independently_decodable));
        assert!(s
            .frames
            .iter()
            .all(|f| f.gop_counter == 0 && f.slot_id == VIDEO_SEND_ID));
        assert!(s.frames.iter().all(|f| f.key_id_sender == 0x8001));
        assert!(
            !t.wire().contains(&Wire::Finished(1)),
            "the group stays open"
        );
        p.finish().await;
        assert!(p.transport().wire().contains(&Wire::Finished(1)));
    }

    #[tokio::test(start_paused = true)]
    async fn periodic_rolls_a_group_every_interval_on_paused_time() {
        let mut p = publisher(VideoPublisherConfig {
            group_start: GroupStartSource::Periodic(Duration::from_millis(100)),
            ..VideoPublisherConfig::new(3)
        });
        // 20 ms frames for 300 ms of ticks: group starts at 0, 100, 200 ms.
        p.run(15).await;
        let causes: Vec<_> = p
            .events()
            .iter()
            .filter_map(|e| match e {
                PublisherEvent::GroupStart { cause, .. } => Some(*cause),
                _ => None,
            })
            .collect();
        assert_eq!(
            causes,
            vec![
                GroupStartCause::StreamStart,
                GroupStartCause::Periodic,
                GroupStartCause::Periodic
            ]
        );
        let t = p.transport().clone();
        assert_eq!(opened(&t), vec![1, 2, 3]);
        for id in [1, 2, 3] {
            let s = parse(&t, id);
            assert_eq!(
                s.first_frame_group_start,
                Some(true),
                "stream {id} starts at a group"
            );
            assert_eq!(
                s.frames
                    .iter()
                    .filter(|f| f.independently_decodable)
                    .count(),
                1
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_label_knob_relabels_without_touching_the_key_id_stream() {
        let mut p = publisher(VideoPublisherConfig {
            label: UplinkLabel::Override(AUDIO_SEND_ID),
            transport: VideoTransport::Datagram,
            ..VideoPublisherConfig::new(0x0102)
        });
        p.run(3).await;
        let grams: Vec<_> = p
            .transport()
            .wire()
            .into_iter()
            .filter_map(|w| match w {
                Wire::Datagram(b) => Some(b),
                _ => None,
            })
            .collect();
        assert_eq!(grams.len(), 3);
        assert!(
            opened(p.transport()).is_empty(),
            "datagram transport opens no stream"
        );
        for (i, g) in grams.iter().enumerate() {
            let v = decode_datagram(g).expect("each frame is one datagram");
            assert_eq!(v.stream_id(), AUDIO_SEND_ID, "relabelled to the audio id");
            assert_eq!(
                v.payload()[2],
                1,
                "key-id stream stays the directed video id"
            );
            assert_eq!(v.flags().independently_decodable, i == 0);
        }
    }

    #[tokio::test(start_paused = true)]
    #[should_panic(expected = "does not fit one datagram")]
    async fn an_oversized_datagram_fails_loudly() {
        let mut p = VideoPublisher::new(
            MemoryTransport::new(Some(100)),
            VideoPublisherConfig {
                transport: VideoTransport::Datagram,
                ..VideoPublisherConfig::new(1)
            },
        );
        p.send_frame().await;
    }

    #[tokio::test(start_paused = true)]
    async fn compliant_obeys_withdrawal_and_the_patched_client_does_not() {
        let mut c = publisher(VideoPublisherConfig::new(1));
        c.set_directed(false).await;
        assert_eq!(c.send_frame().await, FrameOutcome::NotDirected);
        assert!(
            c.transport().wire().is_empty(),
            "nothing on the wire while withdrawn"
        );
        c.set_directed(true).await;
        assert_eq!(
            c.send_frame().await,
            FrameOutcome::Sent { group_start: true }
        );

        let mut k = publisher(VideoPublisherConfig {
            mode: PublisherMode::KeepSendingWhileMuted,
            ..VideoPublisherConfig::new(1)
        });
        k.set_directed(false).await;
        assert_eq!(
            k.send_frame().await,
            FrameOutcome::Sent { group_start: true }
        );
        assert_eq!(
            k.send_frame().await,
            FrameOutcome::Sent { group_start: false }
        );
    }

    #[test]
    #[should_panic(expected = "16-bit sender field")]
    fn a_sender_id_wider_than_the_key_id_field_is_never_masked() {
        let _ = VideoPublisherConfig::new(0x1_0000);
    }

    #[test]
    #[should_panic(expected = "at least the key id")]
    fn a_payload_shorter_than_the_key_id_is_refused_at_config_time() {
        let _ = VideoPublisher::new(
            MemoryTransport::new(None),
            VideoPublisherConfig {
                payload_len: KEY_ID_BYTES - 1,
                ..VideoPublisherConfig::new(1)
            },
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_sending_on_write_is_an_outcome_and_frames_wait_for_the_next_group() {
        let mut t = MemoryTransport::new(None);
        t.stop.on_write = Some((1, 3));
        let every = Duration::from_millis(500);
        let mut p = VideoPublisher::new(
            t,
            VideoPublisherConfig {
                group_start: GroupStartSource::Periodic(every),
                ..VideoPublisherConfig::new(4)
            },
        );
        assert_eq!(
            p.send_frame().await,
            FrameOutcome::Sent { group_start: true }
        );
        assert_eq!(
            p.send_frame().await,
            FrameOutcome::Sent { group_start: false }
        );
        assert_eq!(
            p.send_frame().await,
            FrameOutcome::StoppedByPeer,
            "no panic"
        );
        for _ in 0..5 {
            assert_eq!(p.send_frame().await, FrameOutcome::AwaitingGroupStart);
        }
        assert!(p.events().contains(&PublisherEvent::StreamStoppedByPeer));
        assert_eq!(
            group_starts(&p),
            vec![GroupStartCause::StreamStart],
            "a stop decides no group: the publisher never keys on its own"
        );
        tokio::time::advance(every).await;
        p.poll();
        p.run(2).await;
        let t = p.transport().clone();
        assert_eq!(
            opened(&t),
            vec![1, 2],
            "a fresh stream only at the next group start"
        );
        let g = parse(&t, 2);
        assert_eq!(g.first_frame_group_start, Some(true));
        assert!(g.frames.iter().all(|f| f.gop_counter == 1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_proof_group_ends_on_a_label_change_and_the_awaited_stop_never_a_fin() {
        let every = Duration::from_millis(100);
        let mut p = publisher(VideoPublisherConfig {
            group_start: GroupStartSource::Periodic(every),
            group_end: GroupEnd::ReadProof,
            ..VideoPublisherConfig::new(4)
        });
        // 20 ms frames, 100 ms groups: groups 0 and 1 roll over, 2 is open.
        p.run(12).await;
        assert_eq!(
            p.groups_read_by_peer(),
            &[0, 1],
            "a group is proven only once its stream was stopped: never the open one"
        );
        let t = p.transport().clone();
        for (stream, group) in [(1, 0_u32), (2, 1)] {
            let frames = parse(&t, stream).frames;
            let (last, rest) = frames.split_last().expect("frames");
            assert!(
                rest.iter().all(|f| f.slot_id == VIDEO_SEND_ID),
                "the group's own frames carry the directed label"
            );
            assert!(
                last.slot_id != VIDEO_SEND_ID
                    && !last.independently_decodable
                    && last.gop_counter == group,
                "the last frame is the label change, in the group it ends"
            );
        }
        let wire = t.wire();
        assert!(wire.contains(&Wire::Stopped(1)) && wire.contains(&Wire::Stopped(2)));
        assert!(
            !wire.iter().any(|w| matches!(w, Wire::Finished(_))),
            "a read-proof group is never FINished"
        );
        assert!(
            !p.events().contains(&PublisherEvent::StreamStoppedByPeer),
            "the stop the publisher asked for is not an MH refusal of its media"
        );
        // Back to FIN: the open group ends cleanly and is NOT proven.
        p.set_group_end(GroupEnd::Fin);
        p.finish().await;
        assert!(p.transport().wire().contains(&Wire::Finished(3)));
        assert_eq!(p.groups_read_by_peer(), &[0, 1]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_before_the_label_change_is_a_recorded_stop_not_a_read_proof() {
        let mut t = MemoryTransport::new(None);
        // Stream 1's third write is the read-proof frame.
        t.stop.on_write = Some((1, 3));
        let mut p = VideoPublisher::new(
            t,
            VideoPublisherConfig {
                group_end: GroupEnd::ReadProof,
                ..VideoPublisherConfig::new(4)
            },
        );
        p.run(2).await;
        p.finish().await;
        assert!(p.groups_read_by_peer().is_empty());
        assert!(p.events().contains(&PublisherEvent::StreamStoppedByPeer));
    }

    fn group_starts(p: &VideoPublisher<MemoryTransport>) -> Vec<GroupStartCause> {
        p.events()
            .iter()
            .filter_map(|e| match e {
                PublisherEvent::GroupStart { cause, .. } => Some(*cause),
                _ => None,
            })
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_sending_on_finish_is_recorded_not_fatal() {
        let mut t = MemoryTransport::new(None);
        t.stop.on_finish = Some(1);
        let mut p = VideoPublisher::new(
            t,
            VideoPublisherConfig {
                group_start: GroupStartSource::Periodic(Duration::from_millis(40)),
                ..VideoPublisherConfig::new(4)
            },
        );
        p.run(4).await;
        assert!(p.events().contains(&PublisherEvent::StreamStoppedByPeer));
        assert_eq!(
            opened(p.transport()),
            vec![1, 2],
            "the next group still opens"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_compliant_withdrawal_finishes_the_group_and_a_resume_starts_a_new_one() {
        let mut p = publisher(VideoPublisherConfig::new(2));
        p.run(3).await;
        p.set_directed(false).await;
        assert!(
            p.transport().wire().contains(&Wire::Finished(1)),
            "the group stream ends at the frame boundary on withdrawal"
        );
        p.run(2).await;
        assert_eq!(
            opened(p.transport()),
            vec![1],
            "withdrawn: no frame, no group"
        );
        p.set_directed(true).await;
        p.run(2).await;
        let t = p.transport().clone();
        assert_eq!(opened(&t), vec![1, 2]);
        let resumed = parse(&t, 2);
        assert_eq!(
            resumed.first_frame_group_start,
            Some(true),
            "never resumed mid-group"
        );
        assert!(
            resumed.frames.iter().all(|f| f.gop_counter == 1),
            "a resume is the next counter"
        );
        assert_eq!(
            group_starts(&p),
            vec![GroupStartCause::StreamStart, GroupStartCause::Resume]
        );
    }

    #[test]
    fn config_debug_omits_sender_and_stream_ids() {
        let cfg = VideoPublisherConfig {
            label: UplinkLabel::Override(0x7A7A),
            ..VideoPublisherConfig::new(0x5B5B)
        };
        let text = format!("{cfg:?}");
        for secret in [0x7A7A_u32, 0x5B5B] {
            assert!(!text.contains(&secret.to_string()), "{text}");
        }
        assert_eq!(
            format!("{:?}", UplinkLabel::Override(0x7A7A)),
            "Override(..)"
        );
    }
}

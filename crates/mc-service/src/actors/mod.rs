//! Actor model implementation for Meeting Controller (ADR-0023).
//!
//! This module implements the actor hierarchy defined in ADR-0023 Section 2:
//!
//! ```text
//! MeetingControllerActor (singleton per MC instance)
//! ├── supervises N MeetingActors
//! │   └── MeetingActor (one per active meeting)
//! │       ├── owns meeting state
//! │       └── supervises N ParticipantActors
//! │           └── ParticipantActor (one per participant)
//! └── MhRegistryActor (tracks MH health via heartbeats)
//! ```
//!
//! # Key Design Decisions
//!
//! - **One participant per meeting**: A user in multiple meetings has multiple participant actors
//! - **CancellationToken propagation**: Parent actors pass child tokens for graceful shutdown
//! - **Mailbox monitoring**: Depth thresholds with metrics (Meeting: 100/500, Participant: 50/200)
//! - **Message passing**: All inter-actor communication via `tokio::sync::mpsc` channels
//!
//! # Modules
//!
//! - [`controller`] - `MeetingControllerActor` singleton that supervises meetings
//! - [`meeting`] - `MeetingActor` per active meeting, owns meeting state
//! - [`participant`] - `ParticipantActor` per participant in a meeting
//! - [`messages`] - Message types for actor communication
//! - [`metrics`] - Mailbox monitoring and actor metrics
//! - [`session`] - Session binding token generation and validation

pub mod admission;
pub(crate) mod client_mute_fanout;
pub mod controller;
pub mod join_park;
pub mod meeting;
pub mod meeting_media;
pub mod meeting_timers;
pub mod messages;
pub mod metrics;
pub mod participant;
pub mod session;

// Re-export primary types
pub use admission::AdmissionLimits;
pub use controller::{MeetingControllerActor, MeetingControllerActorHandle};
pub use meeting::{HeartbeatRouteError, MeetingActor, MeetingActorHandle};
#[cfg(feature = "test-seams")]
pub use meeting_media::MeetingSeams;
pub use meeting_media::{JoinMedia, MediaRoutingDeps, SLOT_VIEW_FLUSH_BATCH};
pub use meeting_timers::MeetingTimers;
pub use messages::*;
pub use metrics::{ActorMetrics, ControllerMetrics, ControllerMetricsSnapshot, MailboxMonitor};
pub use participant::{ParticipantActor, ParticipantActorHandle};
pub use session::{SessionBindingManager, StoredBinding};

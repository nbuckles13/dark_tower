//! Repository layer for Global Controller.
//!
//! Provides database access patterns following the Handler -> Service -> Repository
//! architecture. All database queries use sqlx compile-time checking.

pub mod media_handlers;
pub mod meeting_assignments;
pub mod meeting_controllers;
pub mod meetings;
pub mod participants;

// Media handler types will be used in handlers in future phase
#[allow(unused_imports)]
pub use media_handlers::{
    MediaHandler, MediaHandlersRepository, MhAvailabilityRow, MhCandidate, MhRegistrationDecision,
    NewMhRegistration, LOAD_BALANCING_CANDIDATE_COUNT, MH_REGISTRY_LOCK_KEY,
};
pub use meeting_assignments::{
    AssignmentId, AtomicAssignOutcome, EndAssignment, EndAssignmentOutcome, McAssignment,
    MeetingAssignmentsRepository,
};
// McCandidate and MeetingAssignment are used in tests
#[allow(unused_imports)]
pub use meeting_assignments::{McCandidate, MeetingAssignment};
pub use meeting_controllers::{HealthStatus, MeetingControllersRepository};
pub use meetings::{map_row_to_meeting, CreateMeetingOutcome, MeetingRefusal, MeetingsRepository};
// ParticipantsRepository will be used in meeting join handler
#[allow(unused_imports)]
pub use participants::ParticipantsRepository;

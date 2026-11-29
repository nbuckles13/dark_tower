//! HTTP request handlers for Global Controller.

pub mod health;
pub mod me;
pub mod media_handlers;
pub mod meetings;
pub mod metrics;
pub mod telemetry;

pub use health::{health_check, readiness_check};
pub use me::get_me;
pub use media_handlers::list_selectable_media_handlers;
pub use meetings::{create_meeting, get_guest_token, join_meeting, update_meeting_settings};
pub use metrics::metrics_handler;
pub use telemetry::{
    body_limit_ceiling, ingest_metrics, ingest_traces, spawn_rate_limiter_eviction, TelemetryState,
};

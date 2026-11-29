//! Selectable media handlers.
//!
//! `GET /api/v1/media-handlers/selectable`: every MH that placement could hand
//! to a meeting in this GC's region right now. It evaluates the placement
//! predicate itself (`MediaHandlersRepository::list_selectable_mhs`, the one SQL
//! copy) at request time against the shared registry, so any replica's answer is
//! authoritative and needs no "as of" marker.
//!
//! It lists EVERY eligible handler; placement draws from the least-loaded
//! `LOAD_BALANCING_CANDIDATE_COUNT` of them. So "absent here" means "cannot be
//! placed on", while "present here" means "eligible", not "will be chosen".
//!
//! Service tokens with [`SELECTABLE_SCOPE`] only: the list is fleet topology.
//! The internal `grpc_endpoint` (a pod address) is deliberately not returned.

use crate::auth::Claims;
use crate::errors::GcError;
use crate::repositories::MediaHandlersRepository;
use crate::routes::AppState;
use axum::{extract::State, Extension, Json};
use serde::Serialize;
use std::sync::Arc;
use tracing::instrument;

/// The scope a caller needs: the one GC's gRPC surface requires (its one home).
pub const SELECTABLE_SCOPE: &str = crate::grpc::auth_layer::REQUIRED_SCOPE;

/// One selectable handler.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectableHandler {
    /// The handler's registered id.
    pub handler_id: String,
    /// The client-facing address clients are sent to.
    pub webtransport_endpoint: String,
}

/// Response for `GET /api/v1/media-handlers/selectable`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectableHandlersResponse {
    /// Every handler placement could select now, least loaded first.
    pub handlers: Vec<SelectableHandler>,
}

/// Handler for `GET /api/v1/media-handlers/selectable`.
///
/// # Errors
/// 403 without [`SELECTABLE_SCOPE`]; a database error as the usual 5xx.
#[instrument(
    skip_all,
    name = "gc.handlers.selectable_media_handlers",
    fields(method = "GET", endpoint = "/api/v1/media-handlers/selectable")
)]
pub async fn list_selectable_media_handlers(
    State(state): State<Arc<AppState>>,
    Extension(claims): Extension<Claims>,
) -> Result<Json<SelectableHandlersResponse>, GcError> {
    if !claims.has_scope(SELECTABLE_SCOPE) {
        return Err(GcError::Forbidden("insufficient scope".to_string()));
    }
    let handlers = MediaHandlersRepository::list_selectable_mhs(
        &state.pool,
        &state.config.region,
        state.config.mh_registry.staleness_bound(),
    )
    .await?
    .into_iter()
    .map(|c| SelectableHandler {
        handler_id: c.handler_id,
        webtransport_endpoint: c.webtransport_endpoint,
    })
    .collect();
    Ok(Json(SelectableHandlersResponse { handlers }))
}

//! Global Controller client fixture for cross-service e2e tests.
//!
//! Provides HTTP client for interacting with the Global Controller API,
//! including meeting join, guest token, and settings management endpoints.

use regex::Regex;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;
use thiserror::Error;
use uuid::Uuid;

/// Maximum length for error body in error messages.
const MAX_ERROR_BODY_LEN: usize = 256;

/// Regex pattern for JWT tokens (header.payload.signature).
#[expect(
    clippy::disallowed_methods,
    reason = "test fixture LazyLock<Regex>; static pattern compiles or load-time panic. Per ADR-0034 §6 + ADR-0002 §expect-over-allow — same canonical-home discipline as crates/dt-guard/."
)]
static JWT_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+(?:\.[A-Za-z0-9_-]*)?").unwrap()
});

/// The JWT-shape regex ([`JWT_PATTERN`]): one home for "does this text carry a
/// raw JWT", shared by the error-body sanitizer here and the collector-log leak
/// scan (`fixtures::collector`).
#[must_use]
pub fn jwt_pattern() -> &'static Regex {
    &JWT_PATTERN
}

/// Regex pattern for Bearer tokens in text.
#[expect(
    clippy::disallowed_methods,
    reason = "test fixture LazyLock<Regex>; static pattern compiles or load-time panic. Per ADR-0034 §6 + ADR-0002 §expect-over-allow — same canonical-home discipline as crates/dt-guard/."
)]
static BEARER_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)bearer\s+[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+(?:\.[A-Za-z0-9_-]*)?").unwrap()
});

/// Sanitize error response body to remove sensitive data.
///
/// This function:
/// - Removes Bearer token patterns (must be first to capture "Bearer <JWT>" as a whole)
/// - Removes JWT patterns (eyJ...)
/// - Truncates long bodies to MAX_ERROR_BODY_LEN
fn sanitize_error_body(body: &str) -> String {
    // Remove Bearer token patterns first (captures "Bearer <JWT>" as a whole)
    let sanitized = BEARER_PATTERN.replace_all(body, "[BEARER_REDACTED]");
    // Remove standalone JWT patterns
    let sanitized = JWT_PATTERN.replace_all(&sanitized, "[JWT_REDACTED]");

    // Truncate if too long
    if sanitized.len() > MAX_ERROR_BODY_LEN {
        format!("{}...[truncated]", &sanitized[..MAX_ERROR_BODY_LEN])
    } else {
        sanitized.into_owned()
    }
}

/// Global Controller client errors.
#[derive(Debug, Error)]
pub enum GcClientError {
    #[error("HTTP request failed: {0}")]
    HttpError(#[from] reqwest::Error),

    #[error("Request failed with status {status}: {body}")]
    RequestFailed { status: u16, body: String },

    #[error("JSON deserialization failed: {0}")]
    JsonError(#[from] serde_json::Error),
}

/// Request body for guest token endpoint.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GuestTokenRequest {
    /// Display name for the guest.
    pub display_name: String,

    /// CAPTCHA verification token.
    pub captcha_token: String,
}

impl std::fmt::Debug for GuestTokenRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuestTokenRequest")
            .field("display_name", &self.display_name)
            .field("captcha_token", &"[REDACTED]")
            .finish()
    }
}

/// MC assignment details returned in join meeting response.
///
/// Contains the assigned meeting controller's endpoints for the client
/// to connect to via WebTransport or gRPC fallback.
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McAssignment {
    /// Assigned meeting controller ID.
    pub mc_id: String,

    /// WebTransport endpoint for client connections (preferred).
    /// May be None if MC doesn't support WebTransport.
    #[serde(default)]
    pub webtransport_endpoint: Option<String>,

    /// gRPC endpoint for fallback connections.
    pub grpc_endpoint: String,
}

impl std::fmt::Debug for McAssignment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McAssignment")
            .field("mc_id", &self.mc_id)
            .field("webtransport_endpoint", &self.webtransport_endpoint)
            .field("grpc_endpoint", &self.grpc_endpoint)
            .finish()
    }
}

/// Response from meeting join or guest token endpoints.
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JoinMeetingResponse {
    /// The issued meeting token (JWT).
    pub token: String,

    /// Token expiration in seconds.
    pub expires_in: u32,

    /// Meeting UUID.
    pub meeting_id: Uuid,

    /// Meeting display name.
    pub meeting_name: String,

    /// MC assignment info for connecting to the meeting controller.
    /// Present when an MC is assigned and healthy.
    pub mc_assignment: McAssignment,
}

impl std::fmt::Debug for JoinMeetingResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JoinMeetingResponse")
            .field("token", &"[REDACTED]")
            .field("expires_in", &self.expires_in)
            .field("meeting_id", &self.meeting_id)
            .field("meeting_name", &self.meeting_name)
            .field("mc_assignment", &self.mc_assignment)
            .finish()
    }
}

/// Response from `/api/v1/me` endpoint.
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeResponse {
    /// Subject (user or client ID).
    pub sub: String,

    /// Token scopes.
    pub scopes: Vec<String>,

    /// Service type (if service token).
    #[serde(default)]
    pub service_type: Option<String>,

    /// Token expiration timestamp.
    pub exp: i64,

    /// Token issued-at timestamp.
    pub iat: i64,
}

impl std::fmt::Debug for MeResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MeResponse")
            .field("sub", &"[REDACTED]")
            .field("scopes", &self.scopes)
            .field("service_type", &self.service_type)
            .field("exp", &self.exp)
            .field("iat", &self.iat)
            .finish()
    }
}

/// Request body for updating meeting settings.
#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct UpdateMeetingSettingsRequest {
    /// Allow anonymous guests to join.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_guests: Option<bool>,

    /// Allow users from other organizations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_external_participants: Option<bool>,

    /// Enable waiting room for guests.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting_room_enabled: Option<bool>,
}

impl UpdateMeetingSettingsRequest {
    /// Create a new settings request with allow_guests.
    pub fn with_allow_guests(allow_guests: bool) -> Self {
        Self {
            allow_guests: Some(allow_guests),
            ..Default::default()
        }
    }

    /// Create a new settings request with waiting_room_enabled.
    pub fn with_waiting_room(waiting_room_enabled: bool) -> Self {
        Self {
            waiting_room_enabled: Some(waiting_room_enabled),
            ..Default::default()
        }
    }
}

/// Response from meeting settings endpoint.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeetingResponse {
    /// Meeting UUID.
    pub meeting_id: Uuid,

    /// Organization UUID.
    pub org_id: Uuid,

    /// Meeting display name.
    pub display_name: String,

    /// Unique meeting code for joining.
    pub meeting_code: String,

    /// Meeting status.
    pub status: String,

    /// Allow anonymous guests.
    pub allow_guests: bool,

    /// Allow external organization participants.
    pub allow_external_participants: bool,

    /// Enable waiting room.
    pub waiting_room_enabled: bool,
}

/// Request body for creating a meeting.
///
/// Sent to `POST /api/v1/meetings` by authenticated users.
/// All fields except `display_name` are optional; GC applies secure defaults.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateMeetingRequest {
    /// Meeting display name (required, 1-255 bytes after trimming).
    pub display_name: String,

    /// Maximum number of participants (optional, default 100, min 2).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_participants: Option<i32>,

    /// Whether end-to-end encryption is enabled (default: true).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_e2e_encryption: Option<bool>,

    /// Whether authentication is required to join (default: true).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub require_auth: Option<bool>,

    /// Whether recording is enabled (default: false).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recording_enabled: Option<bool>,

    /// Whether anonymous guests can join (default: false).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_guests: Option<bool>,

    /// Whether external org users can join (default: false).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_external_participants: Option<bool>,

    /// Whether waiting room is enabled (default: true).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting_room_enabled: Option<bool>,
}

impl CreateMeetingRequest {
    /// Create a minimal request with just a display name.
    ///
    /// GC will apply secure defaults for all other fields.
    pub fn new(display_name: impl Into<String>) -> Self {
        Self {
            display_name: display_name.into(),
            max_participants: None,
            enable_e2e_encryption: None,
            require_auth: None,
            recording_enabled: None,
            allow_guests: None,
            allow_external_participants: None,
            waiting_room_enabled: None,
        }
    }
}

/// Response from creating a meeting.
///
/// Returned by `POST /api/v1/meetings` with status 201 Created.
/// Excludes `join_token_secret` and other internal fields.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateMeetingResponse {
    /// Unique meeting identifier.
    pub meeting_id: Uuid,

    /// Short meeting code for joining (12 base62 chars).
    pub meeting_code: String,

    /// Meeting display name.
    pub display_name: String,

    /// Current meeting status.
    pub status: String,

    /// Maximum number of participants.
    pub max_participants: i32,

    /// Whether end-to-end encryption is enabled.
    pub enable_e2e_encryption: bool,

    /// Whether authentication is required to join.
    pub require_auth: bool,

    /// Whether recording is enabled.
    pub recording_enabled: bool,

    /// Whether anonymous guests can join.
    pub allow_guests: bool,

    /// Whether external org users can join.
    pub allow_external_participants: bool,

    /// Whether waiting room is enabled.
    pub waiting_room_enabled: bool,

    /// Creation timestamp.
    pub created_at: String,
}

/// One handler of `GET /api/v1/media-handlers/selectable`. Mirror of
/// `gc_service::handlers::media_handlers::SelectableHandler` (the suite links
/// no service crate, ADR-0028).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SelectableHandler {
    /// The handler's registered id.
    pub handler_id: String,
    /// The client-facing address: the slot `address` `mh.sh list` reports.
    pub webtransport_endpoint: String,
}

/// Response of `GET /api/v1/media-handlers/selectable`. `handlers` is
/// REQUIRED: a body without it is a parse error, never an empty list.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SelectableHandlersResponse {
    handlers: Vec<SelectableHandler>,
}

/// Client for interacting with the Global Controller service.
pub struct GcClient {
    base_url: String,
    http_client: Client,
}

impl GcClient {
    /// Create a new GC client.
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            http_client: crate::cluster::internal_http_client_builder()
                .build()
                .unwrap_or_else(|e| panic!("could not build the GC HTTP client: {e}")),
        }
    }

    /// Get the base URL.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Get the HTTP client for custom requests.
    pub fn http_client(&self) -> &Client {
        &self.http_client
    }

    /// Check GC health endpoint.
    ///
    /// GC health is at `/health` (not versioned).
    /// Source of truth: `crates/gc-service/src/routes/mod.rs`
    pub async fn health_check(&self) -> Result<(), GcClientError> {
        let url = format!("{}/health", self.base_url);

        let response = self.http_client.get(&url).send().await?;
        let status = response.status();

        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(GcClientError::RequestFailed {
                status: status.as_u16(),
                body: sanitize_error_body(&body),
            });
        }

        Ok(())
    }

    /// Get current user info from `/api/v1/me` endpoint.
    ///
    /// # Arguments
    ///
    /// * `token` - Bearer token for authentication
    pub async fn get_me(&self, token: &str) -> Result<MeResponse, GcClientError> {
        let url = format!("{}/api/v1/me", self.base_url);

        let response = self
            .http_client
            .get(&url)
            .header("Authorization", format!("Bearer {}", token))
            .send()
            .await?;

        self.handle_response(response).await
    }

    /// Join a meeting as an authenticated user.
    ///
    /// # Arguments
    ///
    /// * `meeting_code` - The meeting code to join
    /// * `token` - Bearer token for authentication
    ///
    /// # Endpoint
    ///
    /// `GET /api/v1/meetings/{code}`
    pub async fn join_meeting(
        &self,
        meeting_code: &str,
        token: &str,
    ) -> Result<JoinMeetingResponse, GcClientError> {
        let url = format!("{}/api/v1/meetings/{}", self.base_url, meeting_code);

        let response = self
            .http_client
            .get(&url)
            .header("Authorization", format!("Bearer {}", token))
            .send()
            .await?;

        self.handle_response(response).await
    }

    /// Request a guest token for anonymous meeting access.
    ///
    /// # Arguments
    ///
    /// * `meeting_code` - The meeting code to join
    /// * `request` - Guest token request with display name and captcha
    ///
    /// # Endpoint
    ///
    /// `POST /api/v1/meetings/{code}/guest-token`
    pub async fn get_guest_token(
        &self,
        meeting_code: &str,
        request: &GuestTokenRequest,
    ) -> Result<JoinMeetingResponse, GcClientError> {
        let url = format!(
            "{}/api/v1/meetings/{}/guest-token",
            self.base_url, meeting_code
        );

        let response = self.http_client.post(&url).json(request).send().await?;

        self.handle_response(response).await
    }

    /// Update meeting settings.
    ///
    /// # Arguments
    ///
    /// * `meeting_id` - Meeting UUID
    /// * `token` - Bearer token for authentication (must be host)
    /// * `request` - Settings to update
    ///
    /// # Endpoint
    ///
    /// `PATCH /api/v1/meetings/{id}/settings`
    pub async fn update_meeting_settings(
        &self,
        meeting_id: Uuid,
        token: &str,
        request: &UpdateMeetingSettingsRequest,
    ) -> Result<MeetingResponse, GcClientError> {
        let url = format!("{}/api/v1/meetings/{}/settings", self.base_url, meeting_id);

        let response = self
            .http_client
            .patch(&url)
            .header("Authorization", format!("Bearer {}", token))
            .json(request)
            .send()
            .await?;

        self.handle_response(response).await
    }

    /// Create a new meeting as an authenticated user.
    ///
    /// # Arguments
    ///
    /// * `token` - User JWT Bearer token (from AC registration or login)
    /// * `request` - Meeting creation request
    ///
    /// # Endpoint
    ///
    /// `POST /api/v1/meetings`
    pub async fn create_meeting(
        &self,
        token: &str,
        request: &CreateMeetingRequest,
    ) -> Result<CreateMeetingResponse, GcClientError> {
        let url = format!("{}/api/v1/meetings", self.base_url);

        let response = self
            .http_client
            .post(&url)
            .header("Authorization", format!("Bearer {}", token))
            .json(request)
            .send()
            .await?;

        self.handle_response(response).await
    }

    /// EVERY media handler placement could select right now (GC evaluates its
    /// placement predicate at request time against the shared registry, so
    /// any one replica's answer is authoritative). The ONE home of this call.
    ///
    /// # Arguments
    ///
    /// * `token` - a SERVICE token holding scope `service.write.gc` (401
    ///   without a token, 403 without the scope)
    ///
    /// # Endpoint
    ///
    /// `GET /api/v1/media-handlers/selectable`
    pub async fn selectable_media_handlers(
        &self,
        token: &str,
    ) -> Result<Vec<SelectableHandler>, GcClientError> {
        let url = format!("{}/api/v1/media-handlers/selectable", self.base_url);

        let response = self
            .http_client
            .get(&url)
            .header("Authorization", format!("Bearer {}", token))
            .send()
            .await?;

        let parsed: SelectableHandlersResponse = self.handle_response(response).await?;
        Ok(parsed.handlers)
    }

    /// Make a raw request to create a meeting and return the response.
    ///
    /// Useful for testing error paths (401 without token, 400 with bad body).
    /// Sends raw string body with `Content-Type: application/json`.
    pub async fn raw_create_meeting(
        &self,
        token: Option<&str>,
        body: &str,
    ) -> Result<reqwest::Response, GcClientError> {
        let url = format!("{}/api/v1/meetings", self.base_url);

        let mut request = self
            .http_client
            .post(&url)
            .header("Content-Type", "application/json")
            .body(body.to_string());

        if let Some(t) = token {
            request = request.header("Authorization", format!("Bearer {}", t));
        }

        Ok(request.send().await?)
    }

    /// Make a raw request and return the response for testing error cases.
    ///
    /// Useful for testing authentication failures, permission errors, etc.
    pub async fn raw_join_meeting(
        &self,
        meeting_code: &str,
        token: Option<&str>,
    ) -> Result<reqwest::Response, GcClientError> {
        let url = format!("{}/api/v1/meetings/{}", self.base_url, meeting_code);

        let mut request = self.http_client.get(&url);

        if let Some(t) = token {
            request = request.header("Authorization", format!("Bearer {}", t));
        }

        Ok(request.send().await?)
    }

    /// Make a raw request to update settings and return the response.
    ///
    /// Useful for testing permission errors (non-host trying to update).
    pub async fn raw_update_settings(
        &self,
        meeting_id: Uuid,
        token: Option<&str>,
        request: &UpdateMeetingSettingsRequest,
    ) -> Result<reqwest::Response, GcClientError> {
        let url = format!("{}/api/v1/meetings/{}/settings", self.base_url, meeting_id);

        let mut http_request = self.http_client.patch(&url).json(request);

        if let Some(t) = token {
            http_request = http_request.header("Authorization", format!("Bearer {}", t));
        }

        Ok(http_request.send().await?)
    }

    /// Make a raw POST to the telemetry proxy and return the response.
    ///
    /// Targets `POST /api/v1/telemetry/v1/{signal_path}` where `signal_path` is
    /// `"metrics"` or `"traces"` (mirrors the GC handlers `ingest_metrics` /
    /// `ingest_traces`). Sends the raw protobuf `body`; sets `Authorization:
    /// Bearer` only when `token` is `Some`, and `Content-Type` only when
    /// `content_type` is `Some` (passing `None` omits the header — exercises the
    /// 415 path). Returns the raw response so tests can assert status codes
    /// (202/401/413/415/429) on every path.
    pub async fn raw_ingest_telemetry(
        &self,
        signal_path: &str,
        token: Option<&str>,
        content_type: Option<&str>,
        body: Vec<u8>,
    ) -> Result<reqwest::Response, GcClientError> {
        let url = format!("{}/api/v1/telemetry/v1/{}", self.base_url, signal_path);

        let mut request = self.http_client.post(&url).body(body);

        if let Some(ct) = content_type {
            request = request.header("Content-Type", ct);
        }
        if let Some(t) = token {
            request = request.header("Authorization", format!("Bearer {}", t));
        }

        Ok(request.send().await?)
    }

    /// Handle response and parse JSON body.
    async fn handle_response<T: serde::de::DeserializeOwned>(
        &self,
        response: reqwest::Response,
    ) -> Result<T, GcClientError> {
        let status = response.status();

        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(GcClientError::RequestFailed {
                status: status.as_u16(),
                body: sanitize_error_body(&body),
            });
        }

        let parsed = response.json().await?;
        Ok(parsed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_guest_token_request_serialization() {
        let request = GuestTokenRequest {
            display_name: "Test Guest".to_string(),
            captcha_token: "captcha123".to_string(),
        };

        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains("\"displayName\":\"Test Guest\""));
        assert!(json.contains("\"captchaToken\":\"captcha123\""));
    }

    #[test]
    fn test_update_settings_request_with_allow_guests() {
        let request = UpdateMeetingSettingsRequest::with_allow_guests(true);

        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains("\"allowGuests\":true"));
        // Other fields should be omitted
        assert!(!json.contains("allowExternal"));
        assert!(!json.contains("waitingRoom"));
    }

    #[test]
    fn test_update_settings_request_with_waiting_room() {
        let request = UpdateMeetingSettingsRequest::with_waiting_room(false);

        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains("\"waitingRoomEnabled\":false"));
    }

    #[test]
    fn test_join_meeting_response_deserialization() {
        let json = r#"{
            "token": "eyJ...",
            "expiresIn": 900,
            "meetingId": "00000000-0000-0000-0000-000000000001",
            "meetingName": "Test Meeting",
            "mcAssignment": {
                "mcId": "mc-001",
                "webtransportEndpoint": "https://mc.example.com:443",
                "grpcEndpoint": "https://mc.example.com:50051"
            }
        }"#;

        let response: JoinMeetingResponse = serde_json::from_str(json).unwrap();
        assert_eq!(response.token, "eyJ...");
        assert_eq!(response.expires_in, 900);
        assert_eq!(response.meeting_name, "Test Meeting");
        assert_eq!(response.mc_assignment.mc_id, "mc-001");
        assert_eq!(
            response.mc_assignment.webtransport_endpoint,
            Some("https://mc.example.com:443".to_string())
        );
        assert_eq!(
            response.mc_assignment.grpc_endpoint,
            "https://mc.example.com:50051"
        );
    }

    #[test]
    fn test_join_meeting_response_deserialization_no_webtransport() {
        let json = r#"{
            "token": "eyJ...",
            "expiresIn": 900,
            "meetingId": "00000000-0000-0000-0000-000000000001",
            "meetingName": "Test Meeting",
            "mcAssignment": {
                "mcId": "mc-002",
                "grpcEndpoint": "https://mc.example.com:50051"
            }
        }"#;

        let response: JoinMeetingResponse = serde_json::from_str(json).unwrap();
        assert_eq!(response.mc_assignment.mc_id, "mc-002");
        assert_eq!(response.mc_assignment.webtransport_endpoint, None);
        assert_eq!(
            response.mc_assignment.grpc_endpoint,
            "https://mc.example.com:50051"
        );
    }

    #[test]
    fn test_selectable_handlers_response_deserialization() {
        let json = r#"{"handlers":[
            {"handlerId":"mh-a","webtransportEndpoint":"https://172.18.0.2:24421"},
            {"handlerId":"mh-b","webtransportEndpoint":"https://172.18.0.2:24422"}
        ]}"#;
        let parsed: SelectableHandlersResponse = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.handlers.len(), 2);
        assert_eq!(
            parsed
                .handlers
                .first()
                .map(|h| h.webtransport_endpoint.as_str()),
            Some("https://172.18.0.2:24421")
        );
        // No handler selectable is a real answer...
        let empty: SelectableHandlersResponse = serde_json::from_str(r#"{"handlers":[]}"#).unwrap();
        assert!(empty.handlers.is_empty());
        // ...but a body without `handlers` is not "none selectable".
        assert!(serde_json::from_str::<SelectableHandlersResponse>("{}").is_err());
    }

    #[test]
    fn test_mc_assignment_deserialization() {
        let json = r#"{
            "mcId": "mc-test-001",
            "webtransportEndpoint": "https://mc:443",
            "grpcEndpoint": "https://mc:50051"
        }"#;

        let assignment: McAssignment = serde_json::from_str(json).unwrap();
        assert_eq!(assignment.mc_id, "mc-test-001");
        assert_eq!(
            assignment.webtransport_endpoint,
            Some("https://mc:443".to_string())
        );
        assert_eq!(assignment.grpc_endpoint, "https://mc:50051");
    }

    #[test]
    fn test_me_response_deserialization() {
        let json = r#"{
            "sub": "user123",
            "scopes": ["read", "write"],
            "serviceType": "global-controller",
            "exp": 1234567890,
            "iat": 1234567800
        }"#;

        let response: MeResponse = serde_json::from_str(json).unwrap();
        assert_eq!(response.sub, "user123");
        assert_eq!(response.scopes, vec!["read", "write"]);
        assert_eq!(response.service_type, Some("global-controller".to_string()));
    }

    #[test]
    fn test_me_response_without_service_type() {
        let json = r#"{
            "sub": "user123",
            "scopes": ["read"],
            "exp": 1234567890,
            "iat": 1234567800
        }"#;

        let response: MeResponse = serde_json::from_str(json).unwrap();
        assert_eq!(response.service_type, None);
    }

    #[test]
    fn test_meeting_response_deserialization() {
        let json = r#"{
            "meetingId": "00000000-0000-0000-0000-000000000001",
            "orgId": "00000000-0000-0000-0000-000000000002",
            "displayName": "Team Standup",
            "meetingCode": "abc-def-ghi",
            "status": "scheduled",
            "allowGuests": true,
            "allowExternalParticipants": false,
            "waitingRoomEnabled": true
        }"#;

        let response: MeetingResponse = serde_json::from_str(json).unwrap();
        assert_eq!(response.display_name, "Team Standup");
        assert_eq!(response.meeting_code, "abc-def-ghi");
        assert!(response.allow_guests);
        assert!(!response.allow_external_participants);
        assert!(response.waiting_room_enabled);
    }

    #[test]
    fn test_guest_token_request_debug_redacts_captcha_token() {
        let request = GuestTokenRequest {
            display_name: "Test Guest".to_string(),
            captcha_token: "secret-captcha-token-12345".to_string(),
        };

        let debug_output = format!("{:?}", request);

        // display_name should be visible
        assert!(
            debug_output.contains("Test Guest"),
            "display_name should be visible in debug output"
        );
        // captcha_token should be redacted
        assert!(
            !debug_output.contains("secret-captcha-token-12345"),
            "captcha_token should NOT be visible in debug output"
        );
        assert!(
            debug_output.contains("[REDACTED]"),
            "debug output should contain [REDACTED] for captcha_token"
        );
    }

    #[test]
    fn test_join_meeting_response_debug_redacts_token() {
        let response = JoinMeetingResponse {
            token: "eyJhbGciOiJFZERTQSIsInR5cCI6IkpXVCJ9.secret.signature".to_string(),
            expires_in: 900,
            meeting_id: Uuid::nil(),
            meeting_name: "Test Meeting".to_string(),
            mc_assignment: McAssignment {
                mc_id: "mc-001".to_string(),
                webtransport_endpoint: Some("https://mc:443".to_string()),
                grpc_endpoint: "https://mc:50051".to_string(),
            },
        };

        let debug_output = format!("{:?}", response);

        // Non-sensitive fields should be visible
        assert!(
            debug_output.contains("Test Meeting"),
            "meeting_name should be visible in debug output"
        );
        assert!(
            debug_output.contains("900"),
            "expires_in should be visible in debug output"
        );
        assert!(
            debug_output.contains("mc-001"),
            "mc_id should be visible in debug output"
        );
        // token should be redacted
        assert!(
            !debug_output.contains("eyJhbGciOiJFZERTQSIsInR5cCI6IkpXVCJ9"),
            "JWT token should NOT be visible in debug output"
        );
        assert!(
            !debug_output.contains("secret"),
            "JWT payload should NOT be visible in debug output"
        );
        assert!(
            debug_output.contains("[REDACTED]"),
            "debug output should contain [REDACTED] for token"
        );
    }

    #[test]
    fn test_error_body_sanitizes_jwt_tokens() {
        // Test JWT token in error body
        let body_with_jwt = r#"{"error": "Invalid token", "token": "eyJhbGciOiJFZERTQSIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJ1c2VyMTIzIn0.signature"}"#;
        let sanitized = sanitize_error_body(body_with_jwt);

        // JWT should be redacted
        assert!(
            !sanitized.contains("eyJhbGciOiJFZERTQSIsInR5cCI6IkpXVCJ9"),
            "JWT header should be redacted"
        );
        assert!(
            !sanitized.contains("eyJzdWIiOiJ1c2VyMTIzIn0"),
            "JWT payload should be redacted"
        );
        assert!(
            sanitized.contains("[JWT_REDACTED]"),
            "Should contain JWT_REDACTED marker"
        );

        // Non-sensitive parts should remain
        assert!(
            sanitized.contains("Invalid token"),
            "Non-sensitive error message should remain"
        );
    }

    #[test]
    fn test_error_body_sanitizes_bearer_tokens() {
        let body_with_bearer = r#"Authorization header: Bearer eyJhbGciOiJFZERTQSJ9.eyJzdWIiOiJ0ZXN0In0.sig was invalid"#;
        let sanitized = sanitize_error_body(body_with_bearer);

        // Bearer token should be redacted
        assert!(
            sanitized.contains("[BEARER_REDACTED]"),
            "Should contain BEARER_REDACTED marker"
        );
        assert!(
            !sanitized.contains("eyJhbGciOiJFZERTQSJ9"),
            "JWT in Bearer token should be redacted"
        );
    }

    #[test]
    fn test_error_body_truncates_long_responses() {
        // Create a body longer than MAX_ERROR_BODY_LEN (256)
        let long_body = "a".repeat(500);
        let sanitized = sanitize_error_body(&long_body);

        // Should be truncated
        assert!(
            sanitized.len() < 500,
            "Long body should be truncated, got len: {}",
            sanitized.len()
        );
        assert!(
            sanitized.ends_with("...[truncated]"),
            "Truncated body should end with truncation marker"
        );
        // Should be approximately MAX_ERROR_BODY_LEN + marker length
        assert!(
            sanitized.len() <= MAX_ERROR_BODY_LEN + 15,
            "Truncated length should be around max + marker"
        );
    }

    #[test]
    fn test_error_body_preserves_short_safe_messages() {
        let safe_body = r#"{"error": "Not found", "code": 404}"#;
        let sanitized = sanitize_error_body(safe_body);

        // Should be unchanged (no sensitive data, not too long)
        assert_eq!(sanitized, safe_body, "Safe short body should be unchanged");
    }

    #[test]
    fn test_me_response_debug_redacts_sub() {
        let response = MeResponse {
            sub: "user-secret-id-12345".to_string(),
            scopes: vec!["read".to_string(), "write".to_string()],
            service_type: Some("global-controller".to_string()),
            exp: 1234567890,
            iat: 1234567800,
        };

        let debug_output = format!("{:?}", response);

        // sub should be redacted
        assert!(
            !debug_output.contains("user-secret-id-12345"),
            "sub field should NOT be visible in debug output"
        );
        assert!(
            debug_output.contains("[REDACTED]"),
            "debug output should contain [REDACTED] for sub"
        );

        // Other fields should be visible
        assert!(
            debug_output.contains("read"),
            "scopes should be visible in debug output"
        );
        assert!(
            debug_output.contains("global-controller"),
            "service_type should be visible in debug output"
        );
        assert!(
            debug_output.contains("1234567890"),
            "exp should be visible in debug output"
        );
    }

    #[test]
    fn test_create_meeting_request_minimal_serialization() {
        let request = CreateMeetingRequest::new("Team Standup");

        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains("\"displayName\":\"Team Standup\""));
        // Optional fields should be omitted
        assert!(!json.contains("maxParticipants"));
        assert!(!json.contains("enableE2eEncryption"));
        assert!(!json.contains("requireAuth"));
        assert!(!json.contains("recordingEnabled"));
        assert!(!json.contains("allowGuests"));
        assert!(!json.contains("allowExternalParticipants"));
        assert!(!json.contains("waitingRoomEnabled"));
    }

    #[test]
    fn test_create_meeting_request_full_serialization() {
        let request = CreateMeetingRequest {
            display_name: "All Hands".to_string(),
            max_participants: Some(50),
            enable_e2e_encryption: Some(true),
            require_auth: Some(true),
            recording_enabled: Some(false),
            allow_guests: Some(false),
            allow_external_participants: Some(false),
            waiting_room_enabled: Some(true),
        };

        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains("\"displayName\":\"All Hands\""));
        assert!(json.contains("\"maxParticipants\":50"));
        assert!(json.contains("\"enableE2eEncryption\":true"));
        assert!(json.contains("\"allowGuests\":false"));
    }

    #[test]
    fn test_create_meeting_response_deserialization() {
        let json = r#"{
            "meetingId": "00000000-0000-0000-0000-000000000001",
            "meetingCode": "ABC123def456",
            "displayName": "Test Meeting",
            "status": "scheduled",
            "maxParticipants": 100,
            "enableE2eEncryption": true,
            "requireAuth": true,
            "recordingEnabled": false,
            "allowGuests": false,
            "allowExternalParticipants": false,
            "waitingRoomEnabled": true,
            "createdAt": "2026-02-28T12:00:00Z"
        }"#;

        let response: CreateMeetingResponse = serde_json::from_str(json).unwrap();
        assert_eq!(
            response.meeting_id,
            Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap()
        );
        assert_eq!(response.meeting_code, "ABC123def456");
        assert_eq!(response.display_name, "Test Meeting");
        assert_eq!(response.status, "scheduled");
        assert_eq!(response.max_participants, 100);
        assert!(response.enable_e2e_encryption);
        assert!(response.require_auth);
        assert!(!response.recording_enabled);
        assert!(!response.allow_guests);
        assert!(!response.allow_external_participants);
        assert!(response.waiting_room_enabled);
    }

    #[test]
    fn test_create_meeting_response_excludes_join_token_secret() {
        // Verify that CreateMeetingResponse does not have a join_token_secret field.
        // The GC service intentionally excludes this from the response.
        // Note: the substring check is against the Rust struct Debug format,
        // not the wire JSON. Rust field-name spelling stays snake_case even
        // after the camelCase wire migration, so the guard string stays
        // snake_case to match what Debug would render if such a field existed.
        let json = r#"{
            "meetingId": "00000000-0000-0000-0000-000000000001",
            "meetingCode": "ABC123def456",
            "displayName": "Test",
            "status": "scheduled",
            "maxParticipants": 100,
            "enableE2eEncryption": true,
            "requireAuth": true,
            "recordingEnabled": false,
            "allowGuests": false,
            "allowExternalParticipants": false,
            "waitingRoomEnabled": true,
            "createdAt": "2026-02-28T12:00:00Z"
        }"#;

        let response: CreateMeetingResponse = serde_json::from_str(json).unwrap();
        let serialized = format!("{:?}", response);
        assert!(
            !serialized.contains("join_token_secret"),
            "Response should not contain join_token_secret"
        );
    }
}

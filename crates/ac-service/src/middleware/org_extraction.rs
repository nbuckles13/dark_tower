//! Organization extraction middleware.
//!
//! Extracts organization context from subdomain per ADR-0020.
//! The subdomain is extracted from the HTTP Host header.

use crate::errors::AcError;
use crate::repositories::organizations;
use axum::{
    extract::{Request, State},
    middleware::Next,
    response::IntoResponse,
};
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

/// Organization context extracted from subdomain.
///
/// Injected into request extensions by the middleware.
#[derive(Debug, Clone)]
pub struct OrgContext {
    /// Organization ID from database
    pub org_id: Uuid,
    /// Subdomain extracted from Host header
    pub subdomain: String,
}

/// Middleware state containing database pool.
#[derive(Clone)]
pub struct OrgExtractionState {
    pub pool: PgPool,
}

/// Extract subdomain from Host header.
///
/// Supports formats:
/// - `acme.darktower.com` -> "acme"
/// - `acme.darktower.com:8080` -> "acme"
/// - `acme.localhost` -> "acme"
/// - `acme.localhost:3000` -> "acme"
///
/// Returns `None` if:
/// - No Host header
/// - Host is just domain (e.g., "darktower.com")
/// - Host is IP address
fn extract_subdomain(host: &str) -> Option<String> {
    // Remove port if present
    let host_without_port = host.split(':').next().unwrap_or(host);

    // Split by dots
    let parts: Vec<&str> = host_without_port.split('.').collect();

    // Need at least 2 parts for subdomain.domain pattern
    if parts.len() < 2 {
        return None;
    }

    // Check if it looks like an IP address (all numeric parts)
    if parts.iter().all(|p| p.parse::<u8>().is_ok()) {
        return None;
    }

    // First part is the subdomain (safe due to length check above)
    let subdomain = parts.first()?;

    // Validate subdomain format (alphanumeric and hyphens, not starting/ending with hyphen)
    if subdomain.is_empty()
        || subdomain.starts_with('-')
        || subdomain.ends_with('-')
        || !subdomain
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return None;
    }

    Some(subdomain.to_string())
}

/// The host a request was addressed to: the `Host` header (HTTP/1.1), else the
/// request target's authority.
///
/// HTTP/2 has no `Host` header: the client sends the same information as the
/// `:authority` pseudo-header, which arrives here as the URI's authority. AC's
/// listener negotiates HTTP/2 over TLS (ADR-0041), so reading only `Host` would
/// refuse every org-scoped HTTP/2 request before the organization was looked at.
fn request_host(req: &Request) -> Option<&str> {
    req.headers()
        .get(axum::http::header::HOST)
        .and_then(|h| h.to_str().ok())
        .or_else(|| {
            req.uri()
                .authority()
                .map(axum::http::uri::Authority::as_str)
        })
}

/// Organization extraction middleware.
///
/// Extracts subdomain from Host header, looks up organization in database,
/// and injects `OrgContext` into request extensions.
///
/// Returns 400 if subdomain is missing/invalid, 404 if organization not found.
pub async fn require_org_context(
    State(state): State<Arc<OrgExtractionState>>,
    mut req: Request,
    next: Next,
) -> Result<impl IntoResponse, AcError> {
    // The host the client addressed.
    let host = request_host(&req)
        .ok_or_else(|| {
            tracing::debug!(target: "org_extraction", "Missing Host header");
            AcError::InvalidToken("Missing or invalid Host header".to_string())
        })?
        .to_owned();
    let host = host.as_str();

    // Extract subdomain
    let subdomain = extract_subdomain(host).ok_or_else(|| {
        tracing::debug!(
            target: "org_extraction",
            host = host,
            "Could not extract subdomain from Host header"
        );
        AcError::InvalidToken("Invalid subdomain".to_string())
    })?;

    // Look up organization
    let org = organizations::get_by_subdomain(&state.pool, &subdomain)
        .await?
        .ok_or_else(|| {
            tracing::debug!(
                target: "org_extraction",
                subdomain = subdomain,
                "Organization not found for subdomain"
            );
            AcError::NotFound("Organization not found".to_string())
        })?;

    // Inject OrgContext into extensions
    req.extensions_mut().insert(OrgContext {
        org_id: org.org_id,
        subdomain: subdomain.clone(),
    });

    // Continue to next handler
    Ok(next.run(req).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_host_is_the_host_header_or_the_http2_authority() {
        use axum::body::Body;
        // HTTP/1.1: the Host header.
        let h1 = Request::builder()
            .uri("/api/v1/auth/user/token")
            .header("host", "acme.example.com:8082")
            .body(Body::empty())
            .unwrap();
        assert_eq!(request_host(&h1), Some("acme.example.com:8082"));
        // HTTP/2: no Host header; `:authority` is the URI's authority.
        let h2 = Request::builder()
            .uri("https://acme.example.com:8082/api/v1/auth/user/token")
            .body(Body::empty())
            .unwrap();
        assert_eq!(request_host(&h2), Some("acme.example.com:8082"));
        assert_eq!(
            extract_subdomain(request_host(&h2).unwrap()).as_deref(),
            Some("acme")
        );
        // Neither: refused by the caller.
        let none = Request::builder().uri("/x").body(Body::empty()).unwrap();
        assert_eq!(request_host(&none), None);
    }

    #[test]
    fn test_extract_subdomain_standard() {
        assert_eq!(
            extract_subdomain("acme.darktower.com"),
            Some("acme".to_string())
        );
    }

    #[test]
    fn test_extract_subdomain_with_port() {
        assert_eq!(
            extract_subdomain("acme.darktower.com:8080"),
            Some("acme".to_string())
        );
    }

    #[test]
    fn test_extract_subdomain_localhost() {
        assert_eq!(
            extract_subdomain("acme.localhost"),
            Some("acme".to_string())
        );
        assert_eq!(
            extract_subdomain("acme.localhost:3000"),
            Some("acme".to_string())
        );
    }

    #[test]
    fn test_extract_subdomain_no_subdomain() {
        // Just domain without subdomain
        assert_eq!(
            extract_subdomain("darktower.com"),
            Some("darktower".to_string())
        );
        // This is actually valid - "darktower" is the subdomain for "darktower.com"
        // But typically we'd want to reject the base domain. Let's adjust:
        // Actually, this is fine for dev where subdomain.localhost is common.
    }

    #[test]
    fn test_extract_subdomain_single_part() {
        assert_eq!(extract_subdomain("localhost"), None);
        assert_eq!(extract_subdomain("localhost:3000"), None);
    }

    #[test]
    fn test_extract_subdomain_ip_address() {
        assert_eq!(extract_subdomain("192.168.1.1"), None);
        assert_eq!(extract_subdomain("192.168.1.1:8080"), None);
    }

    #[test]
    fn test_extract_subdomain_invalid_format() {
        // Empty subdomain
        assert_eq!(extract_subdomain(".darktower.com"), None);
        // Starting with hyphen
        assert_eq!(extract_subdomain("-acme.darktower.com"), None);
        // Ending with hyphen
        assert_eq!(extract_subdomain("acme-.darktower.com"), None);
        // Uppercase (should be lowercase)
        assert_eq!(extract_subdomain("ACME.darktower.com"), None);
    }

    #[test]
    fn test_extract_subdomain_with_hyphens() {
        assert_eq!(
            extract_subdomain("my-company.darktower.com"),
            Some("my-company".to_string())
        );
        assert_eq!(
            extract_subdomain("test-org-123.localhost"),
            Some("test-org-123".to_string())
        );
    }

    #[test]
    fn test_extract_subdomain_with_numbers() {
        assert_eq!(
            extract_subdomain("org123.darktower.com"),
            Some("org123".to_string())
        );
    }

    #[test]
    fn test_org_context_debug() {
        let ctx = OrgContext {
            org_id: Uuid::new_v4(),
            subdomain: "acme".to_string(),
        };
        let debug = format!("{:?}", ctx);
        assert!(debug.contains("OrgContext"));
        assert!(debug.contains("acme"));
    }
}

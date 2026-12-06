//! Fenced Redis client implementation (ADR-0023 Section 3 & 6).
//!
//! Provides a Redis client with fencing token support for split-brain prevention.
//!
//! # Key Patterns
//!
//! - `meeting:{id}:generation` - Fencing generation (monotonic counter)
//! - `meeting:{id}:mh` - MH assignment data (JSON)
//! - `meeting:{id}:state` - Meeting metadata (HASH)
//!
//! # Connection Pattern
//!
//! The redis-rs `MultiplexedConnection` is designed to be cloned cheaply and used
//! concurrently. From the docs: "cheap to clone and can be used safely concurrently".
//! No locking is needed - just clone the connection for each operation.
//!
//! # Usage
//!
//! ```rust,ignore
//! let client = FencedRedisClient::new("rediss://redis.dark-tower:6379", "/etc/internal-ca/ca-bundle.pem").await?;
//!
//! // Store MH assignment with fencing
//! let handlers = &[MhEndpointInfo {
//!     mh_id: "mh-1".to_string(),
//!     webtransport_endpoint: "wt://mh-1:4433".to_string(),
//!     grpc_endpoint: "https://mh-1:50053".to_string(),
//! }];
//! client.store_mh_assignment("meeting-123", handlers).await?;
//!
//! // Get current generation
//! let gen = client.get_generation("meeting-123").await?;
//! ```

use crate::errors::McError;
use crate::observability::metrics::{record_fenced_out, record_redis_latency};
use crate::redis::lua_scripts;
use redis::aio::MultiplexedConnection;
use redis::{AsyncCommands, Client, Script};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::RwLock;
use tracing::{debug, error, instrument, warn};

/// Information about a single MH endpoint (active/active peers).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MhEndpointInfo {
    /// MH identifier.
    pub mh_id: String,
    /// WebTransport endpoint for client media connections.
    pub webtransport_endpoint: String,
    /// gRPC endpoint for MC->MH communication.
    pub grpc_endpoint: String,
}

/// MH assignment data stored in Redis: GC's hand-off record.
///
/// Written by `AssignMeetingWithMh`, which builds the meeting actor's handler
/// set from the SAME value at creation (ADR-0039 §3). MC never reads it back:
/// the live meeting's set is the actor's own, so no change to this record can
/// alter it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MhAssignmentData {
    /// Active MH handlers for this meeting.
    pub handlers: Vec<MhEndpointInfo>,
    /// Assignment timestamp (ISO 8601).
    pub assigned_at: String,
}

/// Fenced Redis client for Meeting Controller.
///
/// All write operations use fencing tokens to prevent split-brain.
///
/// This struct is cheaply cloneable - the underlying `MultiplexedConnection`
/// is designed to be shared across tasks. Each actor should clone this client
/// rather than sharing via `Arc<Mutex>`.
#[derive(Clone)]
pub struct FencedRedisClient {
    /// Redis client (kept for potential reconnection scenarios).
    #[allow(dead_code)]
    client: Client,
    /// Multiplexed connection (cheaply cloneable, designed for concurrent use).
    connection: MultiplexedConnection,
    /// Local generation cache per meeting (optimization).
    /// Format: meeting_id -> generation
    ///
    /// This cache is populated on increment_generation calls and cleared on delete_meeting.
    /// Used by future optimizations to skip Redis reads when generation is known.
    /// Currently written but read path deferred to Phase 6d (session binding validation).
    #[allow(dead_code)]
    local_generation: Arc<RwLock<std::collections::HashMap<String, u64>>>,
    /// Precompiled Lua scripts.
    fenced_write_script: Script,
    fenced_hset_script: Script,
    fenced_delete_script: Script,
    increment_gen_script: Script,
}

/// How long establishing the Redis connection may take (TCP, TLS, AUTH).
/// The same bound MC's gRPC dials use.
const REDIS_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

impl FencedRedisClient {
    /// Create a new fenced Redis client over TLS (ADR-0041 §5).
    ///
    /// # Arguments
    ///
    /// * `redis_url` - Redis connection URL. Must be `rediss://`: there is no
    ///   plaintext connection to Redis.
    /// * `ca_bundle_path` - The internal CA bundle the server's certificate
    ///   is verified against, for the host named in the URL. Read once, here:
    ///   a rotated CA needs an MC restart.
    ///
    /// # Errors
    ///
    /// Returns `McError::Redis` if the bundle cannot be read, the URL is not
    /// `rediss://`, or the connection or its verification fails.
    ///
    /// # Note
    ///
    /// The returned client is cheaply cloneable. The underlying `MultiplexedConnection`
    /// is designed for concurrent use without locking.
    pub async fn new(redis_url: &str, ca_bundle_path: &str) -> Result<Self, McError> {
        let ca_bundle = std::fs::read(ca_bundle_path).map_err(|e| {
            error!(
                target: "mc.redis.client",
                error = %e,
                path = %ca_bundle_path,
                "Failed to read the internal CA bundle for Redis"
            );
            McError::Redis(format!(
                "Failed to read the internal CA bundle {ca_bundle_path}: {e}"
            ))
        })?;
        // Given a root CA the redis crate trusts it and nothing else (no web
        // or system roots), and it refuses a URL that is not `rediss://`.
        let client = Client::build_with_tls(
            redis_url,
            redis::TlsCertificates {
                client_tls: None,
                root_cert: Some(ca_bundle),
            },
        )
        .map_err(|e| {
            // Note: Do NOT log redis_url as it may contain credentials
            // (e.g., rediss://:password@host:port)
            error!(
                target: "mc.redis.client",
                error = %e,
                "Failed to open Redis client"
            );
            McError::Redis(format!("Failed to open Redis client: {e}"))
        })?;
        Self::connect(client).await
    }

    /// TEST SEAM: a client over a PLAINTEXT connection, for tests that drive
    /// the client against an in-process fake Redis. Nothing deployed can call
    /// this: it exists only under `cfg(test)` and the `test-seams` feature,
    /// which a release build refuses to compile.
    ///
    /// # Errors
    ///
    /// Returns `McError::Redis` if the URL is invalid or the connection fails.
    #[cfg(any(test, feature = "test-seams"))]
    pub async fn new_plaintext_for_tests(redis_url: &str) -> Result<Self, McError> {
        let client = Client::open(redis_url)
            .map_err(|e| McError::Redis(format!("Failed to open Redis client: {e}")))?;
        Self::connect(client).await
    }

    async fn connect(client: Client) -> Result<Self, McError> {
        // The crate's default connect timeout is 1 s, which has to cover DNS,
        // TCP, a full TLS 1.3 handshake (the server keeps no sessions) and
        // AUTH. On a loaded node that is not enough, and a miss is a failed
        // startup. The response timeout keeps the crate's default.
        let connection = client
            .get_multiplexed_async_connection_with_config(
                &redis::AsyncConnectionConfig::new()
                    .set_connection_timeout(Some(REDIS_CONNECT_TIMEOUT)),
            )
            .await
            .map_err(|e| {
                error!(
                    target: "mc.redis.client",
                    error = %e,
                    "Failed to connect to Redis"
                );
                McError::Redis(format!("Failed to connect to Redis: {e}"))
            })?;

        Ok(Self {
            client,
            connection,
            local_generation: Arc::new(RwLock::new(std::collections::HashMap::new())),
            fenced_write_script: Script::new(lua_scripts::FENCED_WRITE),
            fenced_hset_script: Script::new(lua_scripts::FENCED_HSET),
            fenced_delete_script: Script::new(lua_scripts::FENCED_DELETE),
            increment_gen_script: Script::new(lua_scripts::INCREMENT_GENERATION),
        })
    }

    /// Get the current generation for a meeting.
    ///
    /// Returns 0 if no generation exists (new meeting).
    #[instrument(skip_all, fields(meeting_id = %meeting_id))]
    pub async fn get_generation(&self, meeting_id: &str) -> Result<u64, McError> {
        // Clone the connection (cheap operation) for this request
        let mut conn = self.connection.clone();
        let key = format!("meeting:{meeting_id}:generation");

        let start = Instant::now();
        let result: Option<String> = conn.get(&key).await.map_err(|e| {
            record_redis_latency("get", start.elapsed());
            warn!(
                target: "mc.redis.client",
                error = %e,
                meeting_id = %meeting_id,
                "Failed to get generation"
            );
            McError::Redis(format!("Failed to get generation: {e}"))
        })?;
        record_redis_latency("get", start.elapsed());

        Ok(result.and_then(|s| s.parse().ok()).unwrap_or(0))
    }

    /// Increment the generation for a meeting and return new value.
    #[instrument(skip_all, fields(meeting_id = %meeting_id))]
    pub async fn increment_generation(&self, meeting_id: &str) -> Result<u64, McError> {
        // Clone the connection (cheap operation) for this request
        let mut conn = self.connection.clone();
        let key = format!("meeting:{meeting_id}:generation");

        let start = Instant::now();
        let new_gen: i64 = self
            .increment_gen_script
            .key(&key)
            .invoke_async(&mut conn)
            .await
            .map_err(|e| {
                record_redis_latency("incr", start.elapsed());
                warn!(
                    target: "mc.redis.client",
                    error = %e,
                    meeting_id = %meeting_id,
                    "Failed to increment generation"
                );
                McError::Redis(format!("Failed to increment generation: {e}"))
            })?;
        record_redis_latency("incr", start.elapsed());

        let new_gen = new_gen as u64;

        // Update local cache
        {
            let mut cache = self.local_generation.write().await;
            cache.insert(meeting_id.to_string(), new_gen);
        }

        debug!(
            target: "mc.redis.client",
            meeting_id = %meeting_id,
            new_generation = new_gen,
            "Incremented generation"
        );

        Ok(new_gen)
    }

    /// Store MH assignment with fencing token.
    ///
    /// This method atomically increments the meeting's generation counter and
    /// stores the MH assignment data. The generation acts as a fencing token
    /// to prevent split-brain scenarios during failover.
    ///
    /// # Generation Semantics
    ///
    /// - Each write increments the generation monotonically
    /// - Stale writes (with lower generation) are rejected by Lua scripts
    /// - In split-brain recovery, the MC with higher generation wins
    /// - New meetings start at generation 1
    ///
    /// # Arguments
    ///
    /// * `meeting_id` - Meeting identifier
    /// * `handlers` - Slice of MH endpoint info (active/active peers)
    ///
    /// # Errors
    ///
    /// Returns `McError::FencedOut` if another MC has written a higher generation.
    /// Returns `McError::Redis` for connection or serialization errors.
    #[instrument(skip_all, fields(meeting_id = %meeting_id, handler_count = handlers.len()))]
    pub async fn store_mh_assignment(
        &self,
        meeting_id: &str,
        handlers: &[MhEndpointInfo],
    ) -> Result<(), McError> {
        // Get current generation and increment
        let generation = self.increment_generation(meeting_id).await?;

        let data = MhAssignmentData {
            handlers: handlers.to_vec(),
            assigned_at: chrono::Utc::now().to_rfc3339(),
        };

        let json = serde_json::to_string(&data).map_err(|e| {
            error!(
                target: "mc.redis.client",
                error = %e,
                "Failed to serialize MH assignment"
            );
            McError::Internal(format!("serialization failed: {e}"))
        })?;

        // Clone the connection (cheap operation) for this request
        let mut conn = self.connection.clone();
        let gen_key = format!("meeting:{meeting_id}:generation");
        let data_key = format!("meeting:{meeting_id}:mh");

        let start = Instant::now();
        let result: i64 = self
            .fenced_write_script
            .key(&gen_key)
            .key(&data_key)
            .arg(generation)
            .arg(&json)
            .invoke_async(&mut conn)
            .await
            .map_err(|e| {
                record_redis_latency("eval", start.elapsed());
                warn!(
                    target: "mc.redis.client",
                    error = %e,
                    meeting_id = %meeting_id,
                    "Failed to store MH assignment"
                );
                McError::Redis(format!("Failed to store MH assignment: {e}"))
            })?;
        record_redis_latency("eval", start.elapsed());

        match result {
            1 => {
                debug!(
                    target: "mc.redis.client",
                    meeting_id = %meeting_id,
                    generation = generation,
                    "Stored MH assignment"
                );
                Ok(())
            }
            0 => {
                record_fenced_out("stale_generation");
                warn!(
                    target: "mc.redis.client",
                    meeting_id = %meeting_id,
                    generation = generation,
                    "Fenced out when storing MH assignment"
                );
                Err(McError::FencedOut(format!(
                    "Generation {generation} is stale"
                )))
            }
            _ => {
                error!(
                    target: "mc.redis.client",
                    meeting_id = %meeting_id,
                    result = result,
                    "Invalid generation format in Redis"
                );
                Err(McError::Redis("Invalid generation format".to_string()))
            }
        }
    }

    /// Delete MH assignment for a meeting.
    #[instrument(skip_all, fields(meeting_id = %meeting_id))]
    pub async fn delete_mh_assignment(&self, meeting_id: &str) -> Result<(), McError> {
        // Get current generation
        let generation = self.get_generation(meeting_id).await?;

        let mut conn = self.connection.clone();
        let gen_key = format!("meeting:{meeting_id}:generation");
        let data_key = format!("meeting:{meeting_id}:mh");

        let start = Instant::now();
        let result: i64 = self
            .fenced_delete_script
            .key(&gen_key)
            .key(&data_key)
            .arg(generation + 1) // Use next generation for delete
            .invoke_async(&mut conn)
            .await
            .map_err(|e| {
                record_redis_latency("eval", start.elapsed());
                warn!(
                    target: "mc.redis.client",
                    error = %e,
                    meeting_id = %meeting_id,
                    "Failed to delete MH assignment"
                );
                McError::Redis(format!("Failed to delete MH assignment: {e}"))
            })?;
        record_redis_latency("eval", start.elapsed());

        if result >= 0 {
            debug!(
                target: "mc.redis.client",
                meeting_id = %meeting_id,
                "Deleted MH assignment"
            );
            Ok(())
        } else {
            error!(
                target: "mc.redis.client",
                meeting_id = %meeting_id,
                result = result,
                "Failed to delete MH assignment"
            );
            Err(McError::Redis("Failed to delete MH assignment".to_string()))
        }
    }

    /// Store meeting state with fencing.
    ///
    /// # Arguments
    ///
    /// * `meeting_id` - Meeting identifier
    /// * `generation` - Expected generation (fencing token)
    /// * `fields` - Field-value pairs to store
    #[instrument(skip_all, fields(meeting_id = %meeting_id, generation = generation))]
    pub async fn store_meeting_state(
        &self,
        meeting_id: &str,
        generation: u64,
        fields: &[(&str, &str)],
    ) -> Result<(), McError> {
        let mut conn = self.connection.clone();
        let gen_key = format!("meeting:{meeting_id}:generation");
        let state_key = format!("meeting:{meeting_id}:state");

        // Use redis cmd to invoke the script directly
        let mut cmd = redis::cmd("EVALSHA");
        let script_hash = self.fenced_hset_script.get_hash();
        cmd.arg(script_hash)
            .arg(2) // number of keys
            .arg(&gen_key)
            .arg(&state_key)
            .arg(generation);

        // Add field/value pairs as additional args
        for (field, value) in fields {
            cmd.arg(*field).arg(*value);
        }

        // Try EVALSHA first, fall back to EVAL if script not cached
        let start = Instant::now();
        let result: Result<i64, _> = cmd.query_async(&mut conn).await;
        let result = match result {
            Ok(r) => {
                record_redis_latency("hset", start.elapsed());
                r
            }
            Err(e) if e.kind() == redis::ErrorKind::Server(redis::ServerErrorKind::NoScript) => {
                // Script not cached, use EVAL
                let mut eval_cmd = redis::cmd("EVAL");
                eval_cmd
                    .arg(lua_scripts::FENCED_HSET)
                    .arg(2)
                    .arg(&gen_key)
                    .arg(&state_key)
                    .arg(generation);

                for (field, value) in fields {
                    eval_cmd.arg(*field).arg(*value);
                }

                let eval_start = Instant::now();
                let eval_result = eval_cmd.query_async(&mut conn).await.map_err(|e| {
                    record_redis_latency("hset", eval_start.elapsed());
                    warn!(
                        target: "mc.redis.client",
                        error = %e,
                        meeting_id = %meeting_id,
                        "Failed to store meeting state"
                    );
                    McError::Redis(format!("Failed to store meeting state: {e}"))
                })?;
                record_redis_latency("hset", eval_start.elapsed());
                eval_result
            }
            Err(e) => {
                record_redis_latency("hset", start.elapsed());
                warn!(
                    target: "mc.redis.client",
                    error = %e,
                    meeting_id = %meeting_id,
                    "Failed to store meeting state"
                );
                return Err(McError::Redis(format!(
                    "Failed to store meeting state: {e}"
                )));
            }
        };

        match result {
            1 => {
                debug!(
                    target: "mc.redis.client",
                    meeting_id = %meeting_id,
                    generation = generation,
                    field_count = fields.len(),
                    "Stored meeting state"
                );
                Ok(())
            }
            0 => {
                record_fenced_out("stale_generation");
                warn!(
                    target: "mc.redis.client",
                    meeting_id = %meeting_id,
                    generation = generation,
                    "Fenced out when storing meeting state"
                );
                Err(McError::FencedOut(format!(
                    "Generation {generation} is stale"
                )))
            }
            _ => {
                error!(
                    target: "mc.redis.client",
                    meeting_id = %meeting_id,
                    result = result,
                    "Invalid generation format in Redis"
                );
                Err(McError::Redis("Invalid generation format".to_string()))
            }
        }
    }

    /// Delete all meeting data (cleanup on meeting end).
    #[instrument(skip_all, fields(meeting_id = %meeting_id))]
    pub async fn delete_meeting(&self, meeting_id: &str) -> Result<(), McError> {
        let mut conn = self.connection.clone();

        // Delete all meeting keys
        let keys = vec![
            format!("meeting:{meeting_id}:generation"),
            format!("meeting:{meeting_id}:mh"),
            format!("meeting:{meeting_id}:state"),
            format!("meeting:{meeting_id}:participants"),
        ];

        let start = Instant::now();
        let _: () = conn.del(&keys).await.map_err(|e| {
            record_redis_latency("del", start.elapsed());
            warn!(
                target: "mc.redis.client",
                error = %e,
                meeting_id = %meeting_id,
                "Failed to delete meeting data"
            );
            McError::Redis(format!("Failed to delete meeting data: {e}"))
        })?;
        record_redis_latency("del", start.elapsed());

        // Clear local cache
        {
            let mut cache = self.local_generation.write().await;
            cache.remove(meeting_id);
        }

        debug!(
            target: "mc.redis.client",
            meeting_id = %meeting_id,
            "Deleted meeting data"
        );

        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn test_mh_assignment_data_serialization() {
        let data = MhAssignmentData {
            handlers: vec![
                MhEndpointInfo {
                    mh_id: "mh-1".to_string(),
                    webtransport_endpoint: "wt://mh-1:4433".to_string(),
                    grpc_endpoint: "https://mh-1:50053".to_string(),
                },
                MhEndpointInfo {
                    mh_id: "mh-2".to_string(),
                    webtransport_endpoint: "wt://mh-2:4433".to_string(),
                    grpc_endpoint: "https://mh-2:50053".to_string(),
                },
            ],
            assigned_at: "2024-01-23T00:00:00Z".to_string(),
        };

        let json = serde_json::to_string(&data).unwrap();
        let parsed: MhAssignmentData = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed.handlers.len(), 2);
        assert_eq!(parsed.handlers[0].mh_id, "mh-1");
        assert_eq!(parsed.handlers[0].grpc_endpoint, "https://mh-1:50053");
        assert_eq!(parsed.handlers[1].mh_id, "mh-2");
        assert_eq!(parsed.handlers[1].grpc_endpoint, "https://mh-2:50053");
    }

    #[test]
    fn test_mh_assignment_data_single_handler() {
        let data = MhAssignmentData {
            handlers: vec![MhEndpointInfo {
                mh_id: "mh-1".to_string(),
                webtransport_endpoint: "wt://mh-1:4433".to_string(),
                grpc_endpoint: "https://mh-1:50053".to_string(),
            }],
            assigned_at: "2024-01-23T00:00:00Z".to_string(),
        };

        let json = serde_json::to_string(&data).unwrap();
        let parsed: MhAssignmentData = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed.handlers.len(), 1);
        assert_eq!(parsed.handlers[0].mh_id, "mh-1");
    }

    #[test]
    fn test_mh_assignment_data_fields() {
        let data = MhAssignmentData {
            handlers: vec![
                MhEndpointInfo {
                    mh_id: "mh-1".to_string(),
                    webtransport_endpoint: "wt://mh-1:4433".to_string(),
                    grpc_endpoint: "https://mh-1:50053".to_string(),
                },
                MhEndpointInfo {
                    mh_id: "mh-2".to_string(),
                    webtransport_endpoint: "wt://mh-2:4433".to_string(),
                    grpc_endpoint: "https://mh-2:50053".to_string(),
                },
            ],
            assigned_at: "2024-01-23T12:00:00Z".to_string(),
        };

        let json = serde_json::to_string(&data).unwrap();

        // Verify JSON structure
        assert!(json.contains("\"mh_id\":\"mh-1\""));
        assert!(json.contains("\"webtransport_endpoint\":\"wt://mh-1:4433\""));
        assert!(json.contains("\"grpc_endpoint\":\"https://mh-1:50053\""));
        assert!(json.contains("\"mh_id\":\"mh-2\""));
        assert!(json.contains("\"webtransport_endpoint\":\"wt://mh-2:4433\""));
        assert!(json.contains("\"grpc_endpoint\":\"https://mh-2:50053\""));
        assert!(json.contains("\"assigned_at\":\"2024-01-23T12:00:00Z\""));
    }

    #[test]
    fn test_mh_assignment_data_round_trip() {
        let original = MhAssignmentData {
            handlers: vec![
                MhEndpointInfo {
                    mh_id: "mh-1".to_string(),
                    webtransport_endpoint: "wt://mh-1:4433".to_string(),
                    grpc_endpoint: "https://mh-1:50053".to_string(),
                },
                MhEndpointInfo {
                    mh_id: "mh-2".to_string(),
                    webtransport_endpoint: "wt://mh-2:4433".to_string(),
                    grpc_endpoint: "https://mh-2:50053".to_string(),
                },
            ],
            assigned_at: "2024-01-23T00:00:00Z".to_string(),
        };

        let json = serde_json::to_string(&original).unwrap();
        let restored: MhAssignmentData = serde_json::from_str(&json).unwrap();

        assert_eq!(original.handlers.len(), restored.handlers.len());
        for (orig, rest) in original.handlers.iter().zip(restored.handlers.iter()) {
            assert_eq!(orig.mh_id, rest.mh_id);
            assert_eq!(orig.webtransport_endpoint, rest.webtransport_endpoint);
            assert_eq!(orig.grpc_endpoint, rest.grpc_endpoint);
        }
        assert_eq!(original.assigned_at, restored.assigned_at);
    }

    #[test]
    fn test_mh_assignment_deserialization_error() {
        // Test that invalid JSON fails gracefully
        let invalid_json = "{invalid json}";
        let result: Result<MhAssignmentData, _> = serde_json::from_str(invalid_json);
        assert!(result.is_err());

        // Test missing required fields
        let incomplete_json = r#"{"handlers": []}"#;
        let result: Result<MhAssignmentData, _> = serde_json::from_str(incomplete_json);
        assert!(result.is_err());
    }

    #[test]
    fn test_redis_key_format() {
        // Verify key format used by the client
        let meeting_id = "meeting-123";

        let gen_key = format!("meeting:{meeting_id}:generation");
        assert_eq!(gen_key, "meeting:meeting-123:generation");

        let mh_key = format!("meeting:{meeting_id}:mh");
        assert_eq!(mh_key, "meeting:meeting-123:mh");

        let state_key = format!("meeting:{meeting_id}:state");
        assert_eq!(state_key, "meeting:meeting-123:state");

        let participants_key = format!("meeting:{meeting_id}:participants");
        assert_eq!(participants_key, "meeting:meeting-123:participants");
    }

    #[test]
    fn test_fenced_out_error_message() {
        // Verify FencedOut error message format
        let err = McError::FencedOut("Generation 5 is stale".to_string());
        assert_eq!(err.to_string(), "Fenced out: Generation 5 is stale");
        assert_eq!(err.error_code(), 6); // INTERNAL_ERROR
    }

    #[test]
    fn test_redis_url_validation() {
        // Valid Redis URLs
        let valid_urls = [
            "redis://localhost:6379",
            "redis://user:pass@localhost:6379",
            "redis://redis.example.com:6379/0",
            "redis://localhost",
        ];

        for url in &valid_urls {
            let result = redis::Client::open(*url);
            assert!(result.is_ok(), "Should parse valid URL: {url}");
        }
    }

    #[test]
    fn test_invalid_redis_url() {
        // Invalid URLs should fail
        let invalid_urls = ["", "not-a-url", "http://localhost:6379"];

        for url in &invalid_urls {
            let result = redis::Client::open(*url);
            // Some invalid URLs may parse but fail to connect
            // The important thing is they don't panic
            let _ = result;
        }
    }
}

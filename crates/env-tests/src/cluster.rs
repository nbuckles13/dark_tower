//! Cluster connection and health check utilities.
//!
//! This module provides the `ClusterConnection` type for validating that the local
//! kind cluster and port-forwards are available before running tests.

use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;
use thiserror::Error;

/// Cluster connection errors.
#[derive(Debug, Error)]
pub enum ClusterError {
    #[error("Service health check failed: {message}")]
    HealthCheckFailed { message: String },

    #[error("HTTP request failed: {0}")]
    HttpError(#[from] reqwest::Error),

    #[error("Invalid URL '{url}': {reason}")]
    UrlParseError { url: String, reason: String },
}

/// Service URL configuration for local development environment.
///
/// Fields store full URLs (e.g., `https://localhost:8080`) rather than bare ports.
/// Use `from_env()` to read URLs from environment variables with fallback to defaults.
#[derive(Debug, Clone)]
pub struct ClusterPorts {
    pub ac_url: String,
    pub gc_url: String,
    pub mc_webtransport_url: String,
    pub prometheus_url: String,
    pub grafana_url: String,
    pub loki_url: Option<String>,
}

impl Default for ClusterPorts {
    fn default() -> Self {
        Self {
            ac_url: "https://localhost:8082".to_string(),
            gc_url: "https://localhost:8080".to_string(),
            mc_webtransport_url: "https://localhost:4433".to_string(),
            prometheus_url: "https://localhost:9090".to_string(),
            grafana_url: "https://localhost:3000".to_string(),
            loki_url: Some("https://localhost:3100".to_string()),
        }
    }
}

impl ClusterPorts {
    /// Create `ClusterPorts` from environment variables, falling back to defaults.
    ///
    /// Reads the following env vars as full URLs:
    /// - `ENV_TEST_AC_URL` (default: `https://localhost:8082`)
    /// - `ENV_TEST_GC_URL` (default: `https://localhost:8080`)
    /// - `ENV_TEST_PROMETHEUS_URL` (default: `https://localhost:9090`)
    /// - `ENV_TEST_GRAFANA_URL` (default: `https://localhost:3000`)
    /// - `ENV_TEST_LOKI_URL` (default: `https://localhost:3100`)
    ///
    /// Every one is the ADDRESS of a forwarded port and must be `https://`:
    /// the whole cluster serves TLS only (ADR-0041).
    ///
    /// MC/MH endpoints come from GC join response, not configuration.
    pub fn from_env() -> Result<Self, ClusterError> {
        let defaults = Self::default();

        // AC's ADDRESS (a forwarded port). AC is TLS-only (ADR-0041): the address
        // is dialled and the certificate is verified for the AC service — see
        // `internal_http_client_builder`. A plaintext scheme here is a stale
        // environment, not something to dial.
        let ac_url = require_tls(
            "ENV_TEST_AC_URL",
            read_env_url("ENV_TEST_AC_URL", &defaults.ac_url)?,
        )?;
        let gc_url = require_tls(
            "ENV_TEST_GC_URL",
            read_env_url("ENV_TEST_GC_URL", &defaults.gc_url)?,
        )?;
        let prometheus_url = require_tls(
            "ENV_TEST_PROMETHEUS_URL",
            read_env_url("ENV_TEST_PROMETHEUS_URL", &defaults.prometheus_url)?,
        )?;
        let grafana_url = require_tls(
            "ENV_TEST_GRAFANA_URL",
            read_env_url("ENV_TEST_GRAFANA_URL", &defaults.grafana_url)?,
        )?;
        let loki_url = match std::env::var("ENV_TEST_LOKI_URL") {
            Ok(url) if !url.is_empty() => {
                let url = url.trim_end_matches('/').to_string();
                parse_host_port(&url)?;
                eprintln!("[env-tests] ENV_TEST_LOKI_URL = {url} (from env)");
                Some(require_tls("ENV_TEST_LOKI_URL", url)?)
            }
            _ => {
                eprintln!(
                    "[env-tests] ENV_TEST_LOKI_URL = {} (default)",
                    defaults.loki_url.as_deref().unwrap_or("<unset>")
                );
                defaults.loki_url
            }
        };

        Ok(Self {
            ac_url,
            gc_url,
            mc_webtransport_url: defaults.mc_webtransport_url,
            prometheus_url,
            grafana_url,
            loki_url,
        })
    }
}

/// A forwarded address must be `https://`: everything in the cluster serves TLS
/// only (ADR-0041). A plaintext scheme is a stale environment, not something
/// to dial.
fn require_tls(var_name: &str, url: String) -> Result<String, ClusterError> {
    if url.starts_with("https://") {
        Ok(url)
    } else {
        Err(ClusterError::UrlParseError {
            url,
            reason: format!("{var_name} must be https:// — the cluster serves TLS only (ADR-0041)"),
        })
    }
}

/// The DNS name AC's internal certificate is verified for (ADR-0041 §2). One of
/// four copies (shell, TypeScript, Prometheus, here); `scripts/setup.test.sh`
/// fails if they or AC's certificate disagree.
pub const AC_TLS_NAME: &str = "ac-service.dark-tower.svc.cluster.local";

/// The DNS name GC's internal certificate is verified for. Copies and guard as
/// [`AC_TLS_NAME`].
pub const GC_TLS_NAME: &str = "gc-service.dark-tower.svc.cluster.local";

/// The DNS name MH's internal certificate is verified for. Copies and guard as
/// [`AC_TLS_NAME`] (here the other copy is MC's `MH_GRPC_TLS_NAME`).
pub const MH_TLS_NAME: &str = "mh-service.dark-tower.svc.cluster.local";

/// The DNS name Prometheus's internal certificate is verified for. Copies and
/// guard as [`AC_TLS_NAME`].
pub const PROMETHEUS_TLS_NAME: &str = "prometheus.dark-tower-observability.svc.cluster.local";

/// The DNS name Grafana's internal certificate is verified for. Copies and
/// guard as [`AC_TLS_NAME`].
pub const GRAFANA_TLS_NAME: &str = "grafana.dark-tower-observability.svc.cluster.local";

/// The DNS name Loki's internal certificate is verified for. Copies and guard
/// as [`AC_TLS_NAME`].
pub const LOKI_TLS_NAME: &str = "loki.dark-tower-observability.svc.cluster.local";

/// Where each service's forwarded port is, for pinning its TLS name to.
#[derive(Clone, Copy)]
struct Forwarded {
    ac: std::net::SocketAddr,
    gc: std::net::SocketAddr,
    prometheus: std::net::SocketAddr,
    grafana: std::net::SocketAddr,
    loki: Option<std::net::SocketAddr>,
}

/// The internal CA bundle (PEM), read once from the cluster: the ConfigMap
/// trust-manager publishes, the same one every in-cluster client mounts.
///
/// # Panics
///
/// PRECONDITION: `kubectl` cannot read it, or it holds no certificate.
pub fn internal_ca_bundle_pem() -> &'static [u8] {
    static PEM: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    PEM.get_or_init(|| {
        let output = std::process::Command::new("kubectl")
            .args([
                "get",
                "configmap",
                "internal-ca-bundle",
                "-n",
                crate::NAMESPACE,
                "-o",
                "jsonpath={.data.ca-bundle\\.pem}",
            ])
            .output()
            .unwrap_or_else(|e| panic!("PRECONDITION: could not run kubectl: {e}"));
        assert!(
            output.status.success(),
            "PRECONDITION: could not read the internal CA bundle (ConfigMap {}/internal-ca-bundle): {}",
            crate::NAMESPACE,
            String::from_utf8_lossy(&output.stderr).trim()
        );
        assert!(
            !output.stdout.is_empty(),
            "PRECONDITION: the internal CA bundle is empty"
        );
        output.stdout
    })
}

/// [`internal_ca_bundle_pem`] as reqwest root certificates.
///
/// # Panics
///
/// PRECONDITION: the bundle is unreadable or holds no certificate.
pub fn internal_ca_certificates() -> &'static [reqwest::Certificate] {
    static CERTS: std::sync::OnceLock<Vec<reqwest::Certificate>> = std::sync::OnceLock::new();
    CERTS.get_or_init(|| {
        let certs = reqwest::Certificate::from_pem_bundle(internal_ca_bundle_pem())
            .unwrap_or_else(|e| panic!("PRECONDITION: the internal CA bundle is not PEM: {e}"));
        assert!(
            !certs.is_empty(),
            "PRECONDITION: the internal CA bundle holds no certificate"
        );
        certs
    })
}

/// A tonic channel to an internal gRPC server reached at a forwarded address
/// (`https://127.0.0.1:<port>`), over TLS 1.3, with the server's certificate
/// verified against the internal CA bundle FOR `service_name` — the same rule
/// every internal client follows (ADR-0041 §2): dial the address, verify the
/// service. The suite links no service crate, so this is its own small
/// connector rather than `common::tls`; that also means it checks the servers
/// with an independent implementation.
///
/// # Errors
///
/// A description of the URL, TCP, TLS or HTTP/2 failure.
pub async fn connect_internal_grpc(
    url: &str,
    service_name: &'static str,
    connect_timeout: Duration,
    rpc_timeout: Duration,
) -> Result<tonic::transport::Channel, String> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, ServerName};

    let mut roots = rustls::RootCertStore::empty();
    for cert in CertificateDer::pem_slice_iter(internal_ca_bundle_pem()) {
        roots
            .add(cert.map_err(|e| format!("internal CA bundle: {e}"))?)
            .map_err(|e| format!("internal CA bundle: {e}"))?;
    }
    let mut config = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .map_err(|e| e.to_string())?
    .with_root_certificates(roots)
    .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec()];
    let connector = tokio_rustls::TlsConnector::from(std::sync::Arc::new(config));
    let server_name = ServerName::try_from(service_name).map_err(|e| e.to_string())?;

    tonic::transport::Endpoint::from_shared(url.to_owned())
        .map_err(|e| e.to_string())?
        .connect_timeout(connect_timeout)
        .timeout(rpc_timeout)
        .connect_with_connector(tower::service_fn(move |uri: tonic::transport::Uri| {
            let connector = connector.clone();
            let server_name = server_name.clone();
            async move {
                // An IPv6 literal's host is bracketed in a URI; a socket
                // address is not. No port is a malformed address, not 443.
                let host = uri
                    .host()
                    .unwrap_or_default()
                    .trim_start_matches('[')
                    .trim_end_matches(']')
                    .to_owned();
                let port = uri.port_u16().ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("internal gRPC address {uri} has no port"),
                    )
                })?;
                let tcp = tokio::net::TcpStream::connect((host.as_str(), port)).await?;
                let tls = connector.connect(server_name, tcp).await?;
                Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(tls))
            }
        }))
        .await
        .map_err(|e| {
            format!(
                "{e}: {}",
                std::error::Error::source(&e).map_or_else(String::new, ToString::to_string)
            )
        })
}

/// A client builder for the suite's calls to internal services over TLS
/// (ADR-0041 §2): it trusts ONLY the internal CA bundle, and reaches AC the way
/// every host-side client does — the URL names the AC service
/// ([`AC_TLS_NAME`], which the certificate is verified for) and the connection
/// goes to AC's forwarded address (`ENV_TEST_AC_URL`). Verification is never
/// off. GC, Prometheus, Grafana and Loki are reached the same way, each by its
/// own name and forwarded address. The client speaks HTTPS only.
///
/// # Panics
///
/// PRECONDITION: the CA bundle is unreadable, or an `ENV_TEST_*_URL` is unusable.
pub fn internal_http_client_builder() -> reqwest::ClientBuilder {
    client_builder_for(forwarded_addresses())
}

/// [`internal_http_client_builder`] for explicit forwarded addresses.
fn client_builder_for(to: Forwarded) -> reqwest::ClientBuilder {
    let mut builder = reqwest::Client::builder()
        .tls_built_in_root_certs(false)
        .https_only(true)
        .resolve(AC_TLS_NAME, to.ac)
        .resolve(GC_TLS_NAME, to.gc)
        .resolve(PROMETHEUS_TLS_NAME, to.prometheus)
        .resolve(GRAFANA_TLS_NAME, to.grafana);
    if let Some(loki) = to.loki {
        builder = builder.resolve(LOKI_TLS_NAME, loki);
    }
    for cert in internal_ca_certificates() {
        builder = builder.add_root_certificate(cert.clone());
    }
    builder
}

/// The forwarded addresses (`ENV_TEST_*_URL`), resolved once per process:
/// every client the suite builds is pinned to the same ones.
fn forwarded_addresses() -> Forwarded {
    use std::net::ToSocketAddrs;
    static ADDRS: std::sync::OnceLock<Forwarded> = std::sync::OnceLock::new();
    *ADDRS.get_or_init(|| {
        let ports = ClusterPorts::from_env()
            .unwrap_or_else(|e| panic!("PRECONDITION: cluster URLs are unusable: {e}"));
        let resolve = |what: &str, url: &str| {
            let (host, port) = parse_host_port(url)
                .unwrap_or_else(|e| panic!("PRECONDITION: {what} is unusable: {e}"));
            (host.as_str(), port)
                .to_socket_addrs()
                .ok()
                .and_then(prefer_ipv4)
                .unwrap_or_else(|| {
                    panic!("PRECONDITION: {what} address {host}:{port} does not resolve")
                })
        };
        Forwarded {
            ac: resolve("ENV_TEST_AC_URL", &ports.ac_url),
            gc: resolve("ENV_TEST_GC_URL", &ports.gc_url),
            prometheus: resolve("ENV_TEST_PROMETHEUS_URL", &ports.prometheus_url),
            grafana: resolve("ENV_TEST_GRAFANA_URL", &ports.grafana_url),
            // Loki is read by one test: an address that does not resolve
            // must fail that test, not every client the suite builds.
            loki: ports.loki_url.as_deref().and_then(|url| {
                let (host, port) = parse_host_port(url).ok()?;
                (host.as_str(), port)
                    .to_socket_addrs()
                    .ok()
                    .and_then(prefer_ipv4)
            }),
        }
    })
}

/// One address to pin a forwarded service to. `localhost` resolves to `::1`
/// and `127.0.0.1`, in an order the host decides, while port-forwards and kind
/// host ports commonly listen on IPv4 only — so IPv4 wins when there is one.
fn prefer_ipv4(addrs: impl Iterator<Item = std::net::SocketAddr>) -> Option<std::net::SocketAddr> {
    let addrs: Vec<_> = addrs.collect();
    addrs
        .iter()
        .find(|a| a.is_ipv4())
        .or_else(|| addrs.first())
        .copied()
}

fn resolve_forwarded(
    what: &str,
    host: &str,
    port: u16,
) -> Result<std::net::SocketAddr, ClusterError> {
    use std::net::ToSocketAddrs;
    (host, port)
        .to_socket_addrs()
        .ok()
        .and_then(prefer_ipv4)
        .ok_or_else(|| ClusterError::HealthCheckFailed {
            message: format!("{what} address {host}:{port} does not resolve"),
        })
}

/// Read a URL from an environment variable, falling back to a default.
///
/// Validates the URL via `parse_host_port` and logs whether the value came from env or default.
fn read_env_url(var_name: &str, default: &str) -> Result<String, ClusterError> {
    match std::env::var(var_name) {
        Ok(url) if !url.is_empty() => {
            let url = url.trim_end_matches('/').to_string();
            parse_host_port(&url)?;
            eprintln!("[env-tests] {var_name} = {url} (from env)");
            Ok(url)
        }
        _ => {
            eprintln!("[env-tests] {var_name} = {default} (default)");
            Ok(default.to_string())
        }
    }
}

/// Extract host and port from a URL string for TCP health checks.
///
/// Handles `http://` and `https://` schemes, strips trailing path.
/// Defaults to port 80 for http, 443 for https when no port is specified.
pub(crate) fn parse_host_port(url: &str) -> Result<(String, u16), ClusterError> {
    let (default_port, rest) = if let Some(rest) = url.strip_prefix("https://") {
        (443u16, rest)
    } else if let Some(rest) = url.strip_prefix("http://") {
        (80u16, rest)
    } else {
        return Err(ClusterError::UrlParseError {
            url: url.to_string(),
            reason: "URL must start with http:// or https://".to_string(),
        });
    };

    if rest.contains('@') {
        return Err(ClusterError::UrlParseError {
            url: url.to_string(),
            reason: "URL must not contain credentials (@ in authority)".to_string(),
        });
    }

    // Strip path component
    let authority = rest.split('/').next().unwrap_or(rest);

    if authority.is_empty() {
        return Err(ClusterError::UrlParseError {
            url: url.to_string(),
            reason: "URL has no host".to_string(),
        });
    }

    // Handle IPv6 addresses like [::1]:8080
    if let Some(bracket_end) = authority.find(']') {
        let host = &authority[..=bracket_end];
        let port =
            if authority.len() > bracket_end + 1 && authority.as_bytes()[bracket_end + 1] == b':' {
                authority[bracket_end + 2..].parse::<u16>().map_err(|e| {
                    ClusterError::UrlParseError {
                        url: url.to_string(),
                        reason: format!("invalid port: {e}"),
                    }
                })?
            } else {
                default_port
            };
        return Ok((host.to_string(), port));
    }

    // host:port or just host
    match authority.rsplit_once(':') {
        Some((host, port_str)) => {
            let port = port_str
                .parse::<u16>()
                .map_err(|e| ClusterError::UrlParseError {
                    url: url.to_string(),
                    reason: format!("invalid port: {e}"),
                })?;
            Ok((host.to_string(), port))
        }
        None => Ok((authority.to_string(), default_port)),
    }
}

/// Connection to the local kind cluster.
///
/// Provides health check utilities and base URLs for service access.
pub struct ClusterConnection {
    pub ac_base_url: String,
    pub gc_base_url: String,
    pub mc_webtransport_url: String,
    pub prometheus_base_url: String,
    pub grafana_base_url: String,
    pub loki_base_url: Option<String>,
    http_client: reqwest::Client,
}

impl ClusterConnection {
    /// Create a new cluster connection using URLs from environment variables (or defaults).
    ///
    /// Reads `ENV_TEST_*_URL` env vars via `ClusterPorts::from_env()`.
    /// Performs TCP health checks on all required services with a 5s timeout.
    /// Returns actionable error messages if port-forwards are not detected.
    pub async fn new() -> Result<Self, ClusterError> {
        Self::new_with_ports(ClusterPorts::from_env()?).await
    }

    /// Create a new cluster connection with custom ports.
    pub async fn new_with_ports(ports: ClusterPorts) -> Result<Self, ClusterError> {
        // Check AC service connectivity
        let (ac_host, ac_port) = parse_host_port(&ports.ac_url)?;
        Self::check_tcp_port(&ac_host, ac_port)?;

        // Check GC service connectivity (optional - may not be deployed yet)
        let (gc_host, gc_port) = parse_host_port(&ports.gc_url)?;
        let _gc_available = Self::check_tcp_port(&gc_host, gc_port).is_ok();

        // Check Prometheus connectivity
        let (prom_host, prom_port) = parse_host_port(&ports.prometheus_url)?;
        Self::check_tcp_port(&prom_host, prom_port)?;

        // Check Grafana connectivity
        let (grafana_host, grafana_port) = parse_host_port(&ports.grafana_url)?;
        Self::check_tcp_port(&grafana_host, grafana_port)?;

        // Loki is read by ONE test (the log-pipeline test in 30_observability.rs),
        // so connecting never depends on it: validate the URL format but skip the
        // TCP probe. That test checks availability itself via is_loki_available()
        // (HTTP /ready) and FAILS without it.
        let loki = match ports.loki_url {
            Some(ref loki_url) => Some(parse_host_port(loki_url)?), // format only
            None => None,
        };
        // An address that does not resolve leaves Loki unpinned: the one test
        // that reads it then fails on its own `is_loki_available()`.
        let loki_addr = loki
            .as_ref()
            .and_then(|(host, port)| resolve_forwarded("Loki", host, *port).ok());

        // Pinned to the addresses of THESE ports, which is what the base URLs
        // below are built from.
        let http_client = client_builder_for(Forwarded {
            ac: resolve_forwarded("AC", &ac_host, ac_port)?,
            gc: resolve_forwarded("GC", &gc_host, gc_port)?,
            prometheus: resolve_forwarded("Prometheus", &prom_host, prom_port)?,
            grafana: resolve_forwarded("Grafana", &grafana_host, grafana_port)?,
            loki: loki_addr,
        })
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| ClusterError::HealthCheckFailed {
            message: format!("Failed to create HTTP client: {}", e),
        })?;

        Ok(Self {
            // What the suite requests: the AC SERVICE name (what its certificate
            // is verified for) on the forwarded port. `internal_http_client_builder`
            // routes that name to the forwarded address.
            ac_base_url: format!("https://{AC_TLS_NAME}:{ac_port}"),
            gc_base_url: format!("https://{GC_TLS_NAME}:{gc_port}"),
            mc_webtransport_url: ports.mc_webtransport_url,
            // The observability stack likewise: each by the name its
            // certificate is verified for, on its forwarded port.
            prometheus_base_url: format!("https://{PROMETHEUS_TLS_NAME}:{prom_port}"),
            grafana_base_url: format!("https://{GRAFANA_TLS_NAME}:{grafana_port}"),
            loki_base_url: loki.map(|(_, port)| format!("https://{LOKI_TLS_NAME}:{port}")),
            http_client,
        })
    }

    /// Check if a TCP port is reachable on the given host.
    ///
    /// Resolves hostnames via DNS (supports both IP addresses and names like
    /// `host.containers.internal`). Uses a 5 second timeout for the connection attempt.
    fn check_tcp_port(host: &str, port: u16) -> Result<(), ClusterError> {
        let addr_str = format!("{}:{}", host, port);
        let addr = addr_str
            .to_socket_addrs()
            .map_err(|e| ClusterError::HealthCheckFailed {
                message: format!("Cannot resolve '{}': {}", addr_str, e),
            })?
            .next()
            .ok_or_else(|| ClusterError::HealthCheckFailed {
                message: format!("No addresses found for '{}'", addr_str),
            })?;

        tcp_accepts(&addr, Duration::from_secs(5)).map_err(|e| {
            ClusterError::HealthCheckFailed {
                message: format!(
                    "Port-forward not detected on {}:{}. Run './infra/kind/scripts/setup.sh' to start port-forwards. TCP error: {}",
                    host, port, e
                ),
            }
        })?;

        Ok(())
    }

    /// Get the HTTP client for making requests.
    pub fn http_client(&self) -> &reqwest::Client {
        &self.http_client
    }

    /// Check if the AC service health endpoint is responding.
    pub async fn check_ac_health(&self) -> Result<(), ClusterError> {
        let health_url = format!("{}/health", self.ac_base_url);

        let response = self.http_client.get(&health_url).send().await?;

        if !response.status().is_success() {
            return Err(ClusterError::HealthCheckFailed {
                message: format!("AC health endpoint returned status {}", response.status()),
            });
        }

        Ok(())
    }

    /// Check if the GC service health endpoint is responding.
    ///
    /// GC health endpoint is at `/health` (not versioned).
    /// Source of truth: `crates/gc-service/src/routes/mod.rs`
    pub async fn check_gc_health(&self) -> Result<(), ClusterError> {
        let health_url = format!("{}/health", self.gc_base_url);

        let response = self.http_client.get(&health_url).send().await?;

        if !response.status().is_success() {
            return Err(ClusterError::HealthCheckFailed {
                message: format!("GC health endpoint returned status {}", response.status()),
            });
        }

        Ok(())
    }

    /// Check if the GC service is available.
    ///
    /// Returns true if GC port-forward is detected and health check passes.
    pub async fn is_gc_available(&self) -> bool {
        self.check_gc_health().await.is_ok()
    }

    /// Get the MC WebTransport URL for pod-0 (`mc-service-0`).
    ///
    /// This returns a hardcoded URL for pod-0 (port 4433). For positive join
    /// flow tests, use the pod-specific `webtransport_endpoint` from the GC
    /// join response instead, since GC may assign the meeting to any MC pod.
    ///
    /// This method is appropriate for negative tests (e.g., invalid token
    /// rejection) that don't go through GC join and just need any MC pod.
    ///
    /// MC availability cannot be probed at initialization time because MC
    /// uses QUIC (UDP), not TCP. Tests that require MC should attempt to
    /// connect and handle connection failures gracefully.
    pub fn mc_webtransport_url(&self) -> &str {
        &self.mc_webtransport_url
    }

    /// Check if the AC service ready endpoint is responding.
    pub async fn check_ac_ready(&self) -> Result<(), ClusterError> {
        let ready_url = format!("{}/ready", self.ac_base_url);

        let response = self.http_client.get(&ready_url).send().await?;

        if !response.status().is_success() {
            return Err(ClusterError::HealthCheckFailed {
                message: format!("AC ready endpoint returned status {}", response.status()),
            });
        }

        Ok(())
    }

    /// Check if Prometheus is reachable.
    pub async fn check_prometheus(&self) -> Result<(), ClusterError> {
        let prometheus_url = format!("{}/api/v1/status/config", self.prometheus_base_url);

        let response = self.http_client.get(&prometheus_url).send().await?;

        if !response.status().is_success() {
            return Err(ClusterError::HealthCheckFailed {
                message: format!("Prometheus returned status {}", response.status()),
            });
        }

        Ok(())
    }

    /// Check if Grafana is reachable.
    pub async fn check_grafana(&self) -> Result<(), ClusterError> {
        let grafana_url = format!("{}/api/health", self.grafana_base_url);

        let response = self.http_client.get(&grafana_url).send().await?;

        if !response.status().is_success() {
            return Err(ClusterError::HealthCheckFailed {
                message: format!("Grafana returned status {}", response.status()),
            });
        }

        Ok(())
    }

    /// Check if Loki is available.
    ///
    /// Returns true if Loki was detected during initialization and is responding.
    pub async fn is_loki_available(&self) -> bool {
        if let Some(loki_url) = &self.loki_base_url {
            let ready_url = format!("{}/ready", loki_url);

            self.http_client
                .get(&ready_url)
                .send()
                .await
                .map(|r| r.status().is_success())
                .unwrap_or(false)
        } else {
            false
        }
    }
}

/// Does something accept a TCP connection at `addr` within `timeout`? The ONE
/// TCP-accept probe in this crate (the cluster port-forward check above, and
/// the env-test MH gRPC forward's readiness in `fixtures/mh_grpc.rs`).
///
/// # Errors
/// The connection attempt failed or timed out.
pub(crate) fn tcp_accepts(addr: &std::net::SocketAddr, timeout: Duration) -> std::io::Result<()> {
    TcpStream::connect_timeout(addr, timeout).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    #[test]
    fn test_default_ports() {
        let ports = ClusterPorts::default();
        assert_eq!(ports.ac_url, "https://localhost:8082");
        assert_eq!(ports.gc_url, "https://localhost:8080");
        assert_eq!(ports.mc_webtransport_url, "https://localhost:4433");
        assert_eq!(ports.prometheus_url, "https://localhost:9090");
        assert_eq!(ports.grafana_url, "https://localhost:3000");
        assert_eq!(ports.loki_url, Some("https://localhost:3100".to_string()));
    }

    #[test]
    #[serial]
    fn test_from_env_defaults() {
        // Clear any env vars that might be set
        std::env::remove_var("ENV_TEST_AC_URL");
        std::env::remove_var("ENV_TEST_GC_URL");
        std::env::remove_var("ENV_TEST_PROMETHEUS_URL");
        std::env::remove_var("ENV_TEST_GRAFANA_URL");
        std::env::remove_var("ENV_TEST_LOKI_URL");

        let ports = ClusterPorts::from_env().expect("from_env should succeed with defaults");
        let defaults = ClusterPorts::default();
        assert_eq!(ports.ac_url, defaults.ac_url);
        assert_eq!(ports.gc_url, defaults.gc_url);
        assert_eq!(ports.mc_webtransport_url, defaults.mc_webtransport_url);
        assert_eq!(ports.prometheus_url, defaults.prometheus_url);
        assert_eq!(ports.grafana_url, defaults.grafana_url);
        assert_eq!(ports.loki_url, defaults.loki_url);
    }

    /// AC serves TLS only (ADR-0041): a plaintext AC address is a stale
    /// environment and is refused, never dialled.
    #[test]
    #[serial]
    fn test_from_env_refuses_a_plaintext_ac_url() {
        std::env::set_var("ENV_TEST_AC_URL", "http://host.containers.internal:24200");
        let result = ClusterPorts::from_env();
        std::env::remove_var("ENV_TEST_AC_URL");
        let error = result.expect_err("a plaintext AC URL must be refused");
        assert!(
            error.to_string().contains("ENV_TEST_AC_URL must be https"),
            "{error}"
        );
    }

    #[test]
    #[serial]
    fn test_from_env_custom() {
        std::env::set_var("ENV_TEST_AC_URL", "https://host.containers.internal:24200");
        std::env::set_var("ENV_TEST_GC_URL", "https://host.containers.internal:24201");
        std::env::set_var(
            "ENV_TEST_PROMETHEUS_URL",
            "https://host.containers.internal:24300",
        );
        std::env::set_var(
            "ENV_TEST_GRAFANA_URL",
            "https://host.containers.internal:24301",
        );
        std::env::set_var(
            "ENV_TEST_LOKI_URL",
            "https://host.containers.internal:24302",
        );

        let ports = ClusterPorts::from_env().expect("from_env should succeed with env vars");
        assert_eq!(ports.ac_url, "https://host.containers.internal:24200");
        assert_eq!(ports.gc_url, "https://host.containers.internal:24201");
        // MC should remain at default — not configurable via env
        assert_eq!(ports.mc_webtransport_url, "https://localhost:4433");
        assert_eq!(
            ports.prometheus_url,
            "https://host.containers.internal:24300"
        );
        assert_eq!(ports.grafana_url, "https://host.containers.internal:24301");
        assert_eq!(
            ports.loki_url,
            Some("https://host.containers.internal:24302".to_string())
        );

        // Clean up
        std::env::remove_var("ENV_TEST_AC_URL");
        std::env::remove_var("ENV_TEST_GC_URL");
        std::env::remove_var("ENV_TEST_PROMETHEUS_URL");
        std::env::remove_var("ENV_TEST_GRAFANA_URL");
        std::env::remove_var("ENV_TEST_LOKI_URL");
    }

    #[test]
    #[serial]
    fn test_from_env_rejects_non_http_scheme() {
        std::env::set_var("ENV_TEST_AC_URL", "ftp://evil.example.com:8080");

        let result = ClusterPorts::from_env();
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("must start with http:// or https://"),
            "error: {err}"
        );

        std::env::remove_var("ENV_TEST_AC_URL");
    }

    #[test]
    #[serial]
    fn test_from_env_rejects_credentials_in_url() {
        std::env::set_var("ENV_TEST_GC_URL", "http://user:pass@evil.example.com:8080");

        let result = ClusterPorts::from_env();
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("must not contain credentials"), "error: {err}");

        std::env::remove_var("ENV_TEST_GC_URL");
    }

    #[test]
    #[serial]
    fn test_from_env_partial() {
        std::env::set_var("ENV_TEST_AC_URL", "https://host.containers.internal:24200");
        std::env::set_var("ENV_TEST_GC_URL", "https://host.containers.internal:24201");
        std::env::remove_var("ENV_TEST_PROMETHEUS_URL");
        std::env::remove_var("ENV_TEST_GRAFANA_URL");
        std::env::remove_var("ENV_TEST_LOKI_URL");

        let ports =
            ClusterPorts::from_env().expect("from_env should succeed with partial env vars");
        let defaults = ClusterPorts::default();
        assert_eq!(ports.ac_url, "https://host.containers.internal:24200");
        assert_eq!(ports.gc_url, "https://host.containers.internal:24201");
        assert_eq!(ports.mc_webtransport_url, defaults.mc_webtransport_url);
        assert_eq!(ports.prometheus_url, defaults.prometheus_url);
        assert_eq!(ports.grafana_url, defaults.grafana_url);
        assert_eq!(ports.loki_url, defaults.loki_url);

        std::env::remove_var("ENV_TEST_AC_URL");
        std::env::remove_var("ENV_TEST_GC_URL");
    }

    #[test]
    #[serial]
    fn test_from_env_strips_trailing_slash() {
        std::env::set_var("ENV_TEST_AC_URL", "https://host.containers.internal:24200/");

        let ports = ClusterPorts::from_env().expect("from_env should succeed");
        assert_eq!(ports.ac_url, "https://host.containers.internal:24200");

        std::env::remove_var("ENV_TEST_AC_URL");
    }

    #[test]
    fn test_parse_host_port_http() {
        let (host, port) = parse_host_port("http://localhost:8080").unwrap();
        assert_eq!(host, "localhost");
        assert_eq!(port, 8080);
    }

    #[test]
    fn test_parse_host_port_https() {
        let (host, port) = parse_host_port("https://localhost:4433").unwrap();
        assert_eq!(host, "localhost");
        assert_eq!(port, 4433);
    }

    #[test]
    fn test_parse_host_port_default_http() {
        let (host, port) = parse_host_port("http://example.com").unwrap();
        assert_eq!(host, "example.com");
        assert_eq!(port, 80);
    }

    #[test]
    fn test_parse_host_port_default_https() {
        let (host, port) = parse_host_port("https://example.com").unwrap();
        assert_eq!(host, "example.com");
        assert_eq!(port, 443);
    }

    #[test]
    fn test_parse_host_port_with_path() {
        let (host, port) = parse_host_port("http://localhost:9090/api/v1").unwrap();
        assert_eq!(host, "localhost");
        assert_eq!(port, 9090);
    }

    #[test]
    fn test_parse_host_port_container_internal() {
        let (host, port) = parse_host_port("https://host.containers.internal:24200").unwrap();
        assert_eq!(host, "host.containers.internal");
        assert_eq!(port, 24200);
    }

    #[test]
    fn test_parse_host_port_ipv6_with_port() {
        let (host, port) = parse_host_port("http://[::1]:8080").unwrap();
        assert_eq!(host, "[::1]");
        assert_eq!(port, 8080);
    }

    #[test]
    fn test_parse_host_port_ipv6_default_port() {
        let (host, port) = parse_host_port("http://[::1]").unwrap();
        assert_eq!(host, "[::1]");
        assert_eq!(port, 80);
    }

    #[test]
    fn test_parse_host_port_rejects_non_http() {
        let result = parse_host_port("ftp://localhost:21");
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("must start with http:// or https://"),
            "error: {err}"
        );
    }

    #[test]
    fn test_parse_host_port_rejects_credentials() {
        let result = parse_host_port("http://admin:secret@localhost:8080");
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("must not contain credentials"), "error: {err}");
    }

    #[test]
    fn test_parse_host_port_rejects_empty_host() {
        let result = parse_host_port("http://");
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("no host"), "error: {err}");
    }

    #[test]
    fn test_parse_host_port_rejects_invalid_port() {
        let result = parse_host_port("http://localhost:notaport");
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("invalid port"), "error: {err}");
    }

    #[test]
    fn test_parse_host_port_rejects_file_scheme() {
        assert!(parse_host_port("file:///etc/passwd").is_err());
    }
}

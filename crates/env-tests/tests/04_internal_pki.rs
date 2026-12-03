//! P0 Smoke Tests: Internal PKI (ADR-0041 §1)
//!
//! Every internal service class has a server certificate, and every namespace
//! that runs internal clients has the CA bundle. This asserts the two fit
//! together, against the LIVE cluster, the way a client will check them:
//!
//! - each class's certificate (Secret `<class>-internal-tls`, key `tls.crt`)
//!   verifies against the bundle (ConfigMap `internal-ca-bundle`, key
//!   `ca-bundle.pem`) in its own namespace, for that class's DNS name;
//! - the same certificate does NOT verify for another class's name, which is
//!   what stops one service class answering as another.
//!
//! The verifier is rustls's WebPKI server verifier with the ring provider — the
//! one the internal clients use — so "it chains" here means what it will mean
//! on a connection, including validity dates and the server-auth usage.
//!
//! Only the certificate (`tls.crt`) is extracted and used. `kubectl` still
//! fetches the whole Secret to do that, so this test's identity can read the
//! Secrets; it never prints or keeps `tls.key`.
//!
//! The class list is the specification (ADR-0041 §1), deliberately not derived
//! from the cluster's Certificate objects: a class whose Certificate was never
//! declared must fail here, not be skipped.
//!
//! Edge-sum (concurrent Σ P×(N+M)): 0

#![cfg(feature = "smoke")]

use base64::Engine as _;
use rustls::client::danger::ServerCertVerifier;
use rustls::client::WebPkiServerVerifier;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::RootCertStore;
use std::process::Command;
use std::sync::Arc;

const SERVICES_NS: &str = env_tests::NAMESPACE;
const OBSERVABILITY_NS: &str = "dark-tower-observability";
const BUNDLE_CONFIGMAP: &str = "internal-ca-bundle";
const BUNDLE_KEY: &str = "ca-bundle.pem";

/// Every internal service class and the namespace it runs in (ADR-0041 §1).
const CLASSES: &[(&str, &str)] = &[
    ("ac-service", SERVICES_NS),
    ("gc-service", SERVICES_NS),
    ("mc-service", SERVICES_NS),
    ("mh-service", SERVICES_NS),
    ("postgres", SERVICES_NS),
    ("redis", SERVICES_NS),
    ("otel-collector", SERVICES_NS),
    ("prometheus", OBSERVABILITY_NS),
    ("grafana", OBSERVABILITY_NS),
    ("loki", OBSERVABILITY_NS),
    ("node-exporter", OBSERVABILITY_NS),
    ("kube-state-metrics", OBSERVABILITY_NS),
];

/// `kubectl get <kind> <name> -n <ns> -o jsonpath=<path>`, never skipping.
fn kubectl_field(kind: &str, name: &str, ns: &str, jsonpath: &str) -> String {
    let output = Command::new("kubectl")
        .args([
            "get",
            kind,
            name,
            "-n",
            ns,
            "-o",
            &format!("jsonpath={jsonpath}"),
        ])
        .output()
        .unwrap_or_else(|e| panic!("PRECONDITION: could not run kubectl: {e}"));
    assert!(
        output.status.success(),
        "kubectl get {kind} {name} -n {ns} failed (exit {:?}): {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    assert!(!value.is_empty(), "{kind} {ns}/{name} has no {jsonpath}");
    value
}

/// A verifier that trusts exactly the bundle published in `ns`.
fn bundle_verifier(ns: &str) -> Arc<WebPkiServerVerifier> {
    let pem = kubectl_field(
        "configmap",
        BUNDLE_CONFIGMAP,
        ns,
        &format!("{{.data.{}}}", BUNDLE_KEY.replace('.', "\\.")),
    );
    let mut roots = RootCertStore::empty();
    for cert in CertificateDer::pem_slice_iter(pem.as_bytes()) {
        let cert = cert.unwrap_or_else(|e| panic!("{ns}/{BUNDLE_CONFIGMAP}: bad PEM: {e}"));
        roots
            .add(cert)
            .unwrap_or_else(|e| panic!("{ns}/{BUNDLE_CONFIGMAP}: not a usable CA: {e}"));
    }
    assert!(
        !roots.is_empty(),
        "{ns}/{BUNDLE_CONFIGMAP} holds no CA certificate"
    );
    WebPkiServerVerifier::builder_with_provider(
        Arc::new(roots),
        Arc::new(rustls::crypto::ring::default_provider()),
    )
    .build()
    .unwrap_or_else(|e| panic!("could not build a verifier from {ns}/{BUNDLE_CONFIGMAP}: {e}"))
}

/// The class's certificate chain (leaf first), from the PUBLIC key of its Secret.
fn class_chain(class: &str, ns: &str) -> Vec<CertificateDer<'static>> {
    let secret = format!("{class}-internal-tls");
    let b64 = kubectl_field("secret", &secret, ns, "{.data.tls\\.crt}");
    let pem = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .unwrap_or_else(|e| panic!("{ns}/{secret} tls.crt is not base64: {e}"));
    let chain: Vec<_> = CertificateDer::pem_slice_iter(&pem)
        .map(|c| c.unwrap_or_else(|e| panic!("{ns}/{secret} tls.crt: bad PEM: {e}")))
        .collect();
    assert!(
        !chain.is_empty(),
        "{ns}/{secret} tls.crt holds no certificate"
    );
    chain
}

fn verify(
    verifier: &WebPkiServerVerifier,
    chain: &[CertificateDer<'static>],
    name: &str,
) -> Result<(), rustls::Error> {
    let (leaf, intermediates) = chain.split_first().expect("non-empty chain");
    let server_name =
        ServerName::try_from(name.to_string()).unwrap_or_else(|e| panic!("bad name {name}: {e}"));
    verifier
        .verify_server_cert(leaf, intermediates, &server_name, &[], UnixTime::now())
        .map(|_| ())
}

fn fqdn(class: &str, ns: &str) -> String {
    format!("{class}.{ns}.svc.cluster.local")
}

#[test]
fn every_internal_certificate_verifies_against_the_bundle_for_its_own_name() {
    let mut failures = Vec::new();
    for ns in [SERVICES_NS, OBSERVABILITY_NS] {
        let verifier = bundle_verifier(ns);
        for (class, _) in CLASSES.iter().filter(|(_, n)| *n == ns) {
            let chain = class_chain(class, ns);
            // The short name and the FQDN: both are how clients address a class.
            for name in [(*class).to_string(), fqdn(class, ns)] {
                if let Err(e) = verify(&verifier, &chain, &name) {
                    failures.push(format!("{ns}/{class} as {name}: {e}"));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "internal certificates that do not verify against {BUNDLE_CONFIGMAP}:\n  {}",
        failures.join("\n  ")
    );
}

#[test]
fn an_internal_certificate_does_not_verify_as_another_class() {
    let mut accepted = Vec::new();
    for (class, ns) in CLASSES {
        let verifier = bundle_verifier(ns);
        let chain = class_chain(class, ns);
        // Every other class, in either namespace, by both names a client uses.
        for (other, other_ns) in CLASSES.iter().filter(|(o, _)| o != class) {
            for name in [(*other).to_string(), fqdn(other, other_ns)] {
                if verify(&verifier, &chain, &name).is_ok() {
                    accepted.push(format!("{ns}/{class} verified as {name}"));
                }
            }
        }
    }
    assert!(
        accepted.is_empty(),
        "a class's certificate must name only that class:\n  {}",
        accepted.join("\n  ")
    );
}

//! `Validate online` on Linux: the v1 flow of [`nfua_probe_core::validate`] over HTTPS.
//!
//! The transport is `ureq` on rustls with the `ring` provider and Mozilla's roots built in, so
//! the probe links no `libssl` and validates the same on every distribution. It runs only when
//! the user asks (the button, or `--validate`), on its own thread; nothing else ever talks to
//! the network.

use std::sync::Arc;
use std::time::Duration;

use nfua_probe_core::privacy::Scrubber;
use nfua_probe_core::summary::ProbeSummary;
use nfua_probe_core::validate::{self, Reply, Transport, Validated, ValidateError};

pub struct Https {
    agent: ureq::Agent,
}

impl Https {
    pub fn new() -> Self {
        // `ring` is deprecated upstream only for lacking post-quantum key exchange; it keeps the
        // probe free of a CMake-built C crypto library, and TLS 1.3 with X25519 is what the
        // validation endpoint needs.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let tls = ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::Rustls)
            .root_certs(ureq::tls::RootCerts::WebPki)
            .unversioned_rustls_crypto_provider(Arc::new(provider))
            .build();
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(15)))
            .http_status_as_error(false)
            .max_redirects(0)
            .user_agent(validate::CLIENT_VERSION)
            .tls_config(tls)
            .build()
            .into();
        Self { agent }
    }
}

impl Default for Https {
    fn default() -> Self {
        Self::new()
    }
}

impl Transport for Https {
    fn post_json(&mut self, url: &str, body: &str) -> Result<Reply, String> {
        let mut resp = self
            .agent
            .post(url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .send(body)
            .map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        let body = resp.body_mut().with_config().limit(1 << 20).read_to_string().map_err(|e| e.to_string())?;
        Ok(Reply { status, body })
    }
}

/// The user, home and machine names of this session.
pub fn scrubber() -> Scrubber {
    let mut s = Scrubber::from_env();
    if let Ok(h) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
        s.add(h.trim());
    }
    s
}

/// Validate `summary` against `base` (nfuaos.org, or a loopback test server from
/// `--test-api-base`); blocking, call off the UI thread.
pub fn validate(summary: &ProbeSummary, handle: &str, base: &str) -> Result<Validated, ValidateError> {
    if base != validate::DEFAULT_API_BASE && validate::test_api_base(base).as_deref() != Some(base) {
        return Err(ValidateError::Network("submissions go to https://nfuaos.org only".into()));
    }
    validate::run(&mut Https::new(), base, summary, handle, &scrubber())
}

//! Isolated HTTP/HTTPS client wrapper (rustls with system root certificates).
//!
//! All outbound provider requests go through this module so the TLS stack can be
//! swapped in one place if required (§11 P1).

use std::time::Duration;

use reqwest::Client;

/// Build an outbound HTTP/HTTPS client using the system root certificates.
pub fn build_client(timeout: Duration) -> Result<Client, reqwest::Error> {
    Client::builder()
        .timeout(timeout)
        .user_agent(concat!(
            "penatia-insights-collector/",
            env!("CARGO_PKG_VERSION")
        ))
        .build()
}

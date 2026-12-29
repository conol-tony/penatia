//! Isolated HTTP/HTTPS client wrapper (rustls with system root certificates)
//! plus retry, backoff, jitter, and `Retry-After` handling.
//!
//! All outbound provider requests go through this module so the TLS stack can be
//! swapped in one place if required (§11 P1).

use std::time::Duration;

use rand::RngExt;
use reqwest::{Client, Method, RequestBuilder, StatusCode};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc2822;

use crate::redact::redact_error;
use crate::types::FetchError;

/// Retry configuration for transient HTTP failures (429, 5xx, timeouts, network errors).
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    pub max_attempts: usize,
    pub base_delay: Duration,
    pub max_delay: Duration,
    pub max_jitter: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 4,
            base_delay: Duration::from_secs(2),
            max_delay: Duration::from_secs(60),
            max_jitter: Duration::from_millis(500),
        }
    }
}

impl RetryPolicy {
    /// Fast deterministic policy for unit and stub-server tests.
    pub fn fast_for_tests() -> Self {
        Self {
            max_attempts: 3,
            base_delay: Duration::from_millis(10),
            max_delay: Duration::from_millis(50),
            max_jitter: Duration::ZERO,
        }
    }

    /// Compute exponential backoff delay for zero-based attempt `attempt` (0, 1, 2, ...).
    pub fn delay_for(&self, attempt: usize, retry_after_s: Option<u64>) -> Duration {
        if let Some(secs) = retry_after_s {
            return Duration::from_secs(secs).min(self.max_delay);
        }
        let mult = 1_u32.checked_shl(attempt.min(10) as u32).unwrap_or(u32::MAX);
        let exp = self.base_delay.saturating_mul(mult).min(self.max_delay);
        if self.max_jitter.is_zero() {
            return exp;
        }
        let jitter_ms = rand::rng().random_range(0..=self.max_jitter.as_millis() as u64);
        exp.saturating_add(Duration::from_millis(jitter_ms))
            .min(self.max_delay)
    }
}

/// Successful HTTP response payload (never persisted raw).
#[derive(Debug, Clone)]
pub struct HttpTextResponse {
    pub status: u16,
    pub body: String,
    pub link_header: Option<String>,
}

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

/// Parse HTTP `Retry-After` header (either integer seconds or IMF-fixdate / RFC 2822).
pub fn parse_retry_after(value: &str, now_utc: OffsetDateTime) -> Option<u64> {
    let trimmed = value.trim();
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(secs);
    }
    if let Ok(dt) = OffsetDateTime::parse(trimmed, &Rfc2822) {
        let diff = (dt - now_utc).whole_seconds();
        return Some(diff.max(0) as u64);
    }
    None
}

/// Execute an HTTP request with retry/backoff on 429, 5xx, and transport errors.
///
/// - Never retries 401 or 403 (immediately returns `ErrorKind::Auth`).
/// - Redacts all error messages against `secrets`, never including raw bodies or query strings.
pub async fn send_with_retry<F>(
    client: &Client,
    method: Method,
    url: &str,
    policy: RetryPolicy,
    secrets: &[&str],
    mut configure: F,
) -> Result<HttpTextResponse, FetchError>
where
    F: FnMut(RequestBuilder) -> RequestBuilder,
{
    let attempts = policy.max_attempts.max(1);
    let mut last_err: Option<FetchError> = None;

    for attempt in 0..attempts {
        let req = configure(client.request(method.clone(), url));
        match req.send().await {
            Ok(resp) => {
                let status = resp.status();
                let retry_after = resp
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| parse_retry_after(s, OffsetDateTime::now_utc()));
                let link_header = resp
                    .headers()
                    .get(reqwest::header::LINK)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);

                if status.is_success() {
                    let body = resp.text().await.map_err(|e| {
                        FetchError::network(redact_error(
                            &format!("failed reading response body from {url}: {e}"),
                            secrets,
                        ))
                    })?;
                    return Ok(HttpTextResponse {
                        status: status.as_u16(),
                        body,
                        link_header,
                    });
                }

                let code = i32::from(status.as_u16());
                let safe_msg = redact_error(
                    &format!("HTTP {code} from {url}"),
                    secrets,
                );

                // Never retry auth errors (401/403).
                if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
                    return Err(FetchError::auth(
                        Some(code),
                        format!("HTTP {code} authentication failed; check token ({safe_msg})"),
                    ));
                }

                if status == StatusCode::TOO_MANY_REQUESTS {
                    let err = FetchError::rate_limited(Some(code), retry_after, safe_msg);
                    if attempt + 1 < attempts {
                        let delay = policy.delay_for(attempt, retry_after);
                        tokio::time::sleep(delay).await;
                        last_err = Some(err);
                        continue;
                    }
                    return Err(err);
                }

                if status.is_server_error() {
                    let err = FetchError::upstream(Some(code), safe_msg);
                    if attempt + 1 < attempts {
                        let delay = policy.delay_for(attempt, retry_after);
                        tokio::time::sleep(delay).await;
                        last_err = Some(err);
                        continue;
                    }
                    return Err(err);
                }

                // Other 4xx errors are non-retryable upstream failures.
                return Err(FetchError::upstream(Some(code), safe_msg));
            }
            Err(e) => {
                let msg = redact_error(&format!("request error for {url}: {e}"), secrets);
                let err = FetchError::network(msg);
                if attempt + 1 < attempts {
                    let delay = policy.delay_for(attempt, None);
                    tokio::time::sleep(delay).await;
                    last_err = Some(err);
                    continue;
                }
                return Err(err);
            }
        }
    }

    Err(last_err.unwrap_or_else(|| FetchError::network("request failed after retries")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::parse_rfc3339;

    #[test]
    fn backoff_and_retry_after() {
        let policy = RetryPolicy {
            max_attempts: 4,
            base_delay: Duration::from_secs(2),
            max_delay: Duration::from_secs(30),
            max_jitter: Duration::ZERO,
        };
        assert_eq!(policy.delay_for(0, None), Duration::from_secs(2));
        assert_eq!(policy.delay_for(1, None), Duration::from_secs(4));
        assert_eq!(policy.delay_for(2, None), Duration::from_secs(8));
        assert_eq!(policy.delay_for(5, None), Duration::from_secs(30));
        assert_eq!(policy.delay_for(0, Some(15)), Duration::from_secs(15));
        assert_eq!(policy.delay_for(0, Some(120)), Duration::from_secs(30));

        let now = parse_rfc3339("2026-12-28T01:00:00Z").unwrap();
        assert_eq!(parse_retry_after("42", now), Some(42));
        assert_eq!(
            parse_retry_after("Mon, 28 Dec 2026 01:01:30 GMT", now),
            Some(90)
        );
    }
}

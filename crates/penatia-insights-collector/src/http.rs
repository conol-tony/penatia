//! Isolated HTTP/HTTPS client wrapper (rustls with system root certificates)
//! plus retry, backoff, jitter, `Retry-After`, redirect blocking, loopback guard,
//! and cancellation-aware execution.
//!
//! All outbound provider requests go through this module so the TLS stack can be
//! swapped in one place if required (§11 P1).

use std::time::Duration;

use rand::RngExt;
use reqwest::{Client, Method, RequestBuilder, StatusCode, redirect};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc2822;
use tokio::sync::watch;

use crate::adapters::validate_loopback_url;
use crate::redact::redact_error;
use crate::types::FetchError;

/// Retry configuration for transient HTTP failures (429, 5xx, timeouts, network/body errors).
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    pub max_attempts: usize,
    pub base_delay: Duration,
    pub max_delay: Duration,
    pub max_jitter: Duration,
    /// Maximum Retry-After duration to wait inline before deferring durably via `next_attempt_at`.
    pub max_inline_retry_after: Duration,
    /// Read a 403 that carries `Retry-After` or `x-ratelimit-remaining: 0` as a rate limit. Only
    /// GitHub documents this; for every other provider a 403 is a credential error.
    pub forbidden_can_be_rate_limit: bool,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 4,
            base_delay: Duration::from_secs(2),
            max_delay: Duration::from_secs(60),
            max_jitter: Duration::from_millis(500),
            max_inline_retry_after: Duration::from_secs(60),
            forbidden_can_be_rate_limit: false,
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
            max_inline_retry_after: Duration::from_secs(2),
            forbidden_can_be_rate_limit: false,
        }
    }

    /// Single-attempt policy with no retries (used by bounded live smoke probes).
    pub fn single_attempt() -> Self {
        Self {
            max_attempts: 1,
            base_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
            max_jitter: Duration::ZERO,
            max_inline_retry_after: Duration::ZERO,
            forbidden_can_be_rate_limit: false,
        }
    }

    /// Compute exponential backoff delay for zero-based attempt `attempt` (0, 1, 2, ...).
    pub fn backoff_delay_for(&self, attempt: usize) -> Duration {
        let mult = 1_u32
            .checked_shl(attempt.min(10) as u32)
            .unwrap_or(u32::MAX);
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
    /// Empty when the provider answered 304 to a request with `If-None-Match`.
    pub body: String,
    /// All `Link` header fields, joined with commas (RFC 9110 §5.3).
    pub link_header: Option<String>,
    pub etag: Option<String>,
}

/// Build a production outbound HTTPS-only client using system root certificates.
///
/// Enforces `https_only(true)` and disables redirects (`Policy::none()`) so custom
/// credential headers can never be sent over plaintext HTTP or forwarded across redirects.
pub fn build_production_client(timeout: Duration) -> Result<Client, reqwest::Error> {
    Client::builder()
        .timeout(timeout)
        .https_only(true)
        .redirect(redirect::Policy::none())
        .user_agent(concat!(
            "penatia-insights-collector/",
            env!("CARGO_PKG_VERSION")
        ))
        .build()
}

/// Build an offline test/testbed HTTP client (allows loopback HTTP; redirects disabled).
///
/// Callers must pass `loopback_only: true` on `ProviderEndpoints` / `send_with_retry`.
pub fn build_offline_client(timeout: Duration) -> Result<Client, reqwest::Error> {
    Client::builder()
        .timeout(timeout)
        .redirect(redirect::Policy::none())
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

/// Parse `x-ratelimit-reset` (Unix epoch seconds) into seconds to wait from `now_utc`.
fn parse_ratelimit_reset(value: &str, now_utc: OffsetDateTime) -> Option<u64> {
    let reset_epoch: i64 = value.trim().parse().ok()?;
    let wait = reset_epoch - now_utc.unix_timestamp();
    Some(wait.max(1) as u64)
}

async fn sleep_or_cancel(delay: Duration, cancel: &mut watch::Receiver<bool>) -> bool {
    if *cancel.borrow() {
        return true;
    }
    tokio::select! {
        _ = tokio::time::sleep(delay) => false,
        _ = cancel.changed() => *cancel.borrow(),
    }
}

/// Execute an HTTP request with retry/backoff on 429, 5xx,
/// transport errors, and body read timeouts.
///
/// - Rejects any non-loopback target when `loopback_only == true`.
/// - Never follows redirects (3xx is rejected immediately).
/// - Never retries 401 or 403. With `RetryPolicy::forbidden_can_be_rate_limit` (GitHub) a 403
///   carrying `Retry-After` or `X-RateLimit-Remaining: 0` is reported as `ErrorKind::RateLimited`.
/// - Honors full `Retry-After` / `X-RateLimit-Reset` durations (waits inline if
///   `<= max_inline_retry_after`, otherwise returns immediately with full `retry_after_s`).
///   With an exhausted quota the later of the two counts.
/// - Never interpolates request URLs or query strings into error messages (uses `endpoint_label`).
/// - Invokes `configure(attempt, req)` on each attempt so signed requests (e.g. AWS SigV4)
///   can refresh signing timestamps on retry.
/// - Cancels cleanly when `cancel` becomes `true` (SIGTERM/SIGINT).
#[allow(clippy::too_many_arguments)]
pub async fn send_with_retry<F>(
    client: &Client,
    method: Method,
    url: &str,
    endpoint_label: &str,
    policy: RetryPolicy,
    secrets: &[&str],
    loopback_only: bool,
    cancel: &watch::Receiver<bool>,
    mut configure: F,
) -> Result<HttpTextResponse, FetchError>
where
    F: FnMut(usize, RequestBuilder) -> Result<RequestBuilder, FetchError>,
{
    if loopback_only && validate_loopback_url(url).is_err() {
        return Err(FetchError::network(
            "offline mode refused outbound request to non-loopback host",
        ));
    }

    let mut cancel_rx = cancel.clone();
    let attempts = policy.max_attempts.max(1);
    let mut last_err: Option<FetchError> = None;

    for attempt in 0..attempts {
        if *cancel_rx.borrow() {
            return Err(FetchError::cancelled());
        }

        let req = configure(attempt, client.request(method.clone(), url))?;
        let send_result = tokio::select! {
            res = req.send() => res,
            _ = cancel_rx.changed() => {
                if *cancel_rx.borrow() {
                    return Err(FetchError::cancelled());
                }
                continue;
            }
        };

        match send_result {
            Ok(resp) => {
                let resp_time = OffsetDateTime::now_utc();
                let status = resp.status();
                let retry_after = resp
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| parse_retry_after(s, resp_time));
                let ratelimit_remaining_zero = resp
                    .headers()
                    .get("x-ratelimit-remaining")
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|s| s.trim() == "0");
                let ratelimit_reset_s = resp
                    .headers()
                    .get("x-ratelimit-reset")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| parse_ratelimit_reset(s, resp_time));
                let links: Vec<String> = resp
                    .headers()
                    .get_all(reqwest::header::LINK)
                    .iter()
                    .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
                    .collect();
                let link_header = (!links.is_empty()).then(|| links.join(", "));
                let etag = resp
                    .headers()
                    .get(reqwest::header::ETAG)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);

                // Only sent for a conditional request; it has no body and is not a redirect.
                if status == StatusCode::NOT_MODIFIED {
                    return Ok(HttpTextResponse {
                        status: status.as_u16(),
                        body: String::new(),
                        link_header,
                        etag,
                    });
                }

                if status.is_redirection() {
                    let code = i32::from(status.as_u16());
                    return Err(FetchError::upstream(
                        Some(code),
                        format!("HTTP {code} redirect rejected on {endpoint_label}"),
                    ));
                }

                if status.is_success() {
                    let body_res = tokio::select! {
                        res = resp.text() => res,
                        _ = cancel_rx.changed() => {
                            if *cancel_rx.borrow() {
                                return Err(FetchError::cancelled());
                            }
                            return Err(FetchError::cancelled());
                        }
                    };
                    match body_res {
                        Ok(body) => {
                            return Ok(HttpTextResponse {
                                status: status.as_u16(),
                                body,
                                link_header,
                                etag,
                            });
                        }
                        Err(e) => {
                            let clean_err = e.without_url();
                            let msg = redact_error(
                                &format!(
                                    "response body read failed on {endpoint_label}: {clean_err}"
                                ),
                                secrets,
                            );
                            let err = FetchError::network(msg);
                            if attempt + 1 < attempts {
                                let delay = policy.backoff_delay_for(attempt);
                                if sleep_or_cancel(delay, &mut cancel_rx).await {
                                    return Err(FetchError::cancelled());
                                }
                                last_err = Some(err);
                                continue;
                            }
                            return Err(err);
                        }
                    }
                }

                let code = i32::from(status.as_u16());
                let safe_msg = redact_error(&format!("HTTP {code} from {endpoint_label}"), secrets);

                // GitHub signals primary (x-ratelimit-remaining: 0) and secondary (Retry-After)
                // rate limits with HTTP 403 as well as 429.
                let is_rate_limited_403 = policy.forbidden_can_be_rate_limit
                    && status == StatusCode::FORBIDDEN
                    && (retry_after.is_some() || ratelimit_remaining_zero);

                if status == StatusCode::TOO_MANY_REQUESTS || is_rate_limited_403 {
                    // An exhausted quota is only back at its reset, so the later wait counts.
                    let effective_ra = if ratelimit_remaining_zero {
                        retry_after.max(ratelimit_reset_s)
                    } else {
                        retry_after.or(ratelimit_reset_s)
                    };
                    let rl_msg = redact_error(
                        &format!("HTTP {code} rate limited on {endpoint_label}"),
                        secrets,
                    );
                    let err = FetchError::rate_limited(Some(code), effective_ra, rl_msg);
                    // A 403 is never repeated inline; the next run waits for the reset.
                    if is_rate_limited_403 {
                        return Err(err);
                    }
                    if let Some(ra) = effective_ra {
                        let ra_dur = Duration::from_secs(ra);
                        // If Retry-After exceeds inline cap, do NOT shorten it: defer durably!
                        if ra_dur > policy.max_inline_retry_after || attempt + 1 >= attempts {
                            return Err(err);
                        }
                        if sleep_or_cancel(ra_dur, &mut cancel_rx).await {
                            return Err(FetchError::cancelled());
                        }
                        last_err = Some(err);
                        continue;
                    }
                    if attempt + 1 < attempts {
                        let delay = policy.backoff_delay_for(attempt);
                        if sleep_or_cancel(delay, &mut cancel_rx).await {
                            return Err(FetchError::cancelled());
                        }
                        last_err = Some(err);
                        continue;
                    }
                    return Err(err);
                }

                // Never retry genuine auth errors (401 or non-rate-limited 403).
                if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
                    return Err(FetchError::auth(
                        Some(code),
                        format!(
                            "HTTP {code} authentication failed on {endpoint_label}; check token"
                        ),
                    ));
                }

                if status.is_server_error() {
                    let err =
                        FetchError::upstream(Some(code), safe_msg).with_retry_after(retry_after);
                    if let Some(ra) = retry_after {
                        let ra_dur = Duration::from_secs(ra);
                        if ra_dur > policy.max_inline_retry_after || attempt + 1 >= attempts {
                            return Err(err);
                        }
                        if sleep_or_cancel(ra_dur, &mut cancel_rx).await {
                            return Err(FetchError::cancelled());
                        }
                        last_err = Some(err);
                        continue;
                    }
                    if attempt + 1 < attempts {
                        let delay = policy.backoff_delay_for(attempt);
                        if sleep_or_cancel(delay, &mut cancel_rx).await {
                            return Err(FetchError::cancelled());
                        }
                        last_err = Some(err);
                        continue;
                    }
                    return Err(err);
                }

                // Other 4xx errors are non-retryable upstream failures.
                return Err(FetchError::upstream(Some(code), safe_msg));
            }
            Err(e) => {
                let clean_err = e.without_url();
                let msg = redact_error(
                    &format!("request transport error on {endpoint_label}: {clean_err}"),
                    secrets,
                );
                let err = FetchError::network(msg);
                if attempt + 1 < attempts {
                    let delay = policy.backoff_delay_for(attempt);
                    if sleep_or_cancel(delay, &mut cancel_rx).await {
                        return Err(FetchError::cancelled());
                    }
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
    fn backoff_and_retry_after_parsing() {
        let policy = RetryPolicy {
            max_attempts: 4,
            base_delay: Duration::from_secs(2),
            max_delay: Duration::from_secs(30),
            max_jitter: Duration::ZERO,
            max_inline_retry_after: Duration::from_secs(60),
            forbidden_can_be_rate_limit: false,
        };
        assert_eq!(policy.backoff_delay_for(0), Duration::from_secs(2));
        assert_eq!(policy.backoff_delay_for(1), Duration::from_secs(4));
        assert_eq!(policy.backoff_delay_for(2), Duration::from_secs(8));
        assert_eq!(policy.backoff_delay_for(5), Duration::from_secs(30));

        let now = parse_rfc3339("2026-12-28T01:00:00Z").unwrap();
        assert_eq!(parse_retry_after("42", now), Some(42));
        assert_eq!(parse_retry_after("120", now), Some(120));
        assert_eq!(
            parse_retry_after("Mon, 28 Dec 2026 01:01:30 GMT", now),
            Some(90)
        );
    }
}

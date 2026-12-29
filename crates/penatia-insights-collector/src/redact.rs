//! Redaction of error messages, URLs, and persisted provider strings.
//!
//! No provider token, database URL, database password, query string, fragment,
//! Authorization header, or raw response body may ever appear in logs, stored
//! errors, cursors, or persisted observation/event fields.

use url::Url;

use crate::types::FetchError;

/// Maximum UTF-8 character length allowed for `activity.source.last_error` (§3.3).
pub const MAX_ERROR_CHARS: usize = 300;

/// Redact an error message for storage or logging:
/// - strips any embedded URLs (removing userinfo, query strings including `[]`, and fragments);
/// - removes every explicitly supplied secret value (including opaque values);
/// - redacts bearer/authorization/key-value credential fragments;
/// - collapses whitespace and truncates to at most 300 UTF-8 characters.
pub fn redact_error(raw: &str, secrets: &[&str]) -> String {
    // 1. Scrub any embedded URLs first (before inserting `[REDACTED]` brackets).
    let mut s = scrub_urls(raw);

    // 2. Replace every known secret value (exact literal match, including opaque tokens).
    for secret in secrets {
        if !secret.is_empty() {
            s = s.replace(secret, "[REDACTED]");
        }
    }

    // 3. Scrub common credential patterns (Bearer ..., token=..., key=..., etc.).
    s = scrub_credential_tokens(&s);

    // 4. Collapse control chars / whitespace to single spaces.
    let collapsed: String = s.split_whitespace().collect::<Vec<_>>().join(" ");

    // 5. Truncate to MAX_ERROR_CHARS UTF-8 characters.
    let mut out: String = collapsed.chars().take(MAX_ERROR_CHARS).collect();
    if out.is_empty() {
        out = "request failed".to_owned();
    }
    out
}

/// Return true if `text` contains any mounted secret value or looks like a known credential.
pub fn contains_secret_echo(text: &str, secrets: &[&str]) -> bool {
    if secrets.iter().any(|s| !s.is_empty() && text.contains(s)) {
        return true;
    }
    text.split_whitespace().any(looks_like_secret_token)
}

/// Reject any provider-supplied persisted string (model/service entity, event title, etc.)
/// that echoes a mounted secret or credential token.
pub fn reject_credential_echo(
    value: &str,
    secrets: &[&str],
    field_label: &str,
) -> Result<(), FetchError> {
    if contains_secret_echo(value, secrets) {
        return Err(FetchError::parse(format!(
            "provider response echoed a credential in {field_label}"
        )));
    }
    Ok(())
}

fn scrub_urls(input: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(idx) = find_scheme(rest) {
        result.push_str(&rest[..idx]);
        let after = &rest[idx..];
        // Stop ONLY at whitespace or quotes so query-string punctuation such as
        // `group_by[]=...` or `ids=ethereum,bitcoin&...` can never survive redaction.
        let end = after
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\''))
            .unwrap_or(after.len());
        let token = &after[..end];
        let has_query_or_frag = token.contains(['?', '#']);
        let base = token.split(['?', '#']).next().unwrap_or("[REDACTED_URL]");
        let (clean_base, trailing) = if has_query_or_frag {
            (base, "")
        } else {
            let trimmed = base.trim_end_matches([')', '>', ',', ']']);
            (trimmed, &base[trimmed.len()..])
        };

        if let Ok(mut parsed) = Url::parse(clean_base) {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.set_query(None);
            parsed.set_fragment(None);
            result.push_str(parsed.as_str());
            result.push_str(trailing);
        } else if clean_base.contains('@') {
            result.push_str("[REDACTED_URL]");
        } else {
            result.push_str(clean_base);
            result.push_str(trailing);
        }
        rest = &after[end..];
    }
    result.push_str(rest);
    result
}

fn find_scheme(s: &str) -> Option<usize> {
    let candidates = ["https://", "http://", "postgres://", "postgresql://"];
    candidates.iter().filter_map(|scheme| s.find(scheme)).min()
}

fn scrub_credential_tokens(input: &str) -> String {
    let mut tokens: Vec<String> = Vec::new();
    let mut redact_next = false;

    for raw_tok in input.split_whitespace() {
        if redact_next {
            tokens.push("[REDACTED]".to_owned());
            redact_next = false;
            continue;
        }
        let lower = raw_tok.to_ascii_lowercase();
        if matches!(
            lower.trim_end_matches(':'),
            "bearer"
                | "basic"
                | "authorization"
                | "x-api-key"
                | "x-cg-demo-api-key"
                | "x-amz-security-token"
                | "token"
        ) {
            tokens.push(raw_tok.to_owned());
            redact_next = true;
            continue;
        }
        if looks_like_secret_token(raw_tok) {
            tokens.push("[REDACTED]".to_owned());
            continue;
        }
        if let Some((k, _v)) = raw_tok.split_once('=') {
            let kl = k.to_ascii_lowercase();
            if kl.contains("token")
                || kl.contains("secret")
                || kl.contains("password")
                || kl.contains("key")
                || kl.contains("auth")
                || kl.contains("credential")
                || kl.contains("signature")
            {
                tokens.push(format!("{k}=[REDACTED]"));
                continue;
            }
        }
        tokens.push(raw_tok.to_owned());
    }
    tokens.join(" ")
}

/// Detect common API token prefixes so they are never echoed even if not in the known-secret list.
pub fn looks_like_secret_token(s: &str) -> bool {
    let trimmed = s.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-');
    let prefixes = [
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "github_pat_",
        "sk-ant-",
        "sk-or-",
        "sk-proj-",
        "sk-",
        "AKIA",
        "ASIA",
        "CG-",
    ];
    prefixes.iter().any(|p| trimmed.starts_with(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_planted_token_urls_brackets_commas_and_headers() {
        let token = "opaque-sentinel-9f3a8c21";
        let raw = format!(
            "HTTP 401 from https://user:pass@api.example.com/v1/costs?group_by[]=description&ids=ethereum,bitcoin&api_key={token}&day=1#frag Authorization: Bearer {token}"
        );
        let cleaned = redact_error(&raw, &[token]);
        assert!(!cleaned.contains(token));
        assert!(!cleaned.contains("pass"));
        assert!(!cleaned.contains("group_by"));
        assert!(!cleaned.contains("description"));
        assert!(!cleaned.contains("ethereum"));
        assert!(!cleaned.contains("bitcoin"));
        assert!(!cleaned.contains("api_key"));
        assert!(!cleaned.contains("frag"));
        assert!(!cleaned.contains('?'));
        assert!(!cleaned.contains('&'));
        assert!(!cleaned.contains('='));
        assert!(cleaned.contains("https://api.example.com/v1/costs"));
    }

    #[test]
    fn rejects_credential_echo_in_persisted_fields() {
        let opaque = "my_opaque_secret_value_7711";
        assert!(reject_credential_echo(&format!("model-{opaque}"), &[opaque], "model").is_err());
        assert!(reject_credential_echo("claude-opus", &[opaque], "model").is_ok());
    }

    #[test]
    fn truncates_to_300_chars() {
        let long = "x".repeat(500);
        let out = redact_error(&long, &[]);
        assert_eq!(out.chars().count(), 300);
    }
}

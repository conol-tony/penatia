//! Redaction of error messages, URLs, and persisted provider strings.
//!
//! No provider token, database URL, database password, query string, fragment,
//! Authorization header, or raw response body may ever appear in logs, stored
//! errors, cursors, or persisted observation/event fields.

use tracing::warn;
use url::Url;

use crate::types::FetchError;

/// Maximum UTF-8 character length allowed for `activity.source.last_error` (§3.3).
pub const MAX_ERROR_CHARS: usize = 300;

/// Redact an error message for storage or logging:
/// - strips any embedded URLs (removing userinfo, query strings including `[]` and `,`, and fragments);
/// - removes every explicitly supplied secret value (including opaque values);
/// - redacts bearer/authorization/key-value credential fragments;
/// - writes other control characters as `\u{0}`: PostgreSQL stores no NUL in a text;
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

    // 4. Collapse whitespace to single spaces and make other control characters visible.
    let collapsed = printable(&s.split_whitespace().collect::<Vec<_>>().join(" "));

    // 5. Truncate to MAX_ERROR_CHARS UTF-8 characters.
    let mut out: String = collapsed.chars().take(MAX_ERROR_CHARS).collect();
    if out.is_empty() {
        out = "request failed".to_owned();
    }
    out
}

/// Write control characters as escapes. A text from the configuration can hold a NUL, which PostgreSQL
/// refuses to store.
pub fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

/// Return true if `text` contains any actual mounted secret value of this run.
pub fn contains_mounted_secret(text: &str, secrets: &[&str]) -> bool {
    secrets.iter().any(|s| !s.is_empty() && text.contains(s))
}

/// Return true if any whitespace-delimited token in `text` matches a realistic API credential format.
pub fn contains_secret_pattern(text: &str) -> bool {
    text.split_whitespace().any(looks_like_secret_token)
}

/// Reject any provider-supplied persisted string (model/service entity, workflow name, etc.)
/// that echoes an actual mounted secret value of this run.
pub fn reject_credential_echo(
    value: &str,
    secrets: &[&str],
    field_label: &str,
) -> Result<(), FetchError> {
    if contains_mounted_secret(value, secrets) {
        return Err(FetchError::parse(format!(
            "provider response echoed a mounted credential in {field_label}"
        )));
    }
    Ok(())
}

/// Validate and sanitize an optional provider event title (e.g. GitHub PR title or CI display title):
/// - If it echoes an actual mounted secret of this run -> fail the run (`FetchError::parse`).
/// - If it only matches a realistic unmounted credential token pattern -> omit the title (`Ok(None)`)
///   and log a warning instead of failing the whole run (Fable R2-2).
/// - Ordinary prose (e.g. "CG-142: fix ...", "Bump sk-learn", "Add ASIA region") passes unchanged.
pub fn sanitize_provider_title(
    title: Option<String>,
    secrets: &[&str],
    field_label: &str,
) -> Result<Option<String>, FetchError> {
    let Some(t) = title else {
        return Ok(None);
    };
    if contains_mounted_secret(&t, secrets) {
        return Err(FetchError::parse(format!(
            "provider response echoed a mounted credential in {field_label}"
        )));
    }
    if contains_secret_pattern(&t) {
        warn!(
            field = field_label,
            "omitting provider title that matches a credential token pattern"
        );
        return Ok(None);
    }
    Ok(Some(t))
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

/// Detect realistic API credential formats (prefix + token-like remainder & length)
/// without false positives on ordinary prose such as `"ASIA"`, `"AKIA"`, `"CG-142:"`,
/// `"CG-build"`, `"sk-learn"`, or `"sk-proj"`.
pub fn looks_like_secret_token(s: &str) -> bool {
    let trimmed = s.trim_matches(|c: char| {
        matches!(
            c,
            '"' | '\'' | ',' | ';' | ':' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>'
        )
    });

    // AWS access key IDs: AKIA/ASIA followed by exactly 16 uppercase alphanumeric chars (total 20).
    if let Some(rest) = trimmed
        .strip_prefix("AKIA")
        .or_else(|| trimmed.strip_prefix("ASIA"))
    {
        return rest.len() == 16
            && rest
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
    }

    // GitHub tokens: prefix + at least 20 [A-Za-z0-9_] characters.
    for p in ["ghp_", "gho_", "ghu_", "ghs_", "github_pat_"] {
        if let Some(rest) = trimmed.strip_prefix(p) {
            return rest.len() >= 20
                && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        }
    }

    // Provider keys with a named prefix hold at least one long random part. Hyphenated words
    // ("sk-or-something-else") do not: no part has 16 characters and a digit.
    for p in ["sk-ant-", "sk-proj-", "sk-or-", "sk-svcacct-", "sk-admin-"] {
        if let Some(rest) = trimmed.strip_prefix(p) {
            return rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                && rest
                    .split(['-', '_'])
                    .any(|part| part.len() >= 16 && part.bytes().any(|b| b.is_ascii_digit()));
        }
    }

    // CoinGecko and legacy OpenAI keys: one unbroken part of at least 20 characters.
    for p in ["CG-", "sk-"] {
        if let Some(rest) = trimmed.strip_prefix(p) {
            return rest.len() >= 20 && rest.bytes().all(|b| b.is_ascii_alphanumeric());
        }
    }

    false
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
    fn ordinary_titles_and_names_pass_while_real_and_mounted_secrets_are_caught() {
        let mounted = "my_opaque_secret_value_7711";
        // Mounted secret in persisted entity or title -> hard error.
        assert!(reject_credential_echo(&format!("model-{mounted}"), &[mounted], "model").is_err());
        assert!(
            sanitize_provider_title(Some(format!("PR leaking {mounted}")), &[mounted], "title")
                .is_err()
        );

        // Ordinary prose titles must NEVER be rejected or omitted (Fable R2-2).
        for ordinary in [
            "Bump sk-learn to 1.5",
            "CG-142: fix login redirect",
            "Add ASIA region to deploy matrix",
            "Rotate AKIA key docs",
            "Use sk-proj style ids in fixtures",
            "CG-build",
            "ASIA Brokerage",
            "sk-learn cloud",
            "Pin sk-learn-compatible-estimators-v2",
            "CG-fix-login-redirect-on-safari",
            "sk-or-swim-lane-diagram-for-2026",
        ] {
            assert!(
                !looks_like_secret_token(ordinary),
                "false positive on '{ordinary}'"
            );
            assert!(
                !contains_secret_pattern(ordinary),
                "false positive pattern on '{ordinary}'"
            );
            assert_eq!(
                sanitize_provider_title(Some(ordinary.to_owned()), &[mounted], "title").unwrap(),
                Some(ordinary.to_owned())
            );
        }

        // Unmounted realistic token pattern in title -> omitted (None) without failing run.
        let unmounted_gh = "ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ123456";
        assert!(looks_like_secret_token(unmounted_gh));
        assert_eq!(
            sanitize_provider_title(Some(format!("oops {unmounted_gh}")), &[mounted], "title")
                .unwrap(),
            None
        );

        // Real 20-char AWS access key ID is detected.
        assert!(looks_like_secret_token("AKIAIOSFODNN7EXAMPLE"));
        assert!(looks_like_secret_token("ASIAIOSFODNN7EXAMPLE"));
        assert!(looks_like_secret_token("sk-ant-api03-1234567890abcdefghij"));
        assert!(looks_like_secret_token("CG-abcdefghijklmnopqrstuvwx"));
    }

    #[test]
    fn control_characters_become_visible_and_the_limit_still_holds() {
        assert_eq!(
            redact_error("offset '\0+08\u{1b}'\n\tis wrong", &[]),
            r"offset '\u{0}+08\u{1b}' is wrong"
        );
        let out = redact_error(&"\0".repeat(200), &[]);
        assert_eq!(out.chars().count(), 300);
        assert!(!out.contains('\0'));
    }

    #[test]
    fn truncates_to_300_chars() {
        let long = "x".repeat(500);
        let out = redact_error(&long, &[]);
        assert_eq!(out.chars().count(), 300);
    }
}

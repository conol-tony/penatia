//! Redaction of error messages, URLs, and database connection strings.
//!
//! No provider token, database password, query string, fragment, Authorization
//! header, or raw response body may ever appear in logs, stored errors, or cursors.

use url::Url;

/// Maximum UTF-8 character length allowed for `activity.source.last_error` (§3.3).
pub const MAX_ERROR_CHARS: usize = 300;

/// Redact an error message for storage or logging:
/// - removes any explicitly supplied secret values;
/// - strips URL query strings, fragments, and userinfo;
/// - redacts bearer/authorization/key-value secret fragments;
/// - collapses whitespace and truncates to at most 300 characters.
pub fn redact_error(raw: &str, secrets: &[&str]) -> String {
    // 1. Scrub any embedded URLs first (before inserting `[REDACTED]` brackets).
    let mut s = scrub_urls(raw);

    // 2. Replace every known secret value (exact literal match).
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

/// Sanitise a PostgreSQL connection URL for log lines: never prints passwords or query params.
pub fn redact_db_url(raw: &str) -> String {
    match Url::parse(raw) {
        Ok(url) => {
            let host = url.host_str().unwrap_or("<unknown-host>");
            let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
            let db = url.path().trim_start_matches('/');
            let user = if url.username().is_empty() {
                "<default>"
            } else {
                url.username()
            };
            format!("postgres://{user}@{host}{port}/{db}")
        }
        Err(_) => "<redacted-database-url>".to_owned(),
    }
}

fn scrub_urls(input: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(idx) = find_scheme(rest) {
        result.push_str(&rest[..idx]);
        let after = &rest[idx..];
        let end = after
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '>' | ','))
            .unwrap_or(after.len());
        let token = &after[..end];
        if let Ok(mut parsed) = Url::parse(token) {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.set_query(None);
            parsed.set_fragment(None);
            result.push_str(parsed.as_str());
        } else {
            // Strip from first '?' or '#' or '@' if URL parsing fails.
            let cleaned = token
                .split(['?', '#'])
                .next()
                .unwrap_or("[REDACTED_URL]");
            if cleaned.contains('@') {
                result.push_str("[REDACTED_URL]");
            } else {
                result.push_str(cleaned);
            }
        }
        rest = &after[end..];
    }
    result.push_str(rest);
    result
}

fn find_scheme(s: &str) -> Option<usize> {
    let candidates = ["https://", "http://", "postgres://", "postgresql://"];
    candidates
        .iter()
        .filter_map(|scheme| s.find(scheme))
        .min()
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
            "bearer" | "basic" | "authorization" | "x-api-key" | "token"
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
    fn strips_planted_token_urls_and_headers() {
        let token = "super_secret_token_99999";
        let raw = format!(
            "HTTP 401 from https://user:pass@api.example.com/v1/costs?api_key={token}&day=1#frag Authorization: Bearer {token}"
        );
        let cleaned = redact_error(&raw, &[token]);
        assert!(!cleaned.contains(token));
        assert!(!cleaned.contains("pass"));
        assert!(!cleaned.contains("api_key"));
        assert!(!cleaned.contains("frag"));
        assert!(cleaned.contains("https://api.example.com/v1/costs"));
    }

    #[test]
    fn truncates_to_300_chars() {
        let long = "x".repeat(500);
        let out = redact_error(&long, &[]);
        assert_eq!(out.chars().count(), 300);
    }

    #[test]
    fn redacts_db_url_password() {
        let redacted =
            redact_db_url("postgres://insights_collector:my_secret_pw@127.0.0.1:15439/penatia?sslmode=disable");
        assert!(!redacted.contains("my_secret_pw"));
        assert!(!redacted.contains("sslmode"));
        assert_eq!(
            redacted,
            "postgres://insights_collector@127.0.0.1:15439/penatia"
        );
    }
}

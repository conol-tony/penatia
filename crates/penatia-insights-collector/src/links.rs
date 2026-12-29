//! Canonical event link builder (Contract §3.3).
//!
//! Matches SQL `activity.event_link(source, entity, kind, external_id, attrs)`
//! byte for byte. Provider-supplied URLs are never persisted.

/// Check that a GitHub repository id has exactly two ASCII segments `[A-Za-z0-9_.-]+`
/// separated by one `/`, and neither segment is `.` or `..`.
pub fn is_valid_github_repo_id(entity: &str) -> bool {
    let mut parts = entity.split('/');
    let Some(owner) = parts.next() else {
        return false;
    };
    let Some(repo) = parts.next() else {
        return false;
    };
    if parts.next().is_some() {
        return false;
    }
    is_valid_segment(owner) && is_valid_segment(repo)
}

fn is_valid_segment(seg: &str) -> bool {
    if seg.is_empty() || seg == "." || seg == ".." {
        return false;
    }
    seg.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn is_positive_canonical_digits(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || !(b'1'..=b'9').contains(&bytes[0]) {
        return false;
    }
    bytes.iter().all(|b| b.is_ascii_digit())
}

/// Build the canonical public event URL locally from validated identity fields.
/// Returns `None` for any invalid or unsupported input.
pub fn event_link(
    source: &str,
    entity: &str,
    kind: &str,
    external_id: &str,
    attrs: &serde_json::Value,
) -> Option<String> {
    if source != "github" {
        return None;
    }
    if !is_valid_github_repo_id(entity) {
        return None;
    }
    match kind {
        "pull_request" => {
            let node = external_id.strip_prefix("pr:")?;
            if node.is_empty() {
                return None;
            }
            let num_val = attrs.get("number")?;
            let num = num_val.as_u64()?;
            if num == 0 {
                return None;
            }
            let num_str = num.to_string();
            if !is_positive_canonical_digits(&num_str) {
                return None;
            }
            Some(format!("https://github.com/{entity}/pull/{num_str}"))
        }
        "ci_run" => {
            let run_id = external_id.strip_prefix("run:")?;
            if !is_positive_canonical_digits(run_id) {
                return None;
            }
            Some(format!("https://github.com/{entity}/actions/runs/{run_id}"))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonical_pr_and_run_links() {
        assert_eq!(
            event_link(
                "github",
                "fixture/penatia",
                "pull_request",
                "pr:F101",
                &json!({"number": 101})
            ),
            Some("https://github.com/fixture/penatia/pull/101".to_owned())
        );
        assert_eq!(
            event_link(
                "github",
                "fixture/penatia",
                "ci_run",
                "run:7300000000",
                &json!({"run_number": 41000})
            ),
            Some("https://github.com/fixture/penatia/actions/runs/7300000000".to_owned())
        );
    }

    #[test]
    fn rejects_invalid_inputs() {
        // Zero / leading zero / non-numeric
        assert_eq!(
            event_link(
                "github",
                "fixture/penatia",
                "pull_request",
                "pr:F0",
                &json!({"number": 0})
            ),
            None
        );
        assert_eq!(
            event_link(
                "github",
                "fixture/penatia",
                "ci_run",
                "run:0123",
                &json!({})
            ),
            None
        );
        assert_eq!(
            event_link("github", "fixture/penatia", "ci_run", "run:0", &json!({})),
            None
        );
        // Dot segments, userinfo, query, fragment, wrong path segments
        assert_eq!(
            event_link(
                "github",
                "../penatia",
                "pull_request",
                "pr:F1",
                &json!({"number": 1})
            ),
            None
        );
        assert_eq!(
            event_link(
                "github",
                "fixture/.",
                "pull_request",
                "pr:F1",
                &json!({"number": 1})
            ),
            None
        );
        assert_eq!(
            event_link(
                "github",
                "user@fixture/penatia",
                "pull_request",
                "pr:F1",
                &json!({"number": 1})
            ),
            None
        );
        assert_eq!(
            event_link(
                "github",
                "fixture/penatia?x=1",
                "ci_run",
                "run:12",
                &json!({})
            ),
            None
        );
        assert_eq!(
            event_link(
                "github",
                "fixture/penatia#frag",
                "ci_run",
                "run:12",
                &json!({})
            ),
            None
        );
        assert_eq!(
            event_link(
                "github",
                "a/b/c",
                "ci_run",
                "run:12",
                &json!({})
            ),
            None
        );
        // Empty node id or wrong source
        assert_eq!(
            event_link(
                "github",
                "fixture/penatia",
                "pull_request",
                "pr:",
                &json!({"number": 1})
            ),
            None
        );
        assert_eq!(
            event_link(
                "gitlab",
                "fixture/penatia",
                "pull_request",
                "pr:1",
                &json!({"number": 1})
            ),
            None
        );
    }
}

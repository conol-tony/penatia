//! Secret file reading and availability checks.
//!
//! Secrets are read on demand from mounted files and never logged, stored, or
//! echoed in any error message (Contract §1 A9, §3.3).

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

/// AWS credentials loaded from a mounted credentials file.
#[derive(Clone)]
pub struct AwsCredentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
}

impl std::fmt::Debug for AwsCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AwsCredentials")
            .field("access_key_id", &"[REDACTED]")
            .field("secret_access_key", &"[REDACTED]")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

/// Read a secret file; the error names the file and the reason.
fn read_secret_file(path: &Path, what: &str) -> Result<String, String> {
    fs::read_to_string(path).map_err(|err| {
        let reason = match err.kind() {
            ErrorKind::NotFound => "it does not exist",
            ErrorKind::PermissionDenied => "permission denied",
            ErrorKind::IsADirectory => "it is a directory",
            ErrorKind::InvalidData => "it is not UTF-8 text",
            _ => "read error",
        };
        format!("{what} is not readable: {} ({reason})", path.display())
    })
}

/// Read a single-token secret file. Never includes file contents in errors.
pub fn read_token_file(path: &Path) -> Result<String, String> {
    let raw = read_secret_file(path, "secret file")?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("secret file is empty: {}", path.display()));
    }
    if trimmed.contains('\n') || trimmed.contains('\r') {
        return Err(format!(
            "secret file must contain a single line: {}",
            path.display()
        ));
    }
    Ok(trimmed.to_owned())
}

/// Read an AWS credentials file (`key = value` lines, with optional `[section]` headers).
/// Accepts `access_key_id`/`aws_access_key_id`, `secret_access_key`/`aws_secret_access_key`,
/// and optional `session_token`/`aws_session_token`.
pub fn read_aws_credentials_file(path: &Path) -> Result<AwsCredentials, String> {
    let raw = read_secret_file(path, "AWS credentials file")?;
    let mut access_key_id: Option<String> = None;
    let mut secret_access_key: Option<String> = None;
    let mut session_token: Option<String> = None;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('#')
            || trimmed.starts_with(';')
            || trimmed.starts_with('[')
        {
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else {
            return Err(format!(
                "malformed line in AWS credentials file: {}",
                path.display()
            ));
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim().trim_matches('"').trim_matches('\'').trim();
        if val.is_empty() {
            continue;
        }
        match key.as_str() {
            "access_key_id" | "aws_access_key_id" => access_key_id = Some(val.to_owned()),
            "secret_access_key" | "aws_secret_access_key" => {
                secret_access_key = Some(val.to_owned())
            }
            "session_token" | "aws_session_token" => session_token = Some(val.to_owned()),
            _ => {}
        }
    }

    match (access_key_id, secret_access_key) {
        (Some(ak), Some(sk)) => Ok(AwsCredentials {
            access_key_id: ak,
            secret_access_key: sk,
            session_token,
        }),
        _ => Err(format!(
            "AWS credentials file missing required keys: {}",
            path.display()
        )),
    }
}

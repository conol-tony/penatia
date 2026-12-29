//! Canonical UTF-8 compact JSON encoding and SHA-256 digests for rule
//! previews, import previews, client idempotency, and CSV fingerprints.

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::dates::{Day, Month};
use crate::money::Money;
use crate::rules::StoredRule;

/// Serialize a `serde_json::Value` as canonical compact UTF-8 JSON:
/// no trailing newline, no optional escaping, object keys sorted by UTF-8 bytes,
/// array order preserved.
pub fn canonical_json(value: &Value) -> String {
    let mut out = String::new();
    write_canonical(value, &mut out);
    out
}

fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => {
            out.push_str(&serde_json::to_string(s).expect("string serialization cannot fail"));
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
            for (i, (k, v)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k).expect("key serialization cannot fail"));
                out.push(':');
                write_canonical(v, out);
            }
            out.push('}');
        }
    }
}

pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex::encode(sha256_bytes(data))
}

/// Rule preview digest (Contract §2.3 & §8.5):
/// `SHA-256([pattern_key, category, existingOrNull, matches])`
/// where `existingOrNull` is `[id_str, match_type, pattern_key, category, flow, enabled, priority]`
/// and `matches` are `[id_str, version]` ascending by numeric id.
pub fn rule_preview_digest(
    pattern_key: &str,
    category: &str,
    existing: Option<&StoredRule>,
    matches: &[(i64, i32)],
) -> String {
    let mut sorted = matches.to_vec();
    sorted.sort_by_key(|(id, _)| *id);

    let existing_val = match existing {
        Some(r) => Value::Array(vec![
            Value::String(r.id.to_string()),
            Value::String(r.match_type.as_str().to_owned()),
            Value::String(r.pattern_key.clone()),
            r.category
                .as_ref()
                .map_or(Value::Null, |c| Value::String(c.clone())),
            r.flow
                .as_ref()
                .map_or(Value::Null, |f| Value::String(f.clone())),
            Value::Bool(r.enabled),
            Value::from(r.priority),
        ]),
        None => Value::Null,
    };

    let matches_val = Value::Array(
        sorted
            .into_iter()
            .map(|(id, ver)| Value::Array(vec![Value::String(id.to_string()), Value::from(ver)]))
            .collect(),
    );

    let payload = Value::Array(vec![
        Value::String(pattern_key.to_owned()),
        Value::String(category.to_owned()),
        existing_val,
        matches_val,
    ]);
    sha256_hex(canonical_json(&payload).as_bytes())
}

/// One row's contribution to the import preview digest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportDigestRow {
    pub line: usize,
    pub result: &'static str,
    pub fingerprint: Option<String>,
    pub flow: Option<String>,
    pub category: Option<String>,
    pub rule_id: Option<i64>,
    pub manual_id: Option<i64>,
    pub manual_version: Option<i32>,
}

/// Import preview digest (Contract §2.3 & §8.5):
/// `SHA-256([sha256, account, period, period_certified, coverage_after, rows])`
/// where each row in line order is `[line, result, fingerprint, flow, category, ruleId, manualId, manualVersion]`.
pub fn import_preview_digest(
    file_sha256_hex: &str,
    account: &str,
    period: Option<(Day, Day)>,
    period_certified: bool,
    coverage_after: &[(Month, Option<Day>)],
    rows: &[ImportDigestRow],
) -> String {
    let period_val = match period {
        Some((from, to)) => serde_json::json!({
            "from": from.to_string(),
            "to": to.to_string(),
        }),
        None => Value::Null,
    };
    let cov_val = Value::Array(
        coverage_after
            .iter()
            .map(|(m, through)| {
                serde_json::json!({
                    "month": m.to_string(),
                    "through": through.map(|d| d.to_string()),
                })
            })
            .collect(),
    );
    let rows_val = Value::Array(
        rows.iter()
            .map(|r| {
                Value::Array(vec![
                    Value::from(r.line),
                    Value::String(r.result.to_owned()),
                    r.fingerprint
                        .as_ref()
                        .map_or(Value::Null, |s| Value::String(s.clone())),
                    r.flow
                        .as_ref()
                        .map_or(Value::Null, |s| Value::String(s.clone())),
                    r.category
                        .as_ref()
                        .map_or(Value::Null, |s| Value::String(s.clone())),
                    r.rule_id
                        .map_or(Value::Null, |id| Value::String(id.to_string())),
                    r.manual_id
                        .map_or(Value::Null, |id| Value::String(id.to_string())),
                    r.manual_version.map_or(Value::Null, Value::from),
                ])
            })
            .collect(),
    );
    let payload = Value::Array(vec![
        Value::String(file_sha256_hex.to_owned()),
        Value::String(account.to_owned()),
        period_val,
        Value::Bool(period_certified),
        cov_val,
        rows_val,
    ]);
    sha256_hex(canonical_json(&payload).as_bytes())
}

/// CSV row fingerprint (Contract §2.3 Ledger writes):
/// SHA-256 hex of canonical JSON `[account, day, signed_amount_2dp, ccy, norm_desc, norm_ref, occurrence]`.
pub fn csv_fingerprint(
    account: &str,
    day: Day,
    signed_amount: Money,
    ccy: &str,
    norm_desc: &str,
    norm_ref: &str,
    occurrence: u32,
) -> String {
    let payload = Value::Array(vec![
        Value::String(account.to_owned()),
        Value::String(day.to_string()),
        Value::String(signed_amount.to_wire()),
        Value::String(ccy.to_owned()),
        Value::String(norm_desc.to_owned()),
        Value::String(norm_ref.to_owned()),
        Value::from(occurrence),
    ]);
    sha256_hex(canonical_json(&payload).as_bytes())
}

/// Hash of a validated `POST /ledger/transactions` request body for `client_id`
/// idempotency comparison (Contract §2.3 & Finding 11).
///
/// Preserves `client_id` and whether `account` was omitted (`None` -> `null`)
/// vs explicitly supplied, independent of mutable account-defaulting state.
#[allow(clippy::too_many_arguments)]
pub fn client_request_hash(
    client_id: &str,
    merchant: &str,
    amount: Money,
    day: Day,
    flow: &str,
    category: Option<&str>,
    note: &str,
    account: Option<&str>,
) -> [u8; 32] {
    let payload = serde_json::json!({
        "account": account,
        "amount": amount.to_wire(),
        "category": category,
        "client_id": client_id,
        "day": day.to_string(),
        "flow": flow,
        "merchant": merchant,
        "note": note,
    });
    sha256_bytes(canonical_json(&payload).as_bytes())
}

//! DBS CSV parser (`dbs-v1`, Contract §2.3 Ledger writes).

use std::collections::HashMap;

use crate::dates::{Day, parse_dbs_date};
use crate::digest::csv_fingerprint;
use crate::money::Money;
use crate::rules::normalize_for_fingerprint;

pub const PARSER_ID: &str = "dbs-v1";
pub const REQUIRED_COLUMNS: [&str; 4] = [
    "Transaction Date",
    "Reference",
    "Debit Amount",
    "Credit Amount",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownLayoutError {
    pub columns_found: Vec<String>,
    pub columns_required: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParsedRow {
    Valid {
        line: usize,
        day: Day,
        description: String,
        reference: String,
        merchant: String,
        /// Negative = debit (money out), positive = credit (money in).
        amount: Money,
        fingerprint: String,
    },
    Rejected {
        line: usize,
        reason: String,
    },
}

/// Parse UTF-8 CSV bytes (optional BOM, LF or CRLF, RFC 4180 quoting) as `dbs-v1`.
pub fn parse_dbs_csv(account: &str, bytes: &[u8]) -> Result<Vec<ParsedRow>, UnknownLayoutError> {
    let text = match std::str::from_utf8(bytes) {
        Ok(t) => t,
        Err(_) => {
            return Err(UnknownLayoutError {
                columns_found: Vec::new(),
                columns_required: REQUIRED_COLUMNS.iter().map(|s| (*s).to_owned()).collect(),
            });
        }
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let raw_rows = parse_csv_records(text);

    let mut header_idx = None;
    let mut col_date = 0;
    let mut col_ref = 0;
    let mut col_debit = 0;
    let mut col_credit = 0;
    let mut col_ref1 = None;
    let mut col_ref2 = None;
    let mut col_ref3 = None;
    let mut first_nonempty_cols: Vec<String> = Vec::new();

    for (idx, (_, fields)) in raw_rows.iter().enumerate() {
        let non_empty_any = fields.iter().any(|f| !f.trim().is_empty());
        if non_empty_any && first_nonempty_cols.is_empty() {
            first_nonempty_cols = fields.iter().map(|f| f.trim().to_owned()).collect();
        }
        let mut found_date = None;
        let mut found_ref = None;
        let mut found_debit = None;
        let mut found_credit = None;
        let mut f_ref1 = None;
        let mut f_ref2 = None;
        let mut f_ref3 = None;
        for (c, field) in fields.iter().enumerate() {
            match field.trim().to_ascii_lowercase().as_str() {
                "transaction date" => found_date = Some(c),
                "reference" => found_ref = Some(c),
                "debit amount" => found_debit = Some(c),
                "credit amount" => found_credit = Some(c),
                "transaction ref1" => f_ref1 = Some(c),
                "transaction ref2" => f_ref2 = Some(c),
                "transaction ref3" => f_ref3 = Some(c),
                _ => {}
            }
        }
        if let (Some(d), Some(r), Some(db), Some(cr)) =
            (found_date, found_ref, found_debit, found_credit)
        {
            header_idx = Some(idx);
            col_date = d;
            col_ref = r;
            col_debit = db;
            col_credit = cr;
            col_ref1 = f_ref1;
            col_ref2 = f_ref2;
            col_ref3 = f_ref3;
            break;
        }
    }

    let Some(h_idx) = header_idx else {
        return Err(UnknownLayoutError {
            columns_found: first_nonempty_cols,
            columns_required: REQUIRED_COLUMNS.iter().map(|s| (*s).to_owned()).collect(),
        });
    };

    let mut out = Vec::new();
    let mut occurrences: HashMap<(Day, Money, String, String), u32> = HashMap::new();

    for (line, fields) in raw_rows.into_iter().skip(h_idx + 1) {
        // Ignore completely blank trailing lines
        if fields.iter().all(|f| f.trim().is_empty()) {
            continue;
        }
        let get = |idx: usize| fields.get(idx).map(|s| s.trim()).unwrap_or("");
        let date_str = get(col_date);
        let ref_str = get(col_ref);
        let debit_str = get(col_debit);
        let credit_str = get(col_credit);

        let day = match parse_dbs_date(date_str) {
            Ok(d) => d,
            Err(reason) => {
                out.push(ParsedRow::Rejected {
                    line,
                    reason: reason.to_owned(),
                });
                continue;
            }
        };

        let debit = if debit_str.is_empty() {
            None
        } else {
            match parse_csv_positive_amount(debit_str) {
                Ok(m) => Some(m),
                Err(reason) => {
                    out.push(ParsedRow::Rejected {
                        line,
                        reason: reason.to_owned(),
                    });
                    continue;
                }
            }
        };
        let credit = if credit_str.is_empty() {
            None
        } else {
            match parse_csv_positive_amount(credit_str) {
                Ok(m) => Some(m),
                Err(reason) => {
                    out.push(ParsedRow::Rejected {
                        line,
                        reason: reason.to_owned(),
                    });
                    continue;
                }
            }
        };

        let signed_amount = match (debit, credit) {
            (Some(d), None) => -d,
            (None, Some(c)) => c,
            (Some(_), Some(_)) => {
                out.push(ParsedRow::Rejected {
                    line,
                    reason: "both debit and credit present".to_owned(),
                });
                continue;
            }
            (None, None) => {
                out.push(ParsedRow::Rejected {
                    line,
                    reason: "missing amount".to_owned(),
                });
                continue;
            }
        };

        let mut desc_parts = Vec::new();
        for c in [col_ref1, col_ref2, col_ref3].into_iter().flatten() {
            let v = get(c);
            if !v.is_empty() {
                desc_parts.push(v);
            }
        }
        let description = if desc_parts.is_empty() {
            ref_str.to_owned()
        } else {
            desc_parts.join(" ")
        };
        if description.is_empty() {
            out.push(ParsedRow::Rejected {
                line,
                reason: "missing description".to_owned(),
            });
            continue;
        }
        if description.chars().any(char::is_control) || ref_str.chars().any(char::is_control) {
            out.push(ParsedRow::Rejected {
                line,
                reason: "control characters in text".to_owned(),
            });
            continue;
        }
        let merchant = description.clone();
        if merchant.chars().count() > 80 {
            out.push(ParsedRow::Rejected {
                line,
                reason: "merchant exceeds 80 characters".to_owned(),
            });
            continue;
        }

        let norm_desc = normalize_for_fingerprint(&description);
        let norm_ref = normalize_for_fingerprint(ref_str);
        let key = (day, signed_amount, norm_desc.clone(), norm_ref.clone());
        let occ = occurrences.entry(key).and_modify(|n| *n += 1).or_insert(1);
        let fingerprint = csv_fingerprint(
            account,
            day,
            signed_amount,
            "SGD",
            &norm_desc,
            &norm_ref,
            *occ,
        );

        out.push(ParsedRow::Valid {
            line,
            day,
            description,
            reference: ref_str.to_owned(),
            merchant,
            amount: signed_amount,
            fingerprint,
        });
    }

    Ok(out)
}

/// Parse a positive amount from CSV, allowing optional thousands commas and up
/// to 2 decimal places.
fn parse_csv_positive_amount(raw: &str) -> Result<Money, &'static str> {
    let s = raw.trim();
    if s.is_empty() || s.starts_with('-') || s.starts_with('+') {
        return Err("invalid amount");
    }
    let (int_part, frac_part) = match s.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (s, None),
    };
    let clean_int = if int_part.contains(',') {
        // Validate strict thousands grouping: 1-3 digits, then ,ddd groups
        let groups: Vec<&str> = int_part.split(',').collect();
        if groups.is_empty()
            || groups[0].is_empty()
            || groups[0].len() > 3
            || !groups[0].bytes().all(|b| b.is_ascii_digit())
            || groups[1..]
                .iter()
                .any(|g| g.len() != 3 || !g.bytes().all(|b| b.is_ascii_digit()))
        {
            return Err("invalid amount");
        }
        groups.concat()
    } else {
        int_part.to_owned()
    };
    let normalized = match frac_part {
        Some(f) => format!("{clean_int}.{f}"),
        None => clean_int,
    };
    let m = Money::parse_strict(&normalized).map_err(|_| "invalid amount")?;
    if !m.is_positive() {
        return Err("amount must be positive");
    }
    if m.cents() > 999_999_900 {
        return Err("amount out of range");
    }
    Ok(m)
}

/// Minimal RFC 4180 CSV parser returning `(1-based start line, fields)`.
fn parse_csv_records(text: &str) -> Vec<(usize, Vec<String>)> {
    let mut records = Vec::new();
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut line = 1_usize;
    let mut record_start_line = 1_usize;
    let mut chars = text.chars().peekable();
    let mut at_record_start = true;

    while let Some(ch) = chars.next() {
        if at_record_start {
            record_start_line = line;
            at_record_start = false;
        }
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                if ch == '\r' {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    line += 1;
                    cur.push('\n');
                } else if ch == '\n' {
                    line += 1;
                    cur.push('\n');
                } else {
                    cur.push(ch);
                }
            }
        } else {
            match ch {
                '"' if cur.is_empty() => {
                    in_quotes = true;
                }
                ',' => {
                    fields.push(std::mem::take(&mut cur));
                }
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    fields.push(std::mem::take(&mut cur));
                    records.push((record_start_line, std::mem::take(&mut fields)));
                    line += 1;
                    at_record_start = true;
                }
                '\n' => {
                    fields.push(std::mem::take(&mut cur));
                    records.push((record_start_line, std::mem::take(&mut fields)));
                    line += 1;
                    at_record_start = true;
                }
                other => cur.push(other),
            }
        }
    }

    if !at_record_start || !fields.is_empty() || !cur.is_empty() {
        fields.push(cur);
        records.push((record_start_line, fields));
    }

    records
}

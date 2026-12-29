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
pub enum CsvParseError {
    InvalidUtf8,
    UnknownLayout {
        columns_found: Vec<String>,
        columns_required: Vec<String>,
    },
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
pub fn parse_dbs_csv(account: &str, bytes: &[u8]) -> Result<Vec<ParsedRow>, CsvParseError> {
    let text = std::str::from_utf8(bytes).map_err(|_| CsvParseError::InvalidUtf8)?;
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

    for (idx, (_, fields_res)) in raw_rows.iter().enumerate() {
        let Ok(fields) = fields_res else {
            continue;
        };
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
        let mut dup_col = false;
        for (c, field) in fields.iter().enumerate() {
            match field.trim().to_ascii_lowercase().as_str() {
                "transaction date" => {
                    if found_date.replace(c).is_some() {
                        dup_col = true;
                    }
                }
                "reference" => {
                    if found_ref.replace(c).is_some() {
                        dup_col = true;
                    }
                }
                "debit amount" => {
                    if found_debit.replace(c).is_some() {
                        dup_col = true;
                    }
                }
                "credit amount" => {
                    if found_credit.replace(c).is_some() {
                        dup_col = true;
                    }
                }
                "transaction ref1" => {
                    if f_ref1.replace(c).is_some() {
                        dup_col = true;
                    }
                }
                "transaction ref2" => {
                    if f_ref2.replace(c).is_some() {
                        dup_col = true;
                    }
                }
                "transaction ref3" => {
                    if f_ref3.replace(c).is_some() {
                        dup_col = true;
                    }
                }
                _ => {}
            }
        }
        if !dup_col
            && let (Some(d), Some(r), Some(db), Some(cr)) =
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
        return Err(CsvParseError::UnknownLayout {
            columns_found: first_nonempty_cols,
            columns_required: REQUIRED_COLUMNS.iter().map(|s| (*s).to_owned()).collect(),
        });
    };

    let mut out = Vec::new();
    let mut occurrences: HashMap<(Day, Money, String, String), u32> = HashMap::new();

    for (line, fields_res) in raw_rows.into_iter().skip(h_idx + 1) {
        let fields = match fields_res {
            Ok(f) => f,
            Err(reason) => {
                out.push(ParsedRow::Rejected {
                    line,
                    reason: reason.to_owned(),
                });
                continue;
            }
        };
        // Ignore completely blank trailing lines
        if fields.iter().all(|f| f.trim().is_empty()) {
            continue;
        }
        let get = |idx: usize| fields.get(idx).map(|s| s.trim()).unwrap_or("");
        let date_str = get(col_date);
        let raw_ref = get(col_ref);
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
            // The amount bound keeps this in range.
            (Some(d), None) => Money(-d.cents()),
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

        let normalize_breaks = |s: &str| -> String {
            let mut res = String::with_capacity(s.len());
            for ch in s.chars() {
                if ch == '\r' || ch == '\n' {
                    res.push(' ');
                } else {
                    res.push(ch);
                }
            }
            res.trim().to_owned()
        };
        let ref_str = normalize_breaks(raw_ref);

        let mut desc_parts = Vec::new();
        for c in [col_ref1, col_ref2, col_ref3].into_iter().flatten() {
            let v = normalize_breaks(get(c));
            if !v.is_empty() {
                desc_parts.push(v);
            }
        }
        let description = if desc_parts.is_empty() {
            ref_str.clone()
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
        let norm_ref = normalize_for_fingerprint(&ref_str);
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
            reference: ref_str,
            merchant,
            amount: signed_amount,
            fingerprint,
        });
    }

    Ok(out)
}

/// Parse a positive amount from CSV, allowing optional thousands commas and up
/// to 2 decimal places, bounded to PostgreSQL `numeric(14,2)`.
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
    // PostgreSQL `numeric(14,2)` max magnitude is 999,999,999,999.99 (12 integer digits).
    if m.cents() > 99_999_999_999_999 {
        return Err("amount out of range");
    }
    Ok(m)
}

/// Strict RFC 4180 CSV parser returning `(1-based start line, Result<fields, reason>)`.
///
/// Rejects unclosed quotes at EOF, unexpected quotes inside unquoted fields,
/// and stray characters after a closing quote so malformed input can never
/// silently pass and certify a statement period (Finding 13).
fn parse_csv_records(text: &str) -> Vec<(usize, Result<Vec<String>, &'static str>)> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum FieldState {
        Start,
        Unquoted,
        InQuotes,
        AfterCloseQuote,
    }

    let mut records = Vec::new();
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut state = FieldState::Start;
    let mut record_err: Option<&'static str> = None;
    let mut line = 1_usize;
    let mut record_start_line = 1_usize;
    let mut chars = text.chars().peekable();
    let mut at_record_start = true;

    while let Some(ch) = chars.next() {
        if at_record_start {
            record_start_line = line;
            at_record_start = false;
        }
        match state {
            FieldState::InQuotes => {
                if ch == '"' {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                        cur.push('"');
                    } else {
                        state = FieldState::AfterCloseQuote;
                    }
                } else if ch == '\r' {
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
            FieldState::AfterCloseQuote => match ch {
                ',' => {
                    fields.push(std::mem::take(&mut cur));
                    state = FieldState::Start;
                }
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    fields.push(std::mem::take(&mut cur));
                    let res = match record_err.take() {
                        Some(e) => Err(e),
                        None => Ok(std::mem::take(&mut fields)),
                    };
                    fields.clear();
                    records.push((record_start_line, res));
                    line += 1;
                    at_record_start = true;
                    state = FieldState::Start;
                }
                '\n' => {
                    fields.push(std::mem::take(&mut cur));
                    let res = match record_err.take() {
                        Some(e) => Err(e),
                        None => Ok(std::mem::take(&mut fields)),
                    };
                    fields.clear();
                    records.push((record_start_line, res));
                    line += 1;
                    at_record_start = true;
                    state = FieldState::Start;
                }
                _ => {
                    if record_err.is_none() {
                        record_err = Some("stray characters after closing quote");
                    }
                }
            },
            FieldState::Start | FieldState::Unquoted => match ch {
                '"' if state == FieldState::Start => {
                    state = FieldState::InQuotes;
                }
                '"' => {
                    if record_err.is_none() {
                        record_err = Some("unexpected quote in unquoted field");
                    }
                    cur.push(ch);
                }
                ',' => {
                    fields.push(std::mem::take(&mut cur));
                    state = FieldState::Start;
                }
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    fields.push(std::mem::take(&mut cur));
                    let res = match record_err.take() {
                        Some(e) => Err(e),
                        None => Ok(std::mem::take(&mut fields)),
                    };
                    fields.clear();
                    records.push((record_start_line, res));
                    line += 1;
                    at_record_start = true;
                    state = FieldState::Start;
                }
                '\n' => {
                    fields.push(std::mem::take(&mut cur));
                    let res = match record_err.take() {
                        Some(e) => Err(e),
                        None => Ok(std::mem::take(&mut fields)),
                    };
                    fields.clear();
                    records.push((record_start_line, res));
                    line += 1;
                    at_record_start = true;
                    state = FieldState::Start;
                }
                other => {
                    state = FieldState::Unquoted;
                    cur.push(other);
                }
            },
        }
    }

    if !at_record_start || !fields.is_empty() || !cur.is_empty() {
        if state == FieldState::InQuotes && record_err.is_none() {
            record_err = Some("unclosed quoted field");
        }
        fields.push(cur);
        let res = match record_err {
            Some(e) => Err(e),
            None => Ok(fields),
        };
        records.push((record_start_line, res));
    }

    records
}

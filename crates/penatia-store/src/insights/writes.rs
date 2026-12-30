//! Write transactions for [`super::InsightsDb`].
//!
//! Every write stages all database mutations inside a single transaction on
//! `insights_web`, calls `commit_gate` (which acquires `FOR SHARE` on the owner's
//! `app.principals` and `app.grants` rows and re-checks liveness against a
//! freshly sampled clock), commits the `insights_web` transaction while the
//! share lock is held, and then releases the share lock (§2.1 step 3).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::Instant;

use deadpool_postgres::GenericClient;
use penatia_insights::dates::{Day, Month, format_utc_rfc3339};
use penatia_insights::digest::client_request_hash;
use penatia_insights::money::{Decimal, Money};
use penatia_insights::personal::{TxRow, compute_month_coverage};
use penatia_insights::ports::{CommitGate, ImportCommitParams, ImportPreviewParams, InsightsError};
use penatia_insights::rules::{
    DupBankKey, find_matching_rule, merchant_key,
    validate_account_alias as domain_validate_account_alias,
};
use penatia_insights::subscriptions::compute_subscriptions;
use penatia_insights::types::{
    CreateTransactionRequest, DuplicateResolution, ImportCommitResponse, ImportItemResult,
    PatchField, PatchTransactionRequest, PostManualBalanceRequest, PostManualPriceRequest,
    PutSubscriptionRequest, PutSubscriptionResponse, ResolveDuplicateRequest,
    ResolveDuplicateResponse, SetCategoryRequest, SetCategoryResponse, SubscriptionAction,
    SubscriptionDecided, SubscriptionDecisionKind, TransactionMutationResponse, Tx, TxFlow,
    WealthCcy, WealthMutationResponse, WealthScope,
};
use penatia_insights::wealth::compute_wealth;

use super::duplicates::{DupSeed, reconcile_duplicates, store_pairs};
use super::evidence::{find_merchant_by_key, settle};
use super::ledger::{
    AsOf, decode_tx_row, load_accounts, load_coverage_inputs, load_hidden, load_review_summary,
    load_subscription_facts,
};
use super::reads::{
    PlannedImportRow, WealthLoad, build_import_plan, load_rules, load_today_clock,
    load_wealth_facts, preview_rule_in_client,
};
use super::{InsightsDb, map_pg_err, map_pool_err};

async fn lock_ledger_state<C: GenericClient>(tx: &C) -> Result<(), InsightsError> {
    tx.query_one("SELECT id FROM ledger.state FOR UPDATE", &[])
        .await
        .map_err(map_pg_err)?;
    Ok(())
}

async fn load_tx_row<C: GenericClient>(tx: &C, id: i64) -> Result<Option<TxRow>, InsightsError> {
    let row = tx
        .query_opt(
            "SELECT t.id, t.version, t.account, t.booked_on::text, t.amount::text, t.ccy,
                    t.description, t.merchant, t.category, t.category_by, r.pattern,
                    t.flow, t.origin, t.status, t.duplicate_of, t.note
             FROM ledger.transaction t
             LEFT JOIN ledger.rule r ON r.id = t.rule_id
             WHERE t.id = $1",
            &[&id],
        )
        .await
        .map_err(map_pg_err)?;
    row.as_ref().map(decode_tx_row).transpose()
}

/// Whether the row was booked after `today`. Until its day comes, no report shows it.
async fn is_booked_ahead<C: GenericClient>(
    tx: &C,
    id: i64,
    today: Day,
) -> Result<bool, InsightsError> {
    Ok(load_tx_row(tx, id)
        .await?
        .is_some_and(|row| row.booked_on > today))
}

/// A row for the answer of a write, as the reports of `today` show it: an entry whose
/// bank row is booked ahead stands alone until that day.
async fn load_reported_row<C: GenericClient>(
    tx: &C,
    id: i64,
    today: Day,
) -> Result<Option<TxRow>, InsightsError> {
    let mut row = load_tx_row(tx, id).await?;
    if let Some(entry) = &mut row
        && let Some(bank_id) = entry.duplicate_of
        && is_booked_ahead(tx, bank_id, today).await?
    {
        entry.duplicate_of = None;
    }
    Ok(row)
}

/// Prepare the evidence for what this write changed (see [`super::evidence`])
/// and count what waits for review, as the pages do: without rows booked after
/// `today`.
async fn settle_and_count_review<C: GenericClient>(
    tx: &C,
    today: Day,
    started: Instant,
) -> Result<i64, InsightsError> {
    settle(tx, today, started).await?;
    let hidden = load_hidden(tx, &AsOf::recorded(today)).await?;
    let (summary, _) = load_review_summary(tx, &hidden, None).await?;
    Ok(summary.total)
}

fn negated(amount: Money) -> Result<Money, InsightsError> {
    amount
        .checked_neg()
        .ok_or_else(|| InsightsError::Unavailable("amount out of range".to_owned()))
}

fn validate_text_no_controls(s: &str, field: &str) -> Result<(), InsightsError> {
    if s.chars().any(char::is_control) {
        return Err(InsightsError::Invalid {
            field: Some(field.to_owned()),
            message: format!("{field} must not contain control characters"),
        });
    }
    Ok(())
}

fn validate_account_alias(s: &str) -> Result<(), InsightsError> {
    if !domain_validate_account_alias(s) {
        return Err(InsightsError::Invalid {
            field: Some("account".to_owned()),
            message: "account alias must be 1–40 characters of [a-z0-9-] starting with [a-z0-9]"
                .to_owned(),
        });
    }
    Ok(())
}

fn validate_uuid(s: &str) -> Result<(), InsightsError> {
    let b = s.as_bytes();
    if b.len() != 36
        || b[8] != b'-'
        || b[13] != b'-'
        || b[18] != b'-'
        || b[23] != b'-'
        || !b
            .iter()
            .enumerate()
            .all(|(i, &c)| matches!(i, 8 | 13 | 18 | 23) || c.is_ascii_hexdigit())
    {
        return Err(InsightsError::Invalid {
            field: Some("client_id".to_owned()),
            message: "client_id must be a UUID".to_owned(),
        });
    }
    Ok(())
}

/// Returns `(created: bool, response)` so HTTP returns `201` on creation and `200` on identical retry.
pub(crate) async fn create_transaction(
    db: &InsightsDb,
    now_ms: i64,
    req: CreateTransactionRequest,
    commit_gate: CommitGate,
) -> Result<(bool, TransactionMutationResponse), InsightsError> {
    validate_uuid(&req.client_id)?;
    // Finding 13: check controls BEFORE trimming raw fields.
    validate_text_no_controls(&req.merchant, "merchant")?;
    let merchant = req.merchant.trim().to_owned();
    if merchant.is_empty() || merchant.chars().count() > 80 {
        return Err(InsightsError::Invalid {
            field: Some("merchant".to_owned()),
            message: "merchant must be 1–80 characters".to_owned(),
        });
    }
    validate_text_no_controls(&req.note, "note")?;
    let note = req.note.trim().to_owned();
    if note.chars().count() > 200 {
        return Err(InsightsError::Invalid {
            field: Some("note".to_owned()),
            message: "note must be at most 200 characters".to_owned(),
        });
    }

    let pos_amount =
        Money::parse_strict(req.amount.trim()).map_err(|msg| InsightsError::Invalid {
            field: Some("amount".to_owned()),
            message: msg.to_owned(),
        })?;
    if !pos_amount.is_positive() || pos_amount.cents() > 999_999_900 {
        return Err(InsightsError::Invalid {
            field: Some("amount".to_owned()),
            message: "amount must be positive and at most 9,999,999.00".to_owned(),
        });
    }
    let day = Day::parse(req.day.trim()).map_err(|msg| InsightsError::Invalid {
        field: Some("day".to_owned()),
        message: msg.to_owned(),
    })?;
    if let Some(ref acct) = req.account {
        validate_text_no_controls(acct, "account")?;
        validate_account_alias(acct)?;
    }

    let started = Instant::now();
    let mut client = db.pool.get().await.map_err(map_pool_err)?;
    let tx = client.transaction().await.map_err(map_pg_err)?;
    lock_ledger_state(&tx).await?;

    let today = load_today_clock(&tx, now_ms).await?;
    if day > today.local {
        return Err(InsightsError::Invalid {
            field: Some("day".to_owned()),
            message: "date cannot be in the future".to_owned(),
        });
    }

    // Validate category
    let category = if req.flow.is_spend_like() {
        if let Some(ref cat) = req.category {
            let ok = tx
                .query_opt("SELECT 1 FROM ledger.category WHERE name = $1", &[cat])
                .await
                .map_err(map_pg_err)?
                .is_some();
            if !ok {
                return Err(InsightsError::Invalid {
                    field: Some("category".to_owned()),
                    message: "unknown category".to_owned(),
                });
            }
            Some(cat.clone())
        } else {
            None
        }
    } else if req.category.is_some() {
        return Err(InsightsError::Invalid {
            field: Some("category".to_owned()),
            message: "category is only allowed for spend or refund flows".to_owned(),
        });
    } else {
        None
    };

    // Finding 11: hash canonical validated request INCLUDING client_id and raw
    // supplied account (None when omitted) BEFORE deriving mutable defaults,
    // and check for an existing retry row FIRST!
    let client_id_norm = req.client_id.to_ascii_lowercase();
    let req_hash = client_request_hash(
        &client_id_norm,
        &merchant,
        pos_amount,
        day,
        req.flow.as_str(),
        category.as_deref(),
        &note,
        req.account.as_deref(),
    );
    let fingerprint = format!("manual:{client_id_norm}");

    if let Some(existing) = tx
        .query_opt(
            "SELECT id, client_request_sha256, superseded_by
             FROM ledger.transaction
             WHERE fingerprint = $1",
            &[&fingerprint],
        )
        .await
        .map_err(map_pg_err)?
    {
        let stored_hash: Option<&[u8]> = existing.get(1);
        if stored_hash != Some(req_hash.as_slice()) {
            return Err(InsightsError::Conflict(
                "client_id already used with a different request body".to_owned(),
            ));
        }
        let target_id: i64 = existing
            .get::<_, Option<i64>>(2)
            .unwrap_or_else(|| existing.get(0));
        let row = load_reported_row(&tx, target_id, today.local)
            .await?
            .ok_or_else(|| InsightsError::Unavailable("missing existing row".to_owned()))?;
        let review_total = settle_and_count_review(&tx, today.local, started).await?;
        let _hold = commit_gate().await?;
        tx.commit().await.map_err(map_pg_err)?;
        let possible_duplicate = row.duplicate_of.is_some();
        return Ok((
            false,
            TransactionMutationResponse {
                tx: row.to_wire(),
                possible_duplicate,
                review_total,
            },
        ));
    }

    // Resolve account alias only for brand-new inserts.
    let account = match req.account {
        Some(a) => a,
        None => {
            let mut known = load_accounts(&tx, &AsOf::latest()).await?;
            known.sort_unstable();
            known.dedup();
            if let [only] = known.as_slice() {
                only.clone()
            } else {
                "personal".to_owned()
            }
        }
    };

    let signed_amount = match req.flow {
        TxFlow::Spend | TxFlow::Transfer | TxFlow::Work => negated(pos_amount)?,
        TxFlow::Refund | TxFlow::Income => pos_amount,
    };
    let stored_flow = req.flow.stored_flow();

    // Rules run when category is null and flow is spend-like
    let (final_cat, cat_by, rule_id) = if let Some(cat) = category {
        (Some(cat), Some("manual"), None)
    } else if req.flow.is_spend_like() {
        let rules = load_rules(&tx).await?;
        match find_matching_rule(&rules, &merchant) {
            Some(r) if r.category.is_some() => (r.category.clone(), Some("rule"), Some(r.id)),
            _ => (None, None, None),
        }
    } else {
        (None, None, None)
    };

    let day_str = day.to_string();
    let amt_str = signed_amount.to_wire();
    let now_str = format_utc_rfc3339(now_ms);
    let hash_slice: &[u8] = req_hash.as_slice();

    let new_id: i64 = tx
        .query_one(
            "INSERT INTO ledger.transaction
                (account, booked_on, amount, ccy, description, reference, merchant,
                 category, category_by, rule_id, flow, origin, status, fingerprint,
                 client_request_sha256, note, created_at, updated_at)
             VALUES ($1, ($2::text)::date, ($3::text)::numeric, 'SGD', $4, '', $4,
                     $5, $6, $7, $8, 'manual', 'provisional', $9,
                     $10, $11, ($12::text)::timestamptz, ($12::text)::timestamptz)
             RETURNING id",
            &[
                &account,
                &day_str,
                &amt_str,
                &merchant,
                &final_cat,
                &cat_by,
                &rule_id,
                &stored_flow,
                &fingerprint,
                &hash_slice,
                &note,
                &now_str,
            ],
        )
        .await
        .map_err(map_pg_err)?
        .get(0);

    reconcile_duplicates(
        &tx,
        &account,
        &[DupSeed {
            booked_on: day,
            amount: signed_amount,
            merchant_key: merchant_key(&merchant),
        }],
        &HashSet::from([new_id]),
        &HashSet::new(),
        Some(new_id),
        now_ms,
    )
    .await?;

    let row = load_reported_row(&tx, new_id, today.local)
        .await?
        .ok_or_else(|| InsightsError::Unavailable("inserted row missing".to_owned()))?;
    let review_total = settle_and_count_review(&tx, today.local, started).await?;

    let _hold = commit_gate().await?;
    tx.commit().await.map_err(map_pg_err)?;

    let possible_duplicate = row.duplicate_of.is_some();
    Ok((
        true,
        TransactionMutationResponse {
            tx: row.to_wire(),
            possible_duplicate,
            review_total,
        },
    ))
}

pub(crate) async fn patch_transaction(
    db: &InsightsDb,
    now_ms: i64,
    id: i64,
    req: PatchTransactionRequest,
    commit_gate: CommitGate,
) -> Result<TransactionMutationResponse, InsightsError> {
    let started = Instant::now();
    let mut client = db.pool.get().await.map_err(map_pool_err)?;
    let tx = client.transaction().await.map_err(map_pg_err)?;
    lock_ledger_state(&tx).await?;

    let today = load_today_clock(&tx, now_ms).await?;
    let existing = load_tx_row(&tx, id)
        .await?
        .filter(|r| !r.is_superseded())
        .ok_or_else(|| InsightsError::NotFound("transaction not found".to_owned()))?;

    if existing.version != req.expected_version {
        return Err(InsightsError::Conflict(
            "transaction changed since it was read".to_owned(),
        ));
    }

    let is_manual = existing.origin == "manual";
    if !is_manual && (req.merchant.is_some() || req.amount.is_some() || req.day.is_some()) {
        let field = if req.merchant.is_some() {
            "merchant"
        } else if req.amount.is_some() {
            "amount"
        } else {
            "day"
        };
        return Err(InsightsError::Invalid {
            field: Some(field.to_owned()),
            message: "bank rows cannot change merchant, amount, or date".to_owned(),
        });
    }

    let new_merchant = match req.merchant {
        Some(m) => {
            // Finding 13: check controls BEFORE trimming.
            validate_text_no_controls(&m, "merchant")?;
            let trimmed = m.trim().to_owned();
            if trimmed.is_empty() || trimmed.chars().count() > 80 {
                return Err(InsightsError::Invalid {
                    field: Some("merchant".to_owned()),
                    message: "merchant must be 1–80 characters".to_owned(),
                });
            }
            trimmed
        }
        None => existing.merchant.clone(),
    };
    let new_description = if is_manual {
        new_merchant.clone()
    } else {
        existing.description.clone()
    };

    let new_note = match req.note {
        Some(n) => {
            validate_text_no_controls(&n, "note")?;
            let trimmed = n.trim().to_owned();
            if trimmed.chars().count() > 200 {
                return Err(InsightsError::Invalid {
                    field: Some("note".to_owned()),
                    message: "note must be at most 200 characters".to_owned(),
                });
            }
            trimmed
        }
        None => existing.note.clone(),
    };

    let new_day = match req.day {
        Some(d_str) => {
            let d = Day::parse(d_str.trim()).map_err(|msg| InsightsError::Invalid {
                field: Some("day".to_owned()),
                message: msg.to_owned(),
            })?;
            if d > today.local {
                return Err(InsightsError::Invalid {
                    field: Some("day".to_owned()),
                    message: "date cannot be in the future".to_owned(),
                });
            }
            d
        }
        None => existing.booked_on,
    };

    let new_wire_flow = req.flow.unwrap_or_else(|| existing.wire_flow());

    let new_amount = if is_manual {
        let mag = match req.amount {
            Some(a_str) => {
                let m =
                    Money::parse_strict(a_str.trim()).map_err(|msg| InsightsError::Invalid {
                        field: Some("amount".to_owned()),
                        message: msg.to_owned(),
                    })?;
                if !m.is_positive() || m.cents() > 999_999_900 {
                    return Err(InsightsError::Invalid {
                        field: Some("amount".to_owned()),
                        message: "amount must be positive and at most 9,999,999.00".to_owned(),
                    });
                }
                m
            }
            None => existing.amount.abs(),
        };
        match new_wire_flow {
            TxFlow::Spend | TxFlow::Transfer | TxFlow::Work => negated(mag)?,
            TxFlow::Refund | TxFlow::Income => mag,
        }
    } else {
        // Bank row sign rule (§2.3): debit may be spend, transfer, work; credit may be refund, income, transfer
        let ok = if existing.amount.is_negative() {
            matches!(
                new_wire_flow,
                TxFlow::Spend | TxFlow::Transfer | TxFlow::Work
            )
        } else {
            matches!(
                new_wire_flow,
                TxFlow::Refund | TxFlow::Income | TxFlow::Transfer
            )
        };
        if !ok {
            return Err(InsightsError::InvalidTransition(
                "flow contradicts the bank row's sign".to_owned(),
            ));
        }
        existing.amount
    };

    let new_stored_flow = new_wire_flow.stored_flow();

    // A rule decided this row's category, or its flow. It keeps the credit until
    // the owner changes that decision.
    let category_unchanged = match &req.category {
        PatchField::Missing => true,
        PatchField::Null => existing.category.is_none(),
        PatchField::Value(cat) => existing.category.as_ref() == Some(cat),
    };
    let keeps_decision = category_unchanged && new_stored_flow == existing.flow;

    // Category handling: non-spend flow clears category; changed category recorded as manual
    let (new_category, new_cat_by): (Option<String>, Option<String>) = if keeps_decision {
        (existing.category.clone(), existing.category_by.clone())
    } else if !new_wire_flow.is_spend_like() {
        (None, None)
    } else {
        match req.category {
            PatchField::Missing | PatchField::Null => (None, None),
            PatchField::Value(cat) => {
                let ok = tx
                    .query_opt("SELECT 1 FROM ledger.category WHERE name = $1", &[&cat])
                    .await
                    .map_err(map_pg_err)?
                    .is_some();
                if !ok {
                    return Err(InsightsError::Invalid {
                        field: Some("category".to_owned()),
                        message: "unknown category".to_owned(),
                    });
                }
                (Some(cat), Some("manual".to_owned()))
            }
        }
    };

    let day_str = new_day.to_string();
    let amt_str = new_amount.to_wire();
    let now_str = format_utc_rfc3339(now_ms);

    tx.execute(
        "UPDATE ledger.transaction
         SET version = version + 1,
             booked_on = ($2::text)::date,
             amount = ($3::text)::numeric,
             merchant = $4,
             description = $5,
             flow = $6,
             category = $7,
             category_by = $8,
             rule_id = CASE WHEN $9 THEN rule_id END,
             note = $10,
             updated_at = ($11::text)::timestamptz
         WHERE id = $1",
        &[
            &id,
            &day_str,
            &amt_str,
            &new_merchant,
            &new_description,
            &new_stored_flow,
            &new_category,
            &new_cat_by,
            &keeps_decision,
            &new_note,
            &now_str,
        ],
    )
    .await
    .map_err(map_pg_err)?;

    // Reconsider the row where it is now, and whatever it left behind where it was.
    // An edit of anything else is no reason to part a pair.
    let same_purchase = (existing.booked_on, existing.amount) == (new_day, new_amount)
        && merchant_key(&existing.merchant) == merchant_key(&new_merchant);
    if is_manual && !same_purchase {
        reconcile_duplicates(
            &tx,
            &existing.account,
            &[
                DupSeed {
                    booked_on: existing.booked_on,
                    amount: existing.amount,
                    merchant_key: merchant_key(&existing.merchant),
                },
                DupSeed {
                    booked_on: new_day,
                    amount: new_amount,
                    merchant_key: merchant_key(&new_merchant),
                },
            ],
            &HashSet::from([id]),
            &HashSet::new(),
            Some(id),
            now_ms,
        )
        .await?;
    }

    let updated = load_reported_row(&tx, id, today.local)
        .await?
        .ok_or_else(|| InsightsError::Unavailable("updated row missing".to_owned()))?;
    let review_total = settle_and_count_review(&tx, today.local, started).await?;

    let _hold = commit_gate().await?;
    tx.commit().await.map_err(map_pg_err)?;

    let possible_duplicate = updated.duplicate_of.is_some();
    Ok(TransactionMutationResponse {
        tx: updated.to_wire(),
        possible_duplicate,
        review_total,
    })
}

pub(crate) async fn set_transaction_category(
    db: &InsightsDb,
    now_ms: i64,
    id: i64,
    req: SetCategoryRequest,
    commit_gate: CommitGate,
) -> Result<SetCategoryResponse, InsightsError> {
    if req.rule && req.preview.is_none() {
        return Err(InsightsError::BadRequest {
            field: Some("preview".to_owned()),
            message: "preview digest is required when rule is true".to_owned(),
        });
    }

    let started = Instant::now();
    let mut client = db.pool.get().await.map_err(map_pool_err)?;
    let tx = client.transaction().await.map_err(map_pg_err)?;
    lock_ledger_state(&tx).await?;
    let today = load_today_clock(&tx, now_ms).await?;

    // Validate category exists
    let cat_exists = tx
        .query_opt(
            "SELECT 1 FROM ledger.category WHERE name = $1",
            &[&req.category],
        )
        .await
        .map_err(map_pg_err)?
        .is_some();
    if !cat_exists {
        return Err(InsightsError::Invalid {
            field: Some("category".to_owned()),
            message: "unknown category".to_owned(),
        });
    }

    let existing = load_tx_row(&tx, id)
        .await?
        .filter(|r| !r.is_superseded())
        .ok_or_else(|| InsightsError::NotFound("transaction not found".to_owned()))?;

    if existing.version != req.expected_version {
        return Err(InsightsError::Conflict(
            "transaction changed since it was read".to_owned(),
        ));
    }
    if existing.flow != "spend" {
        return Err(InsightsError::Invalid {
            field: Some("category".to_owned()),
            message: "category can only be set on spend or refund rows".to_owned(),
        });
    }

    let now_str = format_utc_rfc3339(now_ms);
    let mut rule_applied_to = 0_i64;

    if req.rule {
        // The same rows as in the preview, seen from now.
        let as_of = AsOf::report(now_ms, today.local);
        let (preview_resp, existing_rule, match_ids) =
            preview_rule_in_client(&tx, id, &req.category, &as_of).await?;
        let sent_preview = req.preview.as_deref().unwrap_or("");
        if preview_resp.preview != sent_preview {
            return Err(InsightsError::PreviewChanged(
                "rule preview changed since it was computed".to_owned(),
            ));
        }

        let rule_id = match existing_rule {
            None => {
                let min_prio: Option<i32> = tx
                    .query_one("SELECT min(priority) FROM ledger.rule", &[])
                    .await
                    .map_err(map_pg_err)?
                    .get(0);
                let top_prio = min_prio.map_or(1, |m| m - 1);
                let new_rule_id: i64 = tx
                    .query_one(
                        "INSERT INTO ledger.rule
                            (priority, match_type, pattern, category, flow, enabled, created_at)
                         VALUES ($1, 'contains', $2, $3, NULL, true, ($4::text)::timestamptz)
                         RETURNING id",
                        &[&top_prio, &preview_resp.pattern, &req.category, &now_str],
                    )
                    .await
                    .map_err(map_pg_err)?
                    .get(0);
                new_rule_id
            }
            Some(r) if r.enabled && r.category.as_deref() == Some(req.category.as_str()) => r.id,
            Some(r) => {
                return Err(InsightsError::RuleExists {
                    message: "a contains rule already exists for this pattern".to_owned(),
                    category: r.category,
                    flow: r.flow,
                });
            }
        };

        let n = tx
            .execute(
                "UPDATE ledger.transaction
                 SET version = version + 1,
                     category = $2,
                     category_by = 'rule',
                     rule_id = $3,
                     updated_at = ($4::text)::timestamptz
                 WHERE id = ANY($1) AND category IS NULL AND status <> 'superseded'",
                &[&match_ids, &req.category, &rule_id, &now_str],
            )
            .await
            .map_err(map_pg_err)?;
        // All of the previewed rows, or none (Contract §2.3).
        if n != match_ids.len() as u64 {
            return Err(InsightsError::PreviewChanged(
                "the rule does not reach every previewed row".to_owned(),
            ));
        }
        rule_applied_to = n as i64;
    }

    // Set target row's category as manual
    tx.execute(
        "UPDATE ledger.transaction
         SET version = version + 1,
             category = $2,
             category_by = 'manual',
             rule_id = NULL,
             updated_at = ($3::text)::timestamptz
         WHERE id = $1",
        &[&id, &req.category, &now_str],
    )
    .await
    .map_err(map_pg_err)?;

    let updated = load_reported_row(&tx, id, today.local)
        .await?
        .ok_or_else(|| InsightsError::Unavailable("updated row missing".to_owned()))?;
    let review_total = settle_and_count_review(&tx, today.local, started).await?;

    let _hold = commit_gate().await?;
    tx.commit().await.map_err(map_pg_err)?;

    Ok(SetCategoryResponse {
        tx: updated.to_wire(),
        rule_applied_to,
        review_total,
    })
}

pub(crate) async fn resolve_duplicate(
    db: &InsightsDb,
    now_ms: i64,
    id: i64,
    req: ResolveDuplicateRequest,
    commit_gate: CommitGate,
) -> Result<ResolveDuplicateResponse, InsightsError> {
    let started = Instant::now();
    let mut client = db.pool.get().await.map_err(map_pool_err)?;
    let tx = client.transaction().await.map_err(map_pg_err)?;
    lock_ledger_state(&tx).await?;
    let today = load_today_clock(&tx, now_ms).await?;

    let manual = load_tx_row(&tx, id)
        .await?
        .ok_or_else(|| InsightsError::NotFound("transaction not found".to_owned()))?;
    if manual.is_superseded() {
        return Err(InsightsError::Conflict(
            "duplicate already resolved".to_owned(),
        ));
    }
    let Some(bank_id) = manual.duplicate_of else {
        return Err(InsightsError::Conflict(
            "duplicate already resolved".to_owned(),
        ));
    };
    let bank = load_tx_row(&tx, bank_id)
        .await?
        .filter(|r| !r.is_superseded())
        .ok_or_else(|| InsightsError::Conflict("original transaction unavailable".to_owned()))?;

    // The reports show the entry as a purchase of its own until then, and a rule may
    // be about to apply to it.
    if bank.booked_on > today.local {
        return Err(InsightsError::Conflict(
            "the bank row is booked ahead; decide on its day".to_owned(),
        ));
    }

    if manual.version != req.expected_version || bank.version != req.original_expected_version {
        return Err(InsightsError::Conflict(
            "transaction changed since it was read".to_owned(),
        ));
    }

    let now_str = format_utc_rfc3339(now_ms);
    let kept: Vec<Tx> = match req.resolution {
        DuplicateResolution::Same => {
            // Merge notes: bank note + " · " + manual note (skip empty sides, stored limit 500)
            let merged_note = match (bank.note.trim(), manual.note.trim()) {
                ("", "") => String::new(),
                (a, "") => a.to_owned(),
                ("", b) => b.to_owned(),
                (a, b) => format!("{a} · {b}"),
            };
            // Fable minor 20: return 422 invalid instead of hitting DB CHECK (503).
            if merged_note.chars().count() > 500 {
                return Err(InsightsError::Invalid {
                    field: Some("note".to_owned()),
                    message: "merged note exceeds 500 characters".to_owned(),
                });
            }
            // The manual category moves to the bank row only if the user chose it and the
            // bank row has none. The bank row keeps its own flow, and a transfer, work or
            // income row cannot carry a category (Contract §3.3).
            let move_cat = manual.category_by.as_deref() == Some("manual")
                && manual.category.is_some()
                && bank.category.is_none()
                && bank.flow == "spend";

            if move_cat {
                tx.execute(
                    "UPDATE ledger.transaction
                     SET version = version + 1,
                         note = $2,
                         category = $3,
                         category_by = 'manual',
                         rule_id = NULL,
                         updated_at = ($4::text)::timestamptz
                     WHERE id = $1",
                    &[&bank_id, &merged_note, &manual.category, &now_str],
                )
                .await
                .map_err(map_pg_err)?;
            } else {
                tx.execute(
                    "UPDATE ledger.transaction
                     SET version = version + 1,
                         note = $2,
                         updated_at = ($3::text)::timestamptz
                     WHERE id = $1",
                    &[&bank_id, &merged_note, &now_str],
                )
                .await
                .map_err(map_pg_err)?;
            }

            tx.execute(
                "UPDATE ledger.transaction
                 SET version = version + 1,
                     status = 'superseded',
                     duplicate_of = NULL,
                     superseded_by = $2,
                     updated_at = ($3::text)::timestamptz
                 WHERE id = $1",
                &[&id, &bank_id, &now_str],
            )
            .await
            .map_err(map_pg_err)?;

            let updated_bank = load_tx_row(&tx, bank_id)
                .await?
                .ok_or_else(|| InsightsError::Unavailable("bank row missing".to_owned()))?;
            vec![updated_bank.to_wire()]
        }
        DuplicateResolution::Both => {
            tx.execute(
                "INSERT INTO ledger.duplicate_pair (manual_id, bank_id, decided_at)
                 VALUES ($1, $2, ($3::text)::timestamptz)
                 ON CONFLICT (manual_id, bank_id) DO NOTHING",
                &[&id, &bank_id, &now_str],
            )
            .await
            .map_err(map_pg_err)?;

            tx.execute(
                "UPDATE ledger.transaction
                 SET version = version + 1,
                     duplicate_of = NULL,
                     updated_at = ($2::text)::timestamptz
                 WHERE id = $1",
                &[&id, &now_str],
            )
            .await
            .map_err(map_pg_err)?;

            let updated_bank = load_tx_row(&tx, bank_id)
                .await?
                .ok_or_else(|| InsightsError::Unavailable("bank row missing".to_owned()))?;
            let updated_manual = load_tx_row(&tx, id)
                .await?
                .ok_or_else(|| InsightsError::Unavailable("manual row missing".to_owned()))?;
            vec![updated_bank.to_wire(), updated_manual.to_wire()]
        }
    };

    let review_total = settle_and_count_review(&tx, today.local, started).await?;
    let _hold = commit_gate().await?;
    tx.commit().await.map_err(map_pg_err)?;

    Ok(ResolveDuplicateResponse { kept, review_total })
}

pub(crate) async fn put_subscription(
    db: &InsightsDb,
    now_ms: i64,
    mkey: &str,
    month: Month,
    req: PutSubscriptionRequest,
    commit_gate: CommitGate,
) -> Result<PutSubscriptionResponse, InsightsError> {
    let key_norm = merchant_key(mkey);
    if key_norm.is_empty() {
        return Err(InsightsError::NotFound("unknown merchant key".to_owned()));
    }

    let started = Instant::now();
    let mut client = db.pool.get().await.map_err(map_pool_err)?;
    let tx = client.transaction().await.map_err(map_pg_err)?;
    lock_ledger_state(&tx).await?;

    let today = load_today_clock(&tx, now_ms).await?;

    let known_merchant = find_merchant_by_key(&tx, &key_norm, today.local).await?;
    let has_decision = tx
        .query_opt(
            "SELECT 1 FROM ledger.subscription_decision WHERE merchant_key = $1",
            &[&key_norm],
        )
        .await
        .map_err(map_pg_err)?
        .is_some();
    if known_merchant.is_none() && !has_decision {
        return Err(InsightsError::NotFound("unknown merchant key".to_owned()));
    }

    let now_str = format_utc_rfc3339(now_ms);
    let explicit_decided = match req.decision {
        SubscriptionAction::Confirmed => {
            tx.execute(
                "INSERT INTO ledger.subscription_decision (merchant_key, decision, decided_at)
                 VALUES ($1, 'confirmed', ($2::text)::timestamptz)
                 ON CONFLICT (merchant_key) DO UPDATE
                     SET decision = 'confirmed', decided_at = EXCLUDED.decided_at",
                &[&key_norm, &now_str],
            )
            .await
            .map_err(map_pg_err)?;
            Some(SubscriptionDecided {
                merchant: known_merchant.unwrap_or_else(|| key_norm.clone()),
                merchant_key: key_norm.clone(),
                decision: SubscriptionDecisionKind::Confirmed,
            })
        }
        SubscriptionAction::Dismissed => {
            tx.execute(
                "INSERT INTO ledger.subscription_decision (merchant_key, decision, decided_at)
                 VALUES ($1, 'dismissed', ($2::text)::timestamptz)
                 ON CONFLICT (merchant_key) DO UPDATE
                     SET decision = 'dismissed', decided_at = EXCLUDED.decided_at",
                &[&key_norm, &now_str],
            )
            .await
            .map_err(map_pg_err)?;
            Some(SubscriptionDecided {
                merchant: known_merchant.unwrap_or_else(|| key_norm.clone()),
                merchant_key: key_norm.clone(),
                decision: SubscriptionDecisionKind::Dismissed,
            })
        }
        SubscriptionAction::Undo => {
            tx.execute(
                "DELETE FROM ledger.subscription_decision WHERE merchant_key = $1",
                &[&key_norm],
            )
            .await
            .map_err(map_pg_err)?;
            None
        }
    };

    // The answer below is built from the evidence, so it must be up to date.
    let review_total = settle_and_count_review(&tx, today.local, started).await?;
    let (evidence, decisions, enough_history) =
        load_subscription_facts(&tx, month, &AsOf::recorded(today.local)).await?;
    let subscriptions =
        compute_subscriptions(&evidence, &decisions, enough_history, explicit_decided)
            .map_err(InsightsError::Unavailable)?;

    let _hold = commit_gate().await?;
    tx.commit().await.map_err(map_pg_err)?;

    Ok(PutSubscriptionResponse {
        subscriptions,
        review_total,
    })
}

pub(crate) async fn commit_import(
    db: &InsightsDb,
    now_ms: i64,
    params: ImportCommitParams,
    csv_bytes: Vec<u8>,
    commit_gate: CommitGate,
) -> Result<ImportCommitResponse, InsightsError> {
    let started = Instant::now();
    let mut client = db.pool.get().await.map_err(map_pool_err)?;
    let tx = client.transaction().await.map_err(map_pg_err)?;
    lock_ledger_state(&tx).await?;

    let today = load_today_clock(&tx, now_ms).await?;

    let actual_sha_bytes = penatia_insights::digest::sha256_bytes(&csv_bytes);
    let actual_sha_hex = hex::encode(actual_sha_bytes);
    if !actual_sha_hex.eq_ignore_ascii_case(&params.sha256) {
        return Err(InsightsError::BadRequest {
            field: Some("sha256".to_owned()),
            message: "file SHA-256 does not match query parameter".to_owned(),
        });
    }

    // Check known (account, file_sha256) BEFORE preview drift (§2.3)
    let sha_slice: &[u8] = actual_sha_bytes.as_slice();
    if let Some(existing) = tx
        .query_opt(
            "SELECT round(extract(epoch FROM imported_at) * 1000)::bigint
             FROM ledger.import_batch
             WHERE account = $1 AND file_sha256 = $2",
            &[&params.account, &sha_slice],
        )
        .await
        .map_err(map_pg_err)?
    {
        return Err(InsightsError::AlreadyImported {
            message: "this file has already been imported for this account".to_owned(),
            imported_at: existing.get(0),
        });
    }

    let preview_params = ImportPreviewParams {
        account: params.account.clone(),
        name: params.name.clone(),
        period: params.period,
    };
    let plan = build_import_plan(&tx, &preview_params, &csv_bytes, today.local).await?;

    if plan.preview.preview != params.preview {
        return Err(InsightsError::PreviewChanged(
            "import preview changed since it was computed".to_owned(),
        ));
    }

    let now_str = format_utc_rfc3339(now_ms);
    let (pf_str, pt_str) = if plan.preview.period_certified {
        match params.period {
            Some((f, t)) => (Some(f.to_string()), Some(t.to_string())),
            None => (None, None),
        }
    } else {
        (None, None)
    };
    let rf_str = plan.preview.rows_from.map(|d| d.to_string());
    let rt_str = plan.preview.rows_to.map(|d| d.to_string());
    let rows_new_i32 = i32::try_from(plan.preview.new).unwrap_or(i32::MAX);
    let rows_dup_i32 = i32::try_from(plan.preview.duplicate).unwrap_or(i32::MAX);
    let rows_rej_i32 = i32::try_from(plan.preview.rejected).unwrap_or(i32::MAX);
    let file_sha_slice: &[u8] = plan.file_sha256_bytes.as_slice();

    let batch_id: i64 = tx
        .query_one(
            "INSERT INTO ledger.import_batch
                (account, file_sha256, parser, file_name, period_from, period_to,
                 rows_from, rows_to, rows_new, rows_duplicate, rows_rejected, imported_at)
             VALUES ($1, $2, $3, $4, ($5::text)::date, ($6::text)::date,
                     ($7::text)::date, ($8::text)::date, $9, $10, $11, ($12::text)::timestamptz)
             RETURNING id",
            &[
                &params.account,
                &file_sha_slice,
                &plan.preview.parser,
                &params.name,
                &pf_str,
                &pt_str,
                &rf_str,
                &rt_str,
                &rows_new_i32,
                &rows_dup_i32,
                &rows_rej_i32,
                &now_str,
            ],
        )
        .await
        .map_err(map_pg_err)?
        .get(0);

    // Insert ONLY new rows, in one statement and in ascending file order, so that
    // duplicates never burn identity ids (§8.5 a15-success) and the lowest id is the
    // lowest line, as the plan of the pairs assumes.
    let new_rows: Vec<&PlannedImportRow> = plan
        .rows
        .iter()
        .filter(|r| {
            matches!(
                r.result,
                ImportItemResult::New | ImportItemResult::NewManualMatch
            )
        })
        .collect();
    let mut days = Vec::with_capacity(new_rows.len());
    let mut amounts = Vec::with_capacity(new_rows.len());
    for row in &new_rows {
        let (Some(day), Some(amount)) = (row.day, row.amount) else {
            return Err(InsightsError::Unavailable(
                "an importable row has no day or amount".to_owned(),
            ));
        };
        days.push(day.to_string());
        amounts.push(amount.to_wire());
    }
    let texts = |of: fn(&PlannedImportRow) -> Option<&str>, missing: &'static str| {
        let texts = new_rows.iter().map(|r| of(r).unwrap_or(missing));
        texts.collect::<Vec<&str>>()
    };
    let descriptions = texts(|r| r.description.as_deref(), "");
    let references = texts(|r| r.reference.as_deref(), "");
    let merchants = texts(|r| r.merchant.as_deref(), "");
    let fingerprints = texts(|r| r.fingerprint.as_deref(), "");
    let flows = texts(|r| r.stored_flow.as_deref(), "spend");
    let categories: Vec<Option<&str>> = new_rows.iter().map(|r| r.category.as_deref()).collect();
    let rules: Vec<Option<i64>> = new_rows.iter().map(|r| r.rule_id).collect();
    // Finding 16: `category_by = 'rule'` for flow-only rules as well as category rules.
    let inserted = tx
        .query(
            "INSERT INTO ledger.transaction
                (account, booked_on, amount, ccy, description, reference, merchant,
                 category, category_by, rule_id, flow, origin, status, fingerprint,
                 batch_id, note, created_at, updated_at)
             SELECT $1, q.booked_on::date, q.amount::numeric, 'SGD', q.description, q.reference,
                    q.merchant, q.category, CASE WHEN q.rule_id IS NOT NULL THEN 'rule' END,
                    q.rule_id, q.flow, 'csv', 'posted', q.fingerprint,
                    $11, '', ($12::text)::timestamptz, ($12::text)::timestamptz
             FROM unnest($2::text[], $3::text[], $4::text[], $5::text[], $6::text[],
                         $7::text[], $8::bigint[], $9::text[], $10::text[]) WITH ORDINALITY
                 AS q(booked_on, amount, description, reference, merchant, category, rule_id,
                      flow, fingerprint, line)
             ORDER BY q.line
             RETURNING id",
            &[
                &params.account,
                &days,
                &amounts,
                &descriptions,
                &references,
                &merchants,
                &categories,
                &rules,
                &flows,
                &fingerprints,
                &batch_id,
                &now_str,
            ],
        )
        .await
        .map_err(map_pg_err)?;
    let id_of_line: HashMap<usize, i64> = new_rows
        .iter()
        .zip(&inserted)
        .map(|(row, r)| (row.line, r.get(0)))
        .collect();
    let pairs = plan
        .pairs
        .iter()
        .map(|c| {
            let bank = match c.bank {
                None => None,
                Some(DupBankKey::Existing(id)) => Some(id),
                Some(DupBankKey::PendingLine(line)) => {
                    Some(id_of_line.get(&line).copied().ok_or_else(|| {
                        InsightsError::Unavailable("a paired line was not stored".to_owned())
                    })?)
                }
            };
            Ok((c.manual_id, bank))
        })
        .collect::<Result<Vec<_>, InsightsError>>()?;
    store_pairs(&tx, &pairs, None, now_ms).await?;

    // Compute coverage for target month using bounded SQL (§2.3 & Fable 2).
    let cov_month = params
        .period
        .map(|(_, pt)| pt.month())
        .or_else(|| plan.preview.rows_to.map(Day::month));

    let coverage = if let Some(m) = cov_month {
        let (batches, bank_months) =
            load_coverage_inputs(&tx, &BTreeSet::from([m]), &AsOf::latest()).await?;
        Some(compute_month_coverage(&batches, &bank_months, m))
    } else {
        None
    };

    let review_total = settle_and_count_review(&tx, today.local, started).await?;

    let _hold = commit_gate().await?;
    tx.commit().await.map_err(map_pg_err)?;

    Ok(ImportCommitResponse {
        batch_id: batch_id.to_string(),
        rows_new: plan.preview.new,
        rows_duplicate: plan.preview.duplicate,
        rows_rejected: plan.preview.rejected,
        period_certified: plan.preview.period_certified,
        warning: plan.preview.warning,
        coverage,
        review_total,
    })
}

fn map_wealth_setter_err(err: tokio_postgres::Error, default_field: &str) -> InsightsError {
    if let Some(db_err) = err.as_db_error() {
        let code = db_err.code().code();
        let msg = db_err.message();
        if code == "57014" {
            return InsightsError::Timeout("insights query timed out".to_owned());
        }
        if code == "P0002" || msg.starts_with("not_found:") {
            return InsightsError::NotFound(
                msg.strip_prefix("not_found:")
                    .unwrap_or(msg)
                    .trim()
                    .to_owned(),
            );
        }
        if code == "22023" || msg.starts_with("invalid:") {
            let field = if msg.contains("day") {
                "day"
            } else {
                default_field
            };
            return InsightsError::Invalid {
                field: Some(field.to_owned()),
                message: msg
                    .strip_prefix("invalid:")
                    .unwrap_or(msg)
                    .trim()
                    .to_owned(),
            };
        }
    }
    InsightsError::Unavailable("insights data temporarily unavailable".to_owned())
}

/// A holding the owner can set a value for today.
struct ActiveHolding {
    opened_on: Day,
}

/// Find `holding_id` if it is of `kind` and active today. An unknown, closed,
/// not yet opened, or wrong-kind holding is `404 not_found` whatever else the
/// request says (Contract §§2.3, 3.3). The SQL setters check again under lock.
async fn load_active_holding<C: GenericClient>(
    tx: &C,
    holding_id: &str,
    kind: &str,
    today: Day,
) -> Result<ActiveHolding, InsightsError> {
    tx.query_opt(
        "SELECT opened_on::text
         FROM wealth.holding
         WHERE id = $1
           AND kind = $2
           AND opened_on <= ($3::text)::date
           AND (closed_on IS NULL OR closed_on > ($3::text)::date)",
        &[&holding_id, &kind, &today.to_string()],
    )
    .await
    .map_err(map_pg_err)?
    .map(|r| {
        Day::parse(r.get(0))
            .map(|opened_on| ActiveHolding { opened_on })
            .map_err(|_| InsightsError::Unavailable("invalid holding opened_on".to_owned()))
    })
    .transpose()?
    .ok_or_else(|| InsightsError::NotFound(format!("no active {kind} holding with that id")))
}

/// A market holding can be priced only for a day on which it was held.
async fn require_live_position<C: GenericClient>(
    tx: &C,
    holding_id: &str,
    day: Day,
) -> Result<(), InsightsError> {
    let live = tx
        .query_opt(
            "SELECT quantity > 0
             FROM wealth.position
             WHERE holding_id = $1 AND as_of <= ($2::text)::date
             ORDER BY as_of DESC
             LIMIT 1",
            &[&holding_id, &day.to_string()],
        )
        .await
        .map_err(map_pg_err)?
        .is_some_and(|r| r.get(0));
    if live {
        Ok(())
    } else {
        Err(InsightsError::NotFound(
            "holding has no position on that date".to_owned(),
        ))
    }
}

fn parse_setter_day(text: &str, opened_on: Day, today: Day) -> Result<Day, InsightsError> {
    let invalid = |message: &str| InsightsError::Invalid {
        field: Some("day".to_owned()),
        message: message.to_owned(),
    };
    let day = Day::parse(text.trim()).map_err(invalid)?;
    if day > today {
        return Err(invalid("date cannot be in the future"));
    }
    if day < opened_on {
        return Err(invalid("date is before holding opened_on"));
    }
    Ok(day)
}

fn parse_setter_balance(text: &str) -> Result<Money, InsightsError> {
    let invalid = |message: &str| InsightsError::Invalid {
        field: Some("amount".to_owned()),
        message: message.to_owned(),
    };
    let amount = Money::parse_strict(text.trim()).map_err(invalid)?;
    if amount.is_negative() || amount.cents() > 9_999_999_900 {
        return Err(invalid("amount must be between 0 and 99,999,999.00"));
    }
    Ok(amount)
}

fn check_setter_price(text: &str) -> Result<(), InsightsError> {
    let invalid = |message: &str| InsightsError::Invalid {
        field: Some("price".to_owned()),
        message: message.to_owned(),
    };
    let price = Decimal::parse_strict(text.trim()).map_err(invalid)?;
    if !price.is_positive() || price.scale > 8 {
        return Err(invalid(
            "price must be positive with at most 8 decimal places",
        ));
    }
    let one = penatia_insights::money::pow10(u32::from(price.scale))
        .map_err(|_| invalid("price scale out of range"))?;
    if price.mantissa > 99_999_999_i128 * one {
        return Err(invalid("price must be at most 99,999,999"));
    }
    Ok(())
}

pub(crate) async fn set_manual_balance(
    db: &InsightsDb,
    now_ms: i64,
    req: PostManualBalanceRequest,
    commit_gate: CommitGate,
) -> Result<WealthMutationResponse, InsightsError> {
    let mut client = db.pool.get().await.map_err(map_pool_err)?;
    let tx = client.transaction().await.map_err(map_pg_err)?;
    let today = load_today_clock(&tx, now_ms).await?;

    let holding = load_active_holding(&tx, &req.holding_id, "manual", today.local).await?;
    let amount = parse_setter_balance(&req.amount)?;
    let day = parse_setter_day(&req.day, holding.opened_on, today.local)?;

    tx.execute(
        "SELECT wealth.set_manual_balance($1, ($2::text)::date, ($3::text)::numeric, ($4::text)::date, ($5::text)::timestamptz)",
        &[
            &req.holding_id,
            &day.to_string(),
            &amount.to_wire(),
            &today.local.to_string(),
            &format_utc_rfc3339(now_ms),
        ],
    )
    .await
    .map_err(|e| map_wealth_setter_err(e, "amount"))?;

    let holding = reload_holding_in_tx(&tx, &req.holding_id, today, now_ms).await?;
    let _hold = commit_gate().await?;
    tx.commit().await.map_err(map_pg_err)?;

    Ok(WealthMutationResponse { holding })
}

pub(crate) async fn set_manual_price(
    db: &InsightsDb,
    now_ms: i64,
    req: PostManualPriceRequest,
    commit_gate: CommitGate,
) -> Result<WealthMutationResponse, InsightsError> {
    let mut client = db.pool.get().await.map_err(map_pool_err)?;
    let tx = client.transaction().await.map_err(map_pg_err)?;
    let today = load_today_clock(&tx, now_ms).await?;

    let holding = load_active_holding(&tx, &req.holding_id, "market", today.local).await?;
    require_live_position(&tx, &req.holding_id, today.local).await?;
    check_setter_price(&req.price)?;
    let day = parse_setter_day(&req.day, holding.opened_on, today.local)?;
    require_live_position(&tx, &req.holding_id, day).await?;

    tx.execute(
        "SELECT wealth.set_manual_price($1, ($2::text)::date, ($3::text)::numeric, ($4::text)::date, ($5::text)::timestamptz)",
        &[
            &req.holding_id,
            &day.to_string(),
            &req.price.trim(),
            &today.local.to_string(),
            &format_utc_rfc3339(now_ms),
        ],
    )
    .await
    .map_err(|e| map_wealth_setter_err(e, "price"))?;

    let holding = reload_holding_in_tx(&tx, &req.holding_id, today, now_ms).await?;
    let _hold = commit_gate().await?;
    tx.commit().await.map_err(map_pg_err)?;

    Ok(WealthMutationResponse { holding })
}

async fn reload_holding_in_tx<C: GenericClient>(
    tx: &C,
    holding_id: &str,
    today: penatia_insights::types::TodayClock,
    now_ms: i64,
) -> Result<penatia_insights::types::Holding, InsightsError> {
    let wf = load_wealth_facts(
        tx,
        today.local,
        now_ms,
        WealthLoad {
            series_from: None,
            balance_history: true,
        },
    )
    .await?;
    let dummy_env = penatia_insights::types::Envelope {
        as_of: now_ms,
        today,
        sources: Vec::new(),
        errors: std::collections::BTreeMap::new(),
    };
    let computed = compute_wealth(
        &wf,
        dummy_env,
        today.local,
        "7d",
        WealthCcy::Sgd,
        WealthScope::All,
    )
    .map_err(|_| InsightsError::Unavailable("wealth computation failed".to_owned()))?;
    computed
        .response
        .accounts
        .into_iter()
        .flat_map(|a| a.holdings)
        .find(|h| h.id == holding_id)
        .ok_or_else(|| InsightsError::NotFound("holding not found".to_owned()))
}

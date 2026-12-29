//! Write transactions for [`super::InsightsDb`].
//!
//! Every write stages all database mutations inside a single transaction on
//! `insights_web`, calls `commit_gate` (which acquires `FOR SHARE` on the owner's
//! `app.principals` and `app.grants` rows and re-checks liveness against a
//! freshly sampled clock), commits the `insights_web` transaction while the
//! share lock is held, and then releases the share lock (§2.1 step 3).

use std::collections::HashSet;

use deadpool_postgres::GenericClient;
use penatia_insights::dates::{Day, Month, format_utc_rfc3339};
use penatia_insights::digest::client_request_hash;
use penatia_insights::money::{Decimal, Money};
use penatia_insights::personal::{
    TxRow, compute_month_coverage, compute_subscriptions_with_history,
};
use penatia_insights::ports::{CommitGate, ImportCommitParams, ImportPreviewParams, InsightsError};
use penatia_insights::rules::{
    DupBank, DupBankKey, DupManual, find_matching_rule, merchant_key, plan_duplicates,
    validate_account_alias as domain_validate_account_alias,
};
use penatia_insights::types::{
    CreateTransactionRequest, DuplicateResolution, ImportCommitResponse, ImportItemResult,
    PatchField, PatchTransactionRequest, PostManualBalanceRequest, PostManualPriceRequest,
    PutSubscriptionRequest, PutSubscriptionResponse, ResolveDuplicateRequest,
    ResolveDuplicateResponse, SetCategoryRequest, SetCategoryResponse, SubscriptionAction,
    SubscriptionDecided, SubscriptionDecisionKind, TransactionMutationResponse, Tx, TxFlow,
    WealthCcy, WealthMutationResponse, WealthScope,
};
use penatia_insights::wealth::compute_wealth;

use super::reads::{
    build_import_plan, decode_tx_row, load_import_batches, load_rules, load_subscription_facts,
    load_today_clock, load_wealth_facts_bounded, preview_rule_in_client,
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

async fn review_total_in_tx<C: GenericClient>(tx: &C) -> Result<i64, InsightsError> {
    let row = tx
        .query_one(
            "SELECT count(*)
             FROM ledger.transaction
             WHERE status <> 'superseded'
               AND (duplicate_of IS NOT NULL OR (flow = 'spend' AND category IS NULL))",
            &[],
        )
        .await
        .map_err(map_pg_err)?;
    Ok(row.get(0))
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

/// Re-evaluate pending duplicate pairings over the bounded neighborhood
/// `[min(touched_days) - 6, max(touched_days) + 6]` within `account` using
/// the shared deterministic `plan_duplicates` planner (Findings 2, 3, 6; Fable 2–5).
///
/// - Applies each final `duplicate_of` change at most once per row.
/// - Increments `version = version + 1` and updates `updated_at = now` for every
///   *existing* row whose pairing changed (skipping `version` bump only for
///   `skip_version_bump_id`, i.e., a row inserted at version 1 or already bumped
///   earlier in this same transaction).
async fn reconcile_duplicates_in_tx<C: GenericClient>(
    tx: &C,
    account: &str,
    touched_days: &[Day],
    now_ms: i64,
    skip_version_bump_id: Option<i64>,
) -> Result<(), InsightsError> {
    let (Some(&min_d), Some(&max_d)) = (touched_days.iter().min(), touched_days.iter().max())
    else {
        return Ok(());
    };
    let lo = min_d.sub_days(6).to_string();
    let hi = max_d.add_days(6).to_string();

    let rows = tx
        .query(
            "SELECT t.id, t.version, t.account, t.booked_on::text, t.amount::text, t.ccy,
                    t.description, t.merchant, t.category, t.category_by, r.pattern,
                    t.flow, t.origin, t.status, t.duplicate_of, t.note
             FROM ledger.transaction t
             LEFT JOIN ledger.rule r ON r.id = t.rule_id
             WHERE t.account = $1
               AND t.status <> 'superseded'
               AND t.booked_on BETWEEN ($2::text)::date AND ($3::text)::date
             ORDER BY t.id",
            &[&account, &lo, &hi],
        )
        .await
        .map_err(map_pg_err)?;

    let mut dup_manuals = Vec::new();
    let mut dup_banks = Vec::new();
    let mut manual_ids = Vec::new();

    for r in &rows {
        let t = decode_tx_row(r)?;
        if t.origin == "manual" && t.status == "provisional" {
            manual_ids.push(t.id);
            dup_manuals.push(DupManual {
                id: t.id,
                account: t.account,
                booked_on: t.booked_on,
                amount: t.amount,
                merchant_key: merchant_key(&t.merchant),
                current_duplicate_of: t.duplicate_of,
            });
        } else if t.origin == "csv" && t.status == "posted" {
            dup_banks.push(DupBank {
                key: DupBankKey::Existing(t.id),
                account: t.account,
                booked_on: t.booked_on,
                amount: t.amount,
                merchant_key: merchant_key(&t.merchant),
            });
        }
    }

    if dup_manuals.is_empty() {
        return Ok(());
    }

    let pair_rows = tx
        .query(
            "SELECT manual_id, bank_id FROM ledger.duplicate_pair WHERE manual_id = ANY($1)",
            &[&manual_ids],
        )
        .await
        .map_err(map_pg_err)?;
    let excluded_pairs: HashSet<(i64, i64)> = pair_rows
        .into_iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();

    let plan = plan_duplicates(&dup_manuals, &dup_banks, &excluded_pairs);
    let now_str = format_utc_rfc3339(now_ms);

    for m in &dup_manuals {
        let planned_bank_id = plan.get(&m.id).copied().flatten().and_then(|k| match k {
            DupBankKey::Existing(bid) => Some(bid),
            DupBankKey::PendingLine(_) => None,
        });
        if m.current_duplicate_of != planned_bank_id {
            if Some(m.id) == skip_version_bump_id {
                tx.execute(
                    "UPDATE ledger.transaction
                     SET duplicate_of = $2
                     WHERE id = $1",
                    &[&m.id, &planned_bank_id],
                )
                .await
                .map_err(map_pg_err)?;
            } else {
                tx.execute(
                    "UPDATE ledger.transaction
                     SET duplicate_of = $2,
                         version = version + 1,
                         updated_at = ($3::text)::timestamptz
                     WHERE id = $1",
                    &[&m.id, &planned_bank_id, &now_str],
                )
                .await
                .map_err(map_pg_err)?;
            }
        }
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
        let row = load_tx_row(&tx, target_id)
            .await?
            .ok_or_else(|| InsightsError::Unavailable("missing existing row".to_owned()))?;
        let review_total = review_total_in_tx(&tx).await?;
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

    // Resolve account alias only for brand-new inserts (bounded LIMIT 2 query, Fable 2).
    let account = match req.account {
        Some(a) => a,
        None => {
            let known = tx
                .query(
                    "SELECT account FROM (
                         SELECT DISTINCT account FROM ledger.import_batch
                         UNION
                         SELECT DISTINCT account FROM ledger.transaction
                     ) a
                     ORDER BY account
                     LIMIT 2",
                    &[],
                )
                .await
                .map_err(map_pg_err)?;
            if known.len() == 1 {
                known[0].get(0)
            } else {
                "personal".to_owned()
            }
        }
    };

    let signed_amount = match req.flow {
        TxFlow::Spend | TxFlow::Transfer | TxFlow::Work => -pos_amount,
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

    reconcile_duplicates_in_tx(&tx, &account, &[day], now_ms, Some(new_id)).await?;

    let row = load_tx_row(&tx, new_id)
        .await?
        .ok_or_else(|| InsightsError::Unavailable("inserted row missing".to_owned()))?;
    let review_total = review_total_in_tx(&tx).await?;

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
            TxFlow::Spend | TxFlow::Transfer | TxFlow::Work => -mag,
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

    let preserve_rule_id = matches!(req.category, PatchField::Missing)
        && new_wire_flow.is_spend_like()
        && existing.category_by.as_deref() == Some("rule");

    // Category handling: non-spend flow clears category; changed category recorded as manual
    let (new_category, new_cat_by, new_rule_id): (Option<String>, Option<String>, Option<i64>) =
        if !new_wire_flow.is_spend_like() {
            (None, None, None)
        } else {
            match req.category {
                PatchField::Missing => (
                    existing.category.clone(),
                    existing.category_by.clone(),
                    None,
                ),
                PatchField::Null => (None, None, None),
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
                    (Some(cat), Some("manual".to_owned()), None)
                }
            }
        };

    let day_str = new_day.to_string();
    let amt_str = new_amount.to_wire();
    let now_str = format_utc_rfc3339(now_ms);

    if preserve_rule_id {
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
                 note = $9,
                 updated_at = ($10::text)::timestamptz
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
                &new_note,
                &now_str,
            ],
        )
        .await
        .map_err(map_pg_err)?;
    } else {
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
                 rule_id = $9,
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
                &new_rule_id,
                &new_note,
                &now_str,
            ],
        )
        .await
        .map_err(map_pg_err)?;
    }

    // Reconcile both old and new day neighborhoods; `id` already bumped version once above.
    reconcile_duplicates_in_tx(
        &tx,
        &existing.account,
        &[existing.booked_on, new_day],
        now_ms,
        Some(id),
    )
    .await?;

    let updated = load_tx_row(&tx, id)
        .await?
        .ok_or_else(|| InsightsError::Unavailable("updated row missing".to_owned()))?;
    let review_total = review_total_in_tx(&tx).await?;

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

    let mut client = db.pool.get().await.map_err(map_pool_err)?;
    let tx = client.transaction().await.map_err(map_pg_err)?;
    lock_ledger_state(&tx).await?;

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
        let (preview_resp, existing_rule, match_ids) =
            preview_rule_in_client(&tx, id, &req.category).await?;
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

        for mid in match_ids {
            let n = tx
                .execute(
                    "UPDATE ledger.transaction
                     SET version = version + 1,
                         category = $2,
                         category_by = 'rule',
                         rule_id = $3,
                         updated_at = ($4::text)::timestamptz
                     WHERE id = $1 AND category IS NULL AND status <> 'superseded'",
                    &[&mid, &req.category, &rule_id, &now_str],
                )
                .await
                .map_err(map_pg_err)?;
            rule_applied_to += n as i64;
        }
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

    let updated = load_tx_row(&tx, id)
        .await?
        .ok_or_else(|| InsightsError::Unavailable("updated row missing".to_owned()))?;
    let review_total = review_total_in_tx(&tx).await?;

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
    let mut client = db.pool.get().await.map_err(map_pool_err)?;
    let tx = client.transaction().await.map_err(map_pg_err)?;
    lock_ledger_state(&tx).await?;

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
            // Manual category moves to bank row as manual ONLY if user chose it (category_by = 'manual') and bank has none
            let move_cat = manual.category_by.as_deref() == Some("manual")
                && manual.category.is_some()
                && bank.category.is_none();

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

    let review_total = review_total_in_tx(&tx).await?;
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

    let mut client = db.pool.get().await.map_err(map_pool_err)?;
    let tx = client.transaction().await.map_err(map_pg_err)?;
    lock_ledger_state(&tx).await?;

    let today = load_today_clock(&tx, now_ms).await?;

    let known_merchant: Option<String> = tx
        .query_opt(
            "SELECT merchant
             FROM ledger.transaction
             WHERE status <> 'superseded'
               AND upper(regexp_replace(btrim(merchant), '\\s+', ' ', 'g')) = $1
             ORDER BY booked_on DESC, id DESC
             LIMIT 1",
            &[&key_norm],
        )
        .await
        .map_err(map_pg_err)?
        .map(|r| r.get(0));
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

    let (txs, decisions, has_two) = load_subscription_facts(&tx, today.local, month).await?;
    let subscriptions = compute_subscriptions_with_history(
        &txs,
        &decisions,
        month,
        explicit_decided,
        Some(has_two),
    );
    let review_total = review_total_in_tx(&tx).await?;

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
    let mut client = db.pool.get().await.map_err(map_pool_err)?;
    let tx = client.transaction().await.map_err(map_pg_err)?;
    lock_ledger_state(&tx).await?;

    let today = load_today_clock(&tx, now_ms).await?;

    let actual_sha_bytes = penatia_insights::digest::sha256_bytes(&csv_bytes);
    let actual_sha_hex = penatia_insights::digest::sha256_hex(&csv_bytes);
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

    // Insert ONLY new rows in ascending file order so duplicates never burn
    // identity sequence ids (§8.5 a15-success) and lowest-ID tie-breaking matches
    // `PendingLine(line)` in `build_import_plan` (Finding 2 / Fable 3).
    let mut touched_days = Vec::new();
    for row in &plan.rows {
        if !matches!(
            row.result,
            ImportItemResult::New | ImportItemResult::NewManualMatch
        ) {
            continue;
        }
        let day = row.day.expect("valid row has day");
        touched_days.push(day);
        let day_str = day.to_string();
        let amt_str = row.amount.expect("valid row has amount").to_wire();
        let desc = row.description.as_deref().unwrap_or("");
        let ref_s = row.reference.as_deref().unwrap_or("");
        let merch = row.merchant.as_deref().unwrap_or("");
        let fp = row.fingerprint.as_deref().unwrap_or("");
        let stored_flow = row.stored_flow.as_deref().unwrap_or("spend");
        // Finding 16: preserve rule provenance (`category_by = 'rule'`) for flow-only
        // rules as well as category rules.
        let cat_by: Option<&str> = row.rule_id.map(|_| "rule");

        tx.execute(
            "INSERT INTO ledger.transaction
                (account, booked_on, amount, ccy, description, reference, merchant,
                 category, category_by, rule_id, flow, origin, status, fingerprint,
                 batch_id, note, created_at, updated_at)
             VALUES ($1, ($2::text)::date, ($3::text)::numeric, 'SGD', $4, $5, $6,
                     $7, $8, $9, $10, 'csv', 'posted', $11,
                     $12, '', ($13::text)::timestamptz, ($13::text)::timestamptz)",
            &[
                &params.account,
                &day_str,
                &amt_str,
                &desc,
                &ref_s,
                &merch,
                &row.category,
                &cat_by,
                &row.rule_id,
                &stored_flow,
                &fp,
                &batch_id,
                &now_str,
            ],
        )
        .await
        .map_err(map_pg_err)?;
    }

    reconcile_duplicates_in_tx(&tx, &params.account, &touched_days, now_ms, None).await?;

    // Compute coverage for target month using bounded SQL (§2.3 & Fable 2).
    let cov_month = params
        .period
        .map(|(_, pt)| pt.month())
        .or_else(|| plan.preview.rows_to.map(Day::month));

    let coverage = if let Some(m) = cov_month {
        let batches = load_import_batches(&tx).await?;
        let lo = m.first_day().to_string();
        let hi = m.last_day().to_string();
        let rows = tx
            .query(
                "SELECT account, max(booked_on)::text
                 FROM ledger.transaction
                 WHERE status <> 'superseded'
                   AND origin = 'csv'
                   AND booked_on BETWEEN ($1::text)::date AND ($2::text)::date
                 GROUP BY account",
                &[&lo, &hi],
            )
            .await
            .map_err(map_pg_err)?;
        let mut month_csv = Vec::with_capacity(rows.len());
        for r in rows {
            let acct: String = r.get(0);
            let day = Day::parse(&r.get::<_, String>(1))
                .map_err(|_| InsightsError::Unavailable("invalid booked_on".to_owned()))?;
            month_csv.push(TxRow {
                id: 0,
                version: 1,
                account: acct,
                booked_on: day,
                amount: Money::ZERO,
                ccy: "SGD".to_owned(),
                description: String::new(),
                merchant: String::new(),
                category: None,
                category_by: None,
                rule_pattern: None,
                flow: "spend".to_owned(),
                origin: "csv".to_owned(),
                status: "posted".to_owned(),
                duplicate_of: None,
                note: String::new(),
            });
        }
        Some(compute_month_coverage(&batches, &month_csv, m))
    } else {
        None
    };

    let review_total = review_total_in_tx(&tx).await?;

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

pub(crate) async fn set_manual_balance(
    db: &InsightsDb,
    now_ms: i64,
    req: PostManualBalanceRequest,
    commit_gate: CommitGate,
) -> Result<WealthMutationResponse, InsightsError> {
    let amount = Money::parse_strict(req.amount.trim()).map_err(|msg| InsightsError::Invalid {
        field: Some("amount".to_owned()),
        message: msg.to_owned(),
    })?;
    if amount.is_negative() || amount.cents() > 9_999_999_900 {
        return Err(InsightsError::Invalid {
            field: Some("amount".to_owned()),
            message: "amount must be between 0 and 99,999,999.00".to_owned(),
        });
    }
    let day = Day::parse(req.day.trim()).map_err(|msg| InsightsError::Invalid {
        field: Some("day".to_owned()),
        message: msg.to_owned(),
    })?;

    let mut client = db.pool.get().await.map_err(map_pool_err)?;
    let tx = client.transaction().await.map_err(map_pg_err)?;
    let today = load_today_clock(&tx, now_ms).await?;

    // Application-layer holding & lifetime checks (§3.3 & Finding 15) before SQL setter.
    let h_row = tx
        .query_opt(
            "SELECT kind, opened_on::text, closed_on::text
             FROM wealth.holding
             WHERE id = $1",
            &[&req.holding_id],
        )
        .await
        .map_err(map_pg_err)?
        .ok_or_else(|| InsightsError::NotFound("holding not found".to_owned()))?;
    let kind: &str = h_row.get(0);
    if kind != "manual" {
        return Err(InsightsError::Invalid {
            field: Some("holding_id".to_owned()),
            message: "holding is not a manual balance holding".to_owned(),
        });
    }
    let opened_on = Day::parse(&h_row.get::<_, String>(1))
        .map_err(|_| InsightsError::Unavailable("invalid holding opened_on".to_owned()))?;
    let closed_on = match h_row.get::<_, Option<String>>(2) {
        Some(s) => Some(
            Day::parse(&s)
                .map_err(|_| InsightsError::Unavailable("invalid holding closed_on".to_owned()))?,
        ),
        None => None,
    };
    if closed_on.is_some_and(|c| today.local >= c || day >= c) {
        return Err(InsightsError::Invalid {
            field: Some("holding_id".to_owned()),
            message: "holding is closed".to_owned(),
        });
    }
    if day > today.local {
        return Err(InsightsError::Invalid {
            field: Some("day".to_owned()),
            message: "date cannot be in the future".to_owned(),
        });
    }
    if day < opened_on {
        return Err(InsightsError::Invalid {
            field: Some("day".to_owned()),
            message: "date is before holding opened_on".to_owned(),
        });
    }

    let day_str = day.to_string();
    let amt_str = amount.to_wire();
    let today_str = today.local.to_string();
    let recorded_at_str = format_utc_rfc3339(now_ms);

    tx.execute(
        "SELECT wealth.set_manual_balance($1, ($2::text)::date, ($3::text)::numeric, ($4::text)::date, ($5::text)::timestamptz)",
        &[&req.holding_id, &day_str, &amt_str, &today_str, &recorded_at_str],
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
    let dec = Decimal::parse_strict(req.price.trim()).map_err(|msg| InsightsError::Invalid {
        field: Some("price".to_owned()),
        message: msg.to_owned(),
    })?;
    if !dec.is_positive() || dec.scale > 8 {
        return Err(InsightsError::Invalid {
            field: Some("price".to_owned()),
            message: "price must be positive with at most 8 decimal places".to_owned(),
        });
    }
    let scale_factor = penatia_insights::money::pow10(u32::from(dec.scale)).map_err(|_| {
        InsightsError::Invalid {
            field: Some("price".to_owned()),
            message: "price scale out of range".to_owned(),
        }
    })?;
    if dec.mantissa > 99_999_999_i128 * scale_factor {
        return Err(InsightsError::Invalid {
            field: Some("price".to_owned()),
            message: "price must be at most 99,999,999".to_owned(),
        });
    }
    let day = Day::parse(req.day.trim()).map_err(|msg| InsightsError::Invalid {
        field: Some("day".to_owned()),
        message: msg.to_owned(),
    })?;

    let mut client = db.pool.get().await.map_err(map_pool_err)?;
    let tx = client.transaction().await.map_err(map_pg_err)?;
    let today = load_today_clock(&tx, now_ms).await?;

    // Application-layer holding, lifetime, and positive-position checks (§3.3 & Finding 15).
    let h_row = tx
        .query_opt(
            "SELECT kind, symbol, opened_on::text, closed_on::text
             FROM wealth.holding
             WHERE id = $1",
            &[&req.holding_id],
        )
        .await
        .map_err(map_pg_err)?
        .ok_or_else(|| InsightsError::NotFound("holding not found".to_owned()))?;
    let kind: &str = h_row.get(0);
    let symbol: Option<String> = h_row.get(1);
    if kind != "market" || symbol.as_deref().is_none_or(str::is_empty) {
        return Err(InsightsError::Invalid {
            field: Some("holding_id".to_owned()),
            message: "holding is not a market holding".to_owned(),
        });
    }
    let opened_on = Day::parse(&h_row.get::<_, String>(2))
        .map_err(|_| InsightsError::Unavailable("invalid holding opened_on".to_owned()))?;
    let closed_on = match h_row.get::<_, Option<String>>(3) {
        Some(s) => Some(
            Day::parse(&s)
                .map_err(|_| InsightsError::Unavailable("invalid holding closed_on".to_owned()))?,
        ),
        None => None,
    };
    if closed_on.is_some_and(|c| today.local >= c || day >= c) {
        return Err(InsightsError::Invalid {
            field: Some("holding_id".to_owned()),
            message: "holding is closed".to_owned(),
        });
    }
    if day > today.local {
        return Err(InsightsError::Invalid {
            field: Some("day".to_owned()),
            message: "date cannot be in the future".to_owned(),
        });
    }
    if day < opened_on {
        return Err(InsightsError::Invalid {
            field: Some("day".to_owned()),
            message: "date is before holding opened_on".to_owned(),
        });
    }

    let day_str = day.to_string();
    let today_str = today.local.to_string();
    for check_day_str in [&today_str, &day_str] {
        let pos_row = tx
            .query_opt(
                "SELECT quantity::text
                 FROM wealth.position
                 WHERE holding_id = $1 AND as_of <= ($2::text)::date
                 ORDER BY as_of DESC
                 LIMIT 1",
                &[&req.holding_id, check_day_str],
            )
            .await
            .map_err(map_pg_err)?;
        let positive = match pos_row {
            Some(r) => {
                let q = Decimal::parse_sql(r.get::<_, String>(0).trim()).map_err(|_| {
                    InsightsError::Unavailable("invalid position quantity".to_owned())
                })?;
                q.is_positive()
            }
            None => false,
        };
        if !positive {
            return Err(InsightsError::Invalid {
                field: Some("holding_id".to_owned()),
                message: "holding has no positive position on that date".to_owned(),
            });
        }
    }

    let price_str = req.price.trim().to_owned();
    let recorded_at_str = format_utc_rfc3339(now_ms);

    tx.execute(
        "SELECT wealth.set_manual_price($1, ($2::text)::date, ($3::text)::numeric, ($4::text)::date, ($5::text)::timestamptz)",
        &[&req.holding_id, &day_str, &price_str, &today_str, &recorded_at_str],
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
    let wf = load_wealth_facts_bounded(tx, today.local, today.local, now_ms, false).await?;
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

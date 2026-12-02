//! Admin — factures, transactions, coupons, modèles d'e-mails, crédit client. (agent billing)
//! Routeur monté sous `/admin`.
use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::http::header;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{Postgres, QueryBuilder};

use super::dashboard::{page_of, pager, Fm, PER_PAGE};
use crate::auth::AdminUser;
use crate::billing::{self, calc, Coupon, NewItem};
use crate::error::{AppError, AppResult};
use crate::mail;
use crate::models::{Invoice, InvoiceItem, User};
use crate::state::AppState;
use crate::theme;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/invoices", get(invoices_list))
        .route("/invoices/new", get(invoice_new_form).post(invoice_create))
        .route("/invoices/{id}", get(invoice_show))
        .route("/invoices/{id}/items", post(invoice_items_save))
        .route("/invoices/{id}/meta", post(invoice_meta_save))
        .route("/invoices/{id}/mark-paid", post(invoice_mark_paid))
        .route("/invoices/{id}/cancel", post(invoice_cancel))
        .route("/invoices/{id}/refund", post(invoice_refund))
        .route("/invoices/{id}/resend", post(invoice_resend))
        .route("/transactions", get(transactions_list))
        .route("/coupons", get(coupons_list).post(coupon_create))
        .route("/coupons/new", get(coupon_new_form))
        .route("/coupons/{id}", get(coupon_edit_form).post(coupon_update))
        .route("/coupons/{id}/delete", post(coupon_delete))
        .route("/email-templates", get(templates_list))
        .route("/email-templates/{key}", get(template_edit).post(template_save))
        .route("/email-templates/{key}/preview", get(template_preview_saved).post(template_preview))
        .route("/email-templates/{key}/test", post(template_test))
        .route("/billing/users/{id}/credit", post(user_credit))
}

fn to(url: &str) -> Response {
    Redirect::to(url).into_response()
}

fn parse_date(s: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d").ok()
}

const KINDS: &[(&str, &str)] = &[
    ("service", "Service"),
    ("renewal", "Renouvellement"),
    ("setup", "Installation"),
    ("discount", "Remise"),
    ("credit", "Ajout de crédit"),
    ("other", "Autre"),
];

fn kinds_json() -> Value {
    json!(KINDS.iter().map(|(k, l)| json!({"value": k, "label": l})).collect::<Vec<_>>())
}

// =============================================================================================
// Factures
// =============================================================================================

fn push_invoice_filters<'a>(qb: &mut QueryBuilder<'a, Postgres>, q: &'a HashMap<String, String>) {
    qb.push(" WHERE 1=1");
    if let Some(s) = q.get("status").filter(|s| !s.is_empty()) {
        if s == "overdue" {
            qb.push(" AND i.status='unpaid' AND i.due_date < CURRENT_DATE");
        } else {
            qb.push(" AND i.status = ").push_bind(s.as_str());
        }
    }
    if let Some(uid) = q.get("user_id").and_then(|s| s.parse::<i64>().ok()) {
        qb.push(" AND i.user_id = ").push_bind(uid);
    }
    if let Some(term) = q.get("q").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        let like = format!("%{}%", term.to_lowercase());
        qb.push(" AND (lower(i.number) LIKE ").push_bind(like.clone());
        qb.push(" OR lower(u.email) LIKE ").push_bind(like.clone());
        qb.push(" OR lower(u.first_name || ' ' || u.last_name) LIKE ").push_bind(like.clone());
        qb.push(" OR lower(u.company) LIKE ").push_bind(like);
        if let Ok(id) = term.trim_start_matches('#').parse::<i64>() {
            qb.push(" OR i.id = ").push_bind(id).push(" OR u.id = ").push_bind(id);
        }
        qb.push(")");
    }
    if let Some(d) = q.get("from").and_then(|s| parse_date(s)) {
        qb.push(" AND i.created_at::date >= ").push_bind(d);
    }
    if let Some(d) = q.get("to").and_then(|s| parse_date(s)) {
        qb.push(" AND i.created_at::date <= ").push_bind(d);
    }
}

async fn invoices_list(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Query(q): Query<HashMap<String, String>>) -> AppResult<Response> {
    let page = page_of(&q);

    let mut qb = QueryBuilder::<Postgres>::new(
        "SELECT COUNT(*), COALESCE(SUM(i.total),0), COALESCE(SUM(i.total) FILTER (WHERE i.status='unpaid'),0), \
         COALESCE(SUM(i.total) FILTER (WHERE i.status='paid'),0) FROM invoices i JOIN users u ON u.id=i.user_id",
    );
    push_invoice_filters(&mut qb, &q);
    let (count, sum_all, sum_unpaid, sum_paid): (i64, Decimal, Decimal, Decimal) = qb.build_query_as().fetch_one(&state.db).await?;

    let mut qb = QueryBuilder::<Postgres>::new(
        "SELECT i.id, i.number, i.status, i.total, i.due_date, i.created_at, i.paid_at, i.user_id, u.email, \
         trim(u.first_name || ' ' || u.last_name) AS name, u.company, (i.status='unpaid' AND i.due_date < CURRENT_DATE) AS overdue \
         FROM invoices i JOIN users u ON u.id=i.user_id",
    );
    push_invoice_filters(&mut qb, &q);
    qb.push(" ORDER BY i.id DESC LIMIT ").push_bind(PER_PAGE).push(" OFFSET ").push_bind((page - 1) * PER_PAGE);
    #[allow(clippy::type_complexity)]
    let rows: Vec<(i64, String, String, Decimal, NaiveDate, chrono::DateTime<chrono::Utc>, Option<chrono::DateTime<chrono::Utc>>, i64, String, String, String, bool)> =
        qb.build_query_as().fetch_all(&state.db).await?;
    let invoices: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({"id": r.0, "number": r.1, "status": r.2, "total": r.3, "due_date": r.4, "created_at": r.5, "paid_at": r.6,
                   "user_id": r.7, "email": r.8, "name": r.9, "company": r.10, "overdue": r.11})
        })
        .collect();

    let mut c = tera::Context::new();
    c.insert("invoices", &invoices);
    c.insert("q", &q);
    c.insert("stats", &json!({"count": count, "sum_all": sum_all, "sum_unpaid": sum_unpaid, "sum_paid": sum_paid}));
    c.insert("pager", &pager("/admin/invoices", &q, page, count));
    theme::render(&state, &ctx, "admin/invoices.html", c).await
}

async fn invoice_new_form(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Query(q): Query<HashMap<String, String>>) -> AppResult<Response> {
    let client = match q.get("user_id").and_then(|s| s.parse::<i64>().ok()) {
        Some(id) => sqlx::query_as::<_, User>("SELECT * FROM users WHERE id=$1").bind(id).fetch_optional(&state.db).await?,
        None => None,
    };
    let services: Vec<(i64, String, String)> = match &client {
        Some(u) => sqlx::query_as("SELECT id, label, hostname FROM services WHERE user_id=$1 AND status NOT IN ('terminated','cancelled') ORDER BY id")
            .bind(u.id)
            .fetch_all(&state.db)
            .await?,
        None => vec![],
    };
    let mut c = tera::Context::new();
    c.insert("client", &client);
    c.insert("services", &services.iter().map(|s| json!({"id": s.0, "label": s.1, "hostname": s.2})).collect::<Vec<_>>());
    c.insert("kinds", &kinds_json());
    c.insert("tax_rate", &billing::tax_rate(&state).await);
    c.insert("today", &billing::today().to_string());
    theme::render(&state, &ctx, "admin/invoices_new.html", c).await
}

/// Lit les lignes répétées (item_id, kind, description, amount, service_id, period_start, period_end).
fn read_items(f: &Fm) -> Result<Vec<(Option<i64>, NewItem)>, String> {
    let ids = f.all("item_id");
    let kinds = f.all("kind");
    let descs = f.all("description");
    let amounts = f.all("amount");
    let services = f.all("service_id");
    let pstarts = f.all("period_start");
    let pends = f.all("period_end");
    let mut out = vec![];
    for (i, desc) in descs.iter().enumerate() {
        let desc = desc.trim();
        let amount_s = amounts.get(i).map(|s| s.trim()).unwrap_or("");
        if desc.is_empty() && amount_s.is_empty() {
            continue; // ligne vide (ou supprimée)
        }
        if desc.is_empty() {
            return Err(format!("Ligne {} : description obligatoire.", i + 1));
        }
        let amount = calc::parse_amount(amount_s).ok_or_else(|| format!("Ligne {} : montant invalide.", i + 1))?;
        let kind = kinds.get(i).map(|s| s.as_str()).filter(|k| KINDS.iter().any(|(x, _)| x == k)).unwrap_or("other");
        out.push((
            ids.get(i).and_then(|s| s.parse().ok()),
            NewItem {
                service_id: services.get(i).and_then(|s| s.parse().ok()),
                kind: kind.into(),
                description: desc.chars().take(500).collect(),
                amount,
                period_start: pstarts.get(i).and_then(|s| parse_date(s)),
                period_end: pends.get(i).and_then(|s| parse_date(s)),
            },
        ));
    }
    Ok(out)
}

async fn invoice_create(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Form(f): Form<Vec<(String, String)>>) -> AppResult<Response> {
    let f = Fm(f);
    let user_ref = f.s("user");
    let user = if let Ok(id) = user_ref.trim_start_matches('#').parse::<i64>() {
        sqlx::query_as::<_, User>("SELECT * FROM users WHERE id=$1").bind(id).fetch_optional(&state.db).await?
    } else {
        sqlx::query_as::<_, User>("SELECT * FROM users WHERE lower(email)=lower($1)").bind(&user_ref).fetch_optional(&state.db).await?
    };
    let Some(user) = user else {
        ctx.flash(&state, "error", "Client introuvable (indiquez son e-mail ou son numéro).").await;
        return Ok(to("/admin/invoices/new"));
    };
    let back = format!("/admin/invoices/new?user_id={}", user.id);
    let items = match read_items(&f) {
        Ok(i) if !i.is_empty() => i,
        Ok(_) => {
            ctx.flash(&state, "error", "Ajoutez au moins une ligne.").await;
            return Ok(to(&back));
        }
        Err(e) => {
            ctx.flash(&state, "error", e).await;
            return Ok(to(&back));
        }
    };
    // Les services référencés doivent appartenir au client.
    for (_, it) in &items {
        if let Some(sid) = it.service_id {
            let ok: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM services WHERE id=$1 AND user_id=$2)")
                .bind(sid)
                .bind(user.id)
                .fetch_one(&state.db)
                .await?;
            if !ok {
                ctx.flash(&state, "error", format!("Le service #{sid} n'appartient pas à ce client.")).await;
                return Ok(to(&back));
            }
        }
    }
    let due = parse_date(&f.s("due_date")).unwrap_or_else(billing::today);
    let rate = f.get("tax_rate").and_then(calc::parse_amount).unwrap_or(billing::tax_rate(&state).await).clamp(Decimal::ZERO, Decimal::ONE_HUNDRED);
    let draft = f.b("draft");
    let items: Vec<NewItem> = items.into_iter().map(|(_, i)| i).collect();
    let mut tx = state.db.begin().await?;
    let id = billing::create_invoice(&mut tx, &state, user.id, &items, due, &f.raw("notes"), rate).await?;
    if draft {
        sqlx::query("UPDATE invoices SET status='draft' WHERE id=$1").bind(id).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    ctx.log(&state, "admin.invoice.create", json!({"invoice_id": id, "user_id": user.id})).await;
    if !draft && f.b("send_email") {
        billing::send_invoice_email(&state, id, "invoice_created", json!({})).await;
    }
    ctx.flash(&state, "success", if draft { "Brouillon de facture créé." } else { "Facture créée." }).await;
    Ok(to(&format!("/admin/invoices/{id}")))
}

async fn load_invoice(state: &AppState, id: i64) -> AppResult<Invoice> {
    sqlx::query_as::<_, Invoice>("SELECT * FROM invoices WHERE id=$1").bind(id).fetch_optional(&state.db).await?.ok_or(AppError::NotFound)
}

async fn invoice_show(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    let inv = load_invoice(&state, id).await?;
    let client = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id=$1").bind(inv.user_id).fetch_one(&state.db).await?;
    let items = sqlx::query_as::<_, InvoiceItem>("SELECT * FROM invoice_items WHERE invoice_id=$1 ORDER BY id").bind(id).fetch_all(&state.db).await?;
    let txs: Vec<(i64, String, String, Decimal, String, chrono::DateTime<chrono::Utc>)> = sqlx::query_as(
        "SELECT id, gateway, external_id, amount, status, created_at FROM transactions WHERE invoice_id=$1 ORDER BY id",
    )
    .bind(id)
    .fetch_all(&state.db)
    .await?;
    let txs: Vec<Value> = txs
        .into_iter()
        .map(|t| json!({"id": t.0, "gateway": crate::client::billing::gateway_label(&t.1), "reference": t.2, "amount": t.3, "status": t.4, "date": t.5}))
        .collect();
    let services: Vec<(i64, String, String, String)> =
        sqlx::query_as("SELECT id, label, hostname, status FROM services WHERE user_id=$1 ORDER BY id").bind(inv.user_id).fetch_all(&state.db).await?;
    let reminders: Vec<(String, chrono::DateTime<chrono::Utc>)> =
        sqlx::query_as("SELECT kind, sent_at FROM invoice_reminders WHERE invoice_id=$1 ORDER BY sent_at").bind(id).fetch_all(&state.db).await?;
    let mut conn = state.db.acquire().await?;
    let paid = billing::invoice_paid_amount(&mut conn, id).await?;
    drop(conn);
    let balance = calc::round2((inv.total - paid).max(Decimal::ZERO));
    let mut c = tera::Context::new();
    c.insert("invoice", &inv);
    c.insert("client", &client);
    c.insert("items", &items);
    c.insert("transactions", &txs);
    c.insert("balance", &balance);
    c.insert("paid", &paid);
    c.insert("payable", &(inv.status == "unpaid" && balance > Decimal::ZERO));
    c.insert("refundable", &(paid > Decimal::ZERO && matches!(inv.status.as_str(), "paid" | "unpaid")));
    c.insert("editable", &matches!(inv.status.as_str(), "unpaid" | "draft"));
    c.insert("show_credit_applied", &(inv.credit_applied > Decimal::ZERO));
    c.insert("services", &services.iter().map(|s| json!({"id": s.0, "label": s.1, "hostname": s.2, "status": s.3})).collect::<Vec<_>>());
    c.insert("reminders", &reminders.iter().map(|r| json!({"kind": r.0, "sent_at": r.1})).collect::<Vec<_>>());
    c.insert("kinds", &kinds_json());
    theme::render(&state, &ctx, "admin/invoices_show.html", c).await
}

async fn invoice_items_save(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>, Form(f): Form<Vec<(String, String)>>) -> AppResult<Response> {
    let f = Fm(f);
    let back = format!("/admin/invoices/{id}");
    let inv = load_invoice(&state, id).await?;
    if !matches!(inv.status.as_str(), "unpaid" | "draft") {
        ctx.flash(&state, "error", "Seules les factures impayées ou en brouillon sont modifiables.").await;
        return Ok(to(&back));
    }
    let items = match read_items(&f) {
        Ok(i) => i,
        Err(e) => {
            ctx.flash(&state, "error", e).await;
            return Ok(to(&back));
        }
    };
    let mut tx = state.db.begin().await?;
    sqlx::query("SELECT id FROM invoices WHERE id=$1 FOR UPDATE").bind(id).execute(&mut *tx).await?;
    let keep: Vec<i64> = items.iter().filter_map(|(i, _)| *i).collect();
    sqlx::query("DELETE FROM invoice_items WHERE invoice_id=$1 AND NOT (id = ANY($2))").bind(id).bind(&keep).execute(&mut *tx).await?;
    for (item_id, it) in &items {
        if let Some(sid) = it.service_id {
            let ok: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM services WHERE id=$1 AND user_id=$2)")
                .bind(sid)
                .bind(inv.user_id)
                .fetch_one(&mut *tx)
                .await?;
            if !ok {
                ctx.flash(&state, "error", format!("Le service #{sid} n'appartient pas à ce client.")).await;
                return Ok(to(&back));
            }
        }
        match item_id {
            Some(iid) => {
                sqlx::query(
                    "UPDATE invoice_items SET kind=$3, description=$4, amount=$5, service_id=$6, period_start=$7, period_end=$8 WHERE id=$1 AND invoice_id=$2",
                )
                .bind(iid)
                .bind(id)
                .bind(&it.kind)
                .bind(&it.description)
                .bind(it.amount)
                .bind(it.service_id)
                .bind(it.period_start)
                .bind(it.period_end)
                .execute(&mut *tx)
                .await?;
            }
            None => {
                sqlx::query(
                    "INSERT INTO invoice_items (invoice_id, service_id, kind, description, amount, period_start, period_end) VALUES ($1,$2,$3,$4,$5,$6,$7)",
                )
                .bind(id)
                .bind(it.service_id)
                .bind(&it.kind)
                .bind(&it.description)
                .bind(it.amount)
                .bind(it.period_start)
                .bind(it.period_end)
                .execute(&mut *tx)
                .await?;
            }
        }
    }
    billing::recalc_invoice(&mut tx, id).await?;
    tx.commit().await?;
    ctx.log(&state, "admin.invoice.items", json!({"invoice_id": id})).await;
    ctx.flash(&state, "success", "Lignes enregistrées, totaux recalculés.").await;
    Ok(to(&back))
}

async fn invoice_meta_save(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>, Form(f): Form<Vec<(String, String)>>) -> AppResult<Response> {
    let f = Fm(f);
    let back = format!("/admin/invoices/{id}");
    let inv = load_invoice(&state, id).await?;
    let Some(due) = parse_date(&f.s("due_date")) else {
        ctx.flash(&state, "error", "Date d'échéance invalide.").await;
        return Ok(to(&back));
    };
    let mut tx = state.db.begin().await?;
    sqlx::query("UPDATE invoices SET due_date=$2, notes=$3 WHERE id=$1").bind(id).bind(due).bind(f.raw("notes")).execute(&mut *tx).await?;
    let mut publish = false;
    if matches!(inv.status.as_str(), "unpaid" | "draft") {
        if let Some(rate) = f.get("tax_rate").and_then(calc::parse_amount) {
            sqlx::query("UPDATE invoices SET tax_rate=$2 WHERE id=$1").bind(id).bind(rate.clamp(Decimal::ZERO, Decimal::ONE_HUNDRED)).execute(&mut *tx).await?;
            billing::recalc_invoice(&mut tx, id).await?;
        }
        if inv.status == "draft" && f.b("publish") {
            sqlx::query("UPDATE invoices SET status='unpaid' WHERE id=$1").bind(id).execute(&mut *tx).await?;
            publish = true;
        }
    }
    tx.commit().await?;
    if publish {
        billing::send_invoice_email(&state, id, "invoice_created", json!({})).await;
    }
    ctx.log(&state, "admin.invoice.update", json!({"invoice_id": id})).await;
    ctx.flash(&state, "success", if publish { "Facture publiée et envoyée au client." } else { "Facture mise à jour." }).await;
    Ok(to(&back))
}

async fn invoice_mark_paid(State(state): State<AppState>, AdminUser(admin, ctx): AdminUser, Path(id): Path<i64>, Form(f): Form<Vec<(String, String)>>) -> AppResult<Response> {
    let f = Fm(f);
    let back = format!("/admin/invoices/{id}");
    let inv = load_invoice(&state, id).await?;
    if !matches!(inv.status.as_str(), "unpaid" | "draft") {
        ctx.flash(&state, "error", "Cette facture n'est pas en attente de paiement.").await;
        return Ok(to(&back));
    }
    if inv.status == "draft" {
        sqlx::query("UPDATE invoices SET status='unpaid' WHERE id=$1").bind(id).execute(&state.db).await?;
    }
    let gateway = match f.s("gateway").as_str() {
        g @ ("manual" | "bank" | "stripe" | "paypal") => g.to_string(),
        _ => "manual".into(),
    };
    let reference = f.s("reference");
    let balance = billing::invoice_balance(&state, &inv).await;
    let amount = f.get("amount").and_then(calc::parse_amount).unwrap_or(balance);
    if amount < Decimal::ZERO {
        ctx.flash(&state, "error", "Montant invalide.").await;
        return Ok(to(&back));
    }
    if !reference.is_empty() {
        let dup: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM transactions WHERE gateway=$1 AND external_id=$2)")
            .bind(&gateway)
            .bind(&reference)
            .fetch_one(&state.db)
            .await?;
        if dup {
            ctx.flash(&state, "error", "Une transaction avec cette référence existe déjà pour cette passerelle.").await;
            return Ok(to(&back));
        }
    }
    let raw = json!({"admin_id": admin.id, "admin": admin.email, "note": f.s("note")});
    match billing::mark_invoice_paid_strict(&state, id, &gateway, &reference, amount, raw).await {
        Ok(()) => {
            ctx.log(&state, "admin.invoice.mark_paid", json!({"invoice_id": id, "amount": amount, "gateway": gateway})).await;
            let now = load_invoice(&state, id).await?;
            if now.status == "paid" {
                ctx.flash(&state, "success", "Paiement enregistré : facture soldée, services activés / prolongés.").await;
            } else {
                ctx.flash(&state, "info", "Paiement partiel enregistré.").await;
            }
        }
        Err(e) => ctx.flash(&state, "error", format!("Erreur : {e}")).await,
    }
    Ok(to(&back))
}

async fn invoice_cancel(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    let back = format!("/admin/invoices/{id}");
    let mut tx = state.db.begin().await?;
    let st: Option<String> = sqlx::query_scalar("SELECT status FROM invoices WHERE id=$1 FOR UPDATE").bind(id).fetch_optional(&mut *tx).await?;
    let paid = billing::invoice_paid_amount(&mut tx, id).await?;
    if !matches!(st.as_deref(), Some("unpaid" | "draft")) {
        ctx.flash(&state, "error", "Seules les factures impayées ou en brouillon peuvent être annulées.").await;
    } else if paid > Decimal::ZERO {
        // Sinon l'acompte reçu disparaîtrait : il faut d'abord le rembourser (éventuellement en crédit).
        ctx.flash(&state, "error", "Cette facture a reçu un paiement partiel : remboursez-le (vers la passerelle ou en crédit) avant de l'annuler.").await;
    } else {
        sqlx::query("UPDATE invoices SET status='cancelled' WHERE id=$1").bind(id).execute(&mut *tx).await?;
        // Le cron ne refacture jamais une période déjà facturée (même annulée) : annuler la facture
        // de la période en cours vaut renonciation, l'échéance passe donc à la fin de cette période.
        let waived = sqlx::query(
            "UPDATE services s SET next_due = ii.period_end, updated_at = now() FROM invoice_items ii \
             WHERE ii.invoice_id=$1 AND ii.kind IN ('renewal','service') AND ii.service_id = s.id \
               AND ii.period_start IS NOT NULL AND ii.period_end IS NOT NULL AND s.next_due = ii.period_start \
               AND s.status IN ('active','suspended')",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        ctx.log(&state, "admin.invoice.cancel", json!({"invoice_id": id, "waived_services": waived})).await;
        ctx.flash(
            &state,
            "success",
            if waived > 0 {
                "Facture annulée. La période n'est pas refacturée : l'échéance du service passe à la fin de la période offerte."
            } else {
                "Facture annulée."
            },
        )
        .await;
    }
    Ok(to(&back))
}

async fn invoice_refund(State(state): State<AppState>, AdminUser(admin, ctx): AdminUser, Path(id): Path<i64>, Form(f): Form<Vec<(String, String)>>) -> AppResult<Response> {
    let f = Fm(f);
    let back = format!("/admin/invoices/{id}");
    let to_credit = f.b("to_credit");
    let reason = f.s("reason");
    let res: anyhow::Result<bool> = async {
        let mut tx = state.db.begin().await?;
        let inv = sqlx::query_as::<_, Invoice>("SELECT * FROM invoices WHERE id=$1 FOR UPDATE").bind(id).fetch_one(&mut *tx).await?;
        if !matches!(inv.status.as_str(), "paid" | "unpaid") {
            anyhow::bail!("Cette facture ne peut pas être remboursée.");
        }
        let paid = billing::invoice_paid_amount(&mut tx, id).await?;
        let amount = f.get("amount").and_then(calc::parse_amount).unwrap_or(paid);
        if amount <= Decimal::ZERO || amount > paid {
            anyhow::bail!("Montant de remboursement invalide (maximum {}).", calc::fmt_money(paid, "€"));
        }
        // Facture d'ajout de fonds : le crédit accordé doit être repris (sinon le client garde le
        // crédit ET récupère l'argent). Un remboursement « en crédit » n'a ici aucun sens.
        let credited: Option<Decimal> = if inv.status == "paid" {
            sqlx::query_scalar("SELECT SUM(amount) FROM invoice_items WHERE invoice_id=$1 AND kind='credit' AND amount > 0")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?
        } else {
            None
        };
        if let Some(credited) = credited.filter(|c| *c > Decimal::ZERO) {
            if to_credit {
                anyhow::bail!("Une facture d'ajout de crédit ne peut pas être remboursée en crédit.");
            }
            billing::adjust_credit(
                &mut tx,
                inv.user_id,
                -amount.min(credited),
                &format!("Reprise du crédit (remboursement de la facture {})", inv.number),
                Some(id),
                Some(admin.id),
            )
            .await
            .map_err(|_| anyhow::anyhow!("Le solde de crédit du client est insuffisant pour reprendre ce montant."))?;
        }
        let gateway = if to_credit { "credit" } else { "manual" };
        sqlx::query(
            "INSERT INTO transactions (user_id, invoice_id, gateway, external_id, amount, currency, status, raw) VALUES ($1,$2,$3,'',$4,$5,'refunded',$6)",
        )
        .bind(inv.user_id)
        .bind(id)
        .bind(gateway)
        .bind(-amount)
        .bind(&inv.currency)
        .bind(json!({"admin_id": admin.id, "reason": reason, "to_credit": to_credit}))
        .execute(&mut *tx)
        .await?;
        if to_credit {
            let label = if reason.is_empty() { format!("Remboursement de la facture {}", inv.number) } else { format!("Remboursement de la facture {} : {reason}", inv.number) };
            billing::adjust_credit(&mut tx, inv.user_id, amount, &label, Some(id), Some(admin.id)).await?;
        }
        // Une facture encore impayée dont on rembourse l'acompte reste « impayée » (elle peut
        // ensuite être annulée ou réglée) ; seule une facture payée passe à « remboursée ».
        let full = amount >= paid && inv.status == "paid";
        if full {
            sqlx::query("UPDATE invoices SET status='refunded', notes = trim(notes || E'\\n' || $2) WHERE id=$1")
                .bind(id)
                .bind(format!("Remboursée le {}{}", billing::today().format("%d/%m/%Y"), if reason.is_empty() { String::new() } else { format!(" : {reason}") }))
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(full)
    }
    .await;
    match res {
        Ok(full) => {
            ctx.log(&state, "admin.invoice.refund", json!({"invoice_id": id, "to_credit": to_credit})).await;
            ctx.flash(
                &state,
                "success",
                format!(
                    "{}{}",
                    if full { "Facture remboursée." } else { "Remboursement partiel enregistré." },
                    if to_credit { " Le montant a été ajouté au crédit du client." } else { " Pensez à effectuer le remboursement auprès de la passerelle." }
                ),
            )
            .await;
        }
        Err(e) => ctx.flash(&state, "error", e.to_string()).await,
    }
    Ok(to(&back))
}

async fn invoice_resend(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>, Form(f): Form<Vec<(String, String)>>) -> AppResult<Response> {
    let f = Fm(f);
    let inv = load_invoice(&state, id).await?;
    let key = match f.s("template").as_str() {
        k @ ("invoice_created" | "invoice_reminder" | "invoice_overdue" | "invoice_paid") => k.to_string(),
        _ => if inv.status == "paid" { "invoice_paid".into() } else { "invoice_created".into() },
    };
    let days = (inv.due_date - billing::today()).num_days();
    let (user, mut vars) = billing::invoice_vars(&state, id).await?;
    vars["days"] = json!(days.max(0));
    vars["days_late"] = json!((-days).max(0));
    match mail::send_template_now(&state, &user.email, &key, vars).await {
        Ok(()) => ctx.flash(&state, "success", format!("E-mail « {key} » envoyé à {}.", user.email)).await,
        Err(e) => ctx.flash(&state, "error", format!("Échec de l'envoi : {e}")).await,
    }
    Ok(to(&format!("/admin/invoices/{id}")))
}

// =============================================================================================
// Transactions
// =============================================================================================

async fn transactions_list(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Query(q): Query<HashMap<String, String>>) -> AppResult<Response> {
    let page = page_of(&q);
    let filters = |qb: &mut QueryBuilder<'_, Postgres>| {
        qb.push(" WHERE 1=1");
        if let Some(g) = q.get("gateway").filter(|s| !s.is_empty()) {
            qb.push(" AND t.gateway = ").push_bind(g.clone());
        }
        if let Some(s) = q.get("status").filter(|s| !s.is_empty()) {
            qb.push(" AND t.status = ").push_bind(s.clone());
        }
        if let Some(term) = q.get("q").map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()) {
            let like = format!("%{term}%");
            qb.push(" AND (lower(u.email) LIKE ").push_bind(like.clone());
            qb.push(" OR lower(t.external_id) LIKE ").push_bind(like.clone());
            qb.push(" OR lower(COALESCE(i.number,'')) LIKE ").push_bind(like).push(")");
        }
        if let Some(d) = q.get("from").and_then(|s| parse_date(s)) {
            qb.push(" AND t.created_at::date >= ").push_bind(d);
        }
        if let Some(d) = q.get("to").and_then(|s| parse_date(s)) {
            qb.push(" AND t.created_at::date <= ").push_bind(d);
        }
    };
    let from = " FROM transactions t JOIN users u ON u.id=t.user_id LEFT JOIN invoices i ON i.id=t.invoice_id";
    let mut qb = QueryBuilder::<Postgres>::new(format!(
        "SELECT COUNT(*), COALESCE(SUM(t.amount) FILTER (WHERE t.status IN ('completed','refunded') AND t.gateway <> 'credit'),0){from}"
    ));
    filters(&mut qb);
    let (count, sum): (i64, Decimal) = qb.build_query_as().fetch_one(&state.db).await?;
    let mut qb = QueryBuilder::<Postgres>::new(format!(
        "SELECT t.id, t.gateway, t.external_id, t.amount, t.status, t.created_at, t.invoice_id, i.number, t.user_id, u.email{from}"
    ));
    filters(&mut qb);
    qb.push(" ORDER BY t.id DESC LIMIT ").push_bind(PER_PAGE).push(" OFFSET ").push_bind((page - 1) * PER_PAGE);
    #[allow(clippy::type_complexity)]
    let rows: Vec<(i64, String, String, Decimal, String, chrono::DateTime<chrono::Utc>, Option<i64>, Option<String>, i64, String)> =
        qb.build_query_as().fetch_all(&state.db).await?;
    let txs: Vec<Value> = rows
        .into_iter()
        .map(|r| json!({"id": r.0, "gateway": r.1, "gateway_label": crate::client::billing::gateway_label(&r.1), "reference": r.2, "amount": r.3,
                        "status": r.4, "date": r.5, "invoice_id": r.6, "number": r.7, "user_id": r.8, "email": r.9}))
        .collect();
    let mut c = tera::Context::new();
    c.insert("transactions", &txs);
    c.insert("q", &q);
    c.insert("count", &count);
    c.insert("sum", &sum);
    c.insert("pager", &pager("/admin/transactions", &q, page, count));
    theme::render(&state, &ctx, "admin/transactions.html", c).await
}

// =============================================================================================
// Coupons
// =============================================================================================

async fn coupons_list(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser) -> AppResult<Response> {
    let coupons = sqlx::query_as::<_, Coupon>("SELECT * FROM coupons ORDER BY active DESC, id DESC").fetch_all(&state.db).await?;
    let now = chrono::Utc::now();
    let list: Vec<Value> = coupons
        .iter()
        .map(|c| {
            let mut v = serde_json::to_value(c).unwrap_or_default();
            v["usable"] = json!(c.check_usable(now).is_ok());
            v["expired"] = json!(c.expires_at.map(|e| e <= now).unwrap_or(false));
            v["products_count"] = json!(c.product_list().len());
            v
        })
        .collect();
    let mut c = tera::Context::new();
    c.insert("coupons", &list);
    theme::render(&state, &ctx, "admin/coupons.html", c).await
}

async fn coupon_form(state: &AppState, ctx: &crate::auth::Ctx, coupon: Option<Coupon>) -> AppResult<Response> {
    let products: Vec<(i64, String)> = sqlx::query_as("SELECT id, name FROM products ORDER BY sort, name").fetch_all(&state.db).await?;
    let mut c = tera::Context::new();
    let selected = coupon.as_ref().map(|c| c.product_list()).unwrap_or_default();
    c.insert("products", &products.iter().map(|p| json!({"id": p.0, "name": p.1, "selected": selected.contains(&p.0)})).collect::<Vec<_>>());
    c.insert("expires", &coupon.as_ref().and_then(|c| c.expires_at).map(|e| e.with_timezone(&chrono::Local).format("%Y-%m-%dT%H:%M").to_string()));
    c.insert("coupon", &coupon);
    theme::render(state, ctx, "admin/coupons_form.html", c).await
}

async fn coupon_new_form(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser) -> AppResult<Response> {
    coupon_form(&state, &ctx, None).await
}

async fn coupon_edit_form(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    let c = sqlx::query_as::<_, Coupon>("SELECT * FROM coupons WHERE id=$1").bind(id).fetch_optional(&state.db).await?.ok_or(AppError::NotFound)?;
    coupon_form(&state, &ctx, Some(c)).await
}

struct CouponInput {
    code: String,
    kind: String,
    value: Decimal,
    recurring: bool,
    max_uses: Option<i32>,
    product_ids: Value,
    expires_at: Option<chrono::DateTime<chrono::Utc>>,
    active: bool,
}

fn read_coupon(f: &Fm) -> Result<CouponInput, String> {
    let code = f.s("code").to_uppercase();
    if code.is_empty() || code.len() > 64 || !code.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err("Code invalide (lettres, chiffres, - et _ uniquement, 64 caractères maximum).".into());
    }
    let kind = if f.s("kind") == "fixed" { "fixed" } else { "percent" };
    let value = calc::parse_amount(&f.s("value")).filter(|v| *v > Decimal::ZERO).ok_or("Valeur de remise invalide.")?;
    if kind == "percent" && value > Decimal::ONE_HUNDRED {
        return Err("Un pourcentage ne peut pas dépasser 100.".into());
    }
    let max_uses = match f.s("max_uses") {
        s if s.is_empty() => None,
        s => Some(s.parse::<i32>().ok().filter(|n| *n > 0).ok_or("Nombre maximal d'utilisations invalide.")?),
    };
    let expires_at = match f.s("expires_at") {
        s if s.is_empty() => None,
        s => {
            let naive = chrono::NaiveDateTime::parse_from_str(&s, "%Y-%m-%dT%H:%M")
                .or_else(|_| NaiveDate::parse_from_str(&s, "%Y-%m-%d").map(|d| d.and_hms_opt(23, 59, 0).unwrap_or_default()))
                .map_err(|_| "Date d'expiration invalide.")?;
            Some(naive.and_local_timezone(chrono::Local).single().ok_or("Date d'expiration invalide.")?.with_timezone(&chrono::Utc))
        }
    };
    let ids: Vec<i64> = f.all("product_ids").iter().filter_map(|s| s.parse().ok()).collect();
    Ok(CouponInput { code, kind: kind.into(), value, recurring: f.b("recurring"), max_uses, product_ids: json!(ids), expires_at, active: f.b("active") })
}

async fn coupon_create(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Form(f): Form<Vec<(String, String)>>) -> AppResult<Response> {
    let f = Fm(f);
    let c = match read_coupon(&f) {
        Ok(c) => c,
        Err(e) => {
            ctx.flash(&state, "error", e).await;
            return Ok(to("/admin/coupons/new"));
        }
    };
    let r = sqlx::query_scalar::<_, i64>(
        "INSERT INTO coupons (code, kind, value, recurring, max_uses, product_ids, expires_at, active) VALUES ($1,$2,$3,$4,$5,$6,$7,$8) RETURNING id",
    )
    .bind(&c.code)
    .bind(&c.kind)
    .bind(c.value)
    .bind(c.recurring)
    .bind(c.max_uses)
    .bind(&c.product_ids)
    .bind(c.expires_at)
    .bind(c.active)
    .fetch_one(&state.db)
    .await;
    match r {
        Ok(id) => {
            ctx.log(&state, "admin.coupon.create", json!({"coupon_id": id, "code": c.code})).await;
            ctx.flash(&state, "success", format!("Coupon {} créé.", c.code)).await;
            Ok(to("/admin/coupons"))
        }
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
            ctx.flash(&state, "error", "Ce code existe déjà.").await;
            Ok(to("/admin/coupons/new"))
        }
        Err(e) => Err(e.into()),
    }
}

async fn coupon_update(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>, Form(f): Form<Vec<(String, String)>>) -> AppResult<Response> {
    let f = Fm(f);
    let back = format!("/admin/coupons/{id}");
    let c = match read_coupon(&f) {
        Ok(c) => c,
        Err(e) => {
            ctx.flash(&state, "error", e).await;
            return Ok(to(&back));
        }
    };
    let r = sqlx::query(
        "UPDATE coupons SET code=$2, kind=$3, value=$4, recurring=$5, max_uses=$6, product_ids=$7, expires_at=$8, active=$9 WHERE id=$1",
    )
    .bind(id)
    .bind(&c.code)
    .bind(&c.kind)
    .bind(c.value)
    .bind(c.recurring)
    .bind(c.max_uses)
    .bind(&c.product_ids)
    .bind(c.expires_at)
    .bind(c.active)
    .execute(&state.db)
    .await;
    match r {
        Ok(_) => {
            ctx.log(&state, "admin.coupon.update", json!({"coupon_id": id})).await;
            ctx.flash(&state, "success", "Coupon mis à jour.").await;
            Ok(to("/admin/coupons"))
        }
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
            ctx.flash(&state, "error", "Ce code existe déjà.").await;
            Ok(to(&back))
        }
        Err(e) => Err(e.into()),
    }
}

async fn coupon_delete(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    sqlx::query("DELETE FROM coupons WHERE id=$1").bind(id).execute(&state.db).await?;
    ctx.log(&state, "admin.coupon.delete", json!({"coupon_id": id})).await;
    ctx.flash(&state, "success", "Coupon supprimé.").await;
    Ok(to("/admin/coupons"))
}

// =============================================================================================
// Modèles d'e-mails
// =============================================================================================

fn valid_key(k: &str) -> bool {
    !k.is_empty() && k.len() <= 64 && k.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

async fn templates_list(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser) -> AppResult<Response> {
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT key, subject FROM email_templates ORDER BY key").fetch_all(&state.db).await?;
    let mut list: Vec<Value> = mail::TEMPLATE_KEYS
        .iter()
        .map(|(k, d, v)| {
            let subject = rows.iter().find(|r| r.0 == *k).map(|r| r.1.clone());
            json!({"key": k, "description": d, "vars": v, "subject": subject, "exists": subject.is_some()})
        })
        .collect();
    for (k, s) in &rows {
        if !mail::TEMPLATE_KEYS.iter().any(|(x, _, _)| x == k) {
            list.push(json!({"key": k, "description": "Modèle personnalisé", "vars": "", "subject": s, "exists": true}));
        }
    }
    let mail_cfg = crate::settings::get(&state.db, "mail").await;
    let mut c = tera::Context::new();
    c.insert("templates", &list);
    c.insert("mail_enabled", &crate::models::cfg_bool(&mail_cfg, "enabled"));
    theme::render(&state, &ctx, "admin/email_templates.html", c).await
}

async fn template_edit(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(key): Path<String>) -> AppResult<Response> {
    if !valid_key(&key) {
        return Err(AppError::NotFound);
    }
    let row: Option<(String, String)> = sqlx::query_as("SELECT subject, body FROM email_templates WHERE key=$1").bind(&key).fetch_optional(&state.db).await?;
    let known = mail::TEMPLATE_KEYS.iter().find(|(k, _, _)| *k == key);
    if row.is_none() && known.is_none() {
        return Err(AppError::NotFound);
    }
    let (subject, body) = row.unwrap_or_default();
    let mut c = tera::Context::new();
    c.insert("key", &key);
    c.insert("subject", &subject);
    c.insert("body", &body);
    c.insert("description", &known.map(|k| k.1).unwrap_or("Modèle personnalisé"));
    c.insert("vars", &known.map(|k| k.2).unwrap_or(""));
    c.insert("sample", &serde_json::to_string_pretty(&mail::sample_vars(&key, &state.cfg.app_url)).unwrap_or_default());
    theme::render(&state, &ctx, "admin/email_templates_edit.html", c).await
}

async fn template_save(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(key): Path<String>, Form(f): Form<Vec<(String, String)>>) -> AppResult<Response> {
    if !valid_key(&key) {
        return Err(AppError::NotFound);
    }
    let f = Fm(f);
    let back = format!("/admin/email-templates/{key}");
    let subject = f.s("subject");
    let body = f.raw("body");
    if subject.is_empty() || body.trim().is_empty() {
        ctx.flash(&state, "error", "Le sujet et le corps sont obligatoires.").await;
        return Ok(to(&back));
    }
    // Validation : le modèle doit se rendre avec les variables d'exemple.
    if let Err(e) = mail::render_source(&state, &subject, &body, mail::sample_vars(&key, &state.cfg.app_url)).await {
        ctx.flash(&state, "warning", format!("Modèle enregistré, mais il ne se rend pas avec les variables d'exemple : {e}")).await;
    } else {
        ctx.flash(&state, "success", "Modèle enregistré.").await;
    }
    sqlx::query("INSERT INTO email_templates (key, subject, body) VALUES ($1,$2,$3) ON CONFLICT (key) DO UPDATE SET subject=EXCLUDED.subject, body=EXCLUDED.body")
        .bind(&key)
        .bind(&subject)
        .bind(&body)
        .execute(&state.db)
        .await?;
    ctx.log(&state, "admin.email_template.save", json!({"key": key})).await;
    Ok(to(&back))
}

/// GET aperçu du modèle enregistré (HTML complet, pour une iframe).
async fn template_preview_saved(State(state): State<AppState>, AdminUser(_a, _ctx): AdminUser, Path(key): Path<String>) -> AppResult<Response> {
    let vars = mail::sample_vars(&key, &state.cfg.app_url);
    let html = match mail::render_template(&state, &key, vars).await {
        Ok((_, html)) => html,
        Err(e) => format!("<p style=\"font-family:sans-serif;color:#b91c1c\">Erreur de rendu : {}</p>", crate::error::html_escape(&e.to_string())),
    };
    Ok(([(header::CONTENT_SECURITY_POLICY, "script-src 'none'")], Html(html)).into_response())
}

#[derive(Deserialize)]
struct PreviewIn {
    subject: String,
    body: String,
    #[serde(default)]
    vars: Option<String>,
}

/// POST aperçu en direct (JSON : subject, body, vars optionnelles) -> {subject, html} ou {error}.
async fn template_preview(State(state): State<AppState>, AdminUser(_a, _ctx): AdminUser, Path(key): Path<String>, Json(p): Json<PreviewIn>) -> AppResult<Response> {
    let vars = match p.vars.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => match serde_json::from_str::<Value>(s) {
            Ok(v) if v.is_object() => v,
            _ => return Ok(Json(json!({"error": "Variables d'exemple : JSON objet invalide."})).into_response()),
        },
        None => mail::sample_vars(&key, &state.cfg.app_url),
    };
    let out = match mail::render_source(&state, &p.subject, &p.body, vars).await {
        Ok((subject, body)) => match mail::wrap_layout(&state, &subject, &body).await {
            Ok(html) => json!({"subject": subject, "html": html}),
            Err(e) => json!({"error": e.to_string()}),
        },
        Err(e) => json!({"error": e.to_string()}),
    };
    Ok(Json(out).into_response())
}

async fn template_test(State(state): State<AppState>, AdminUser(admin, ctx): AdminUser, Path(key): Path<String>, Form(f): Form<Vec<(String, String)>>) -> AppResult<Response> {
    let f = Fm(f);
    let back = format!("/admin/email-templates/{key}");
    let to_addr = Some(f.s("to")).filter(|s| !s.is_empty()).unwrap_or(admin.email.clone());
    let vars = mail::sample_vars(&key, &state.cfg.app_url);
    let res = async {
        let (subject, html) = mail::render_template(&state, &key, vars).await?;
        mail::send_raw(&state, &to_addr, &format!("[Test] {subject}"), &html).await
    }
    .await;
    match res {
        Ok(()) => ctx.flash(&state, "success", format!("E-mail de test envoyé à {to_addr}.")).await,
        Err(e) => ctx.flash(&state, "error", format!("Échec de l'envoi : {e:#}")).await,
    }
    Ok(to(&back))
}

// =============================================================================================
// Crédit client
// =============================================================================================

/// POST /admin/billing/users/{id}/credit — champs : amount (signé, ex. « -5 »), reason, redirect (optionnel).
async fn user_credit(State(state): State<AppState>, AdminUser(admin, ctx): AdminUser, Path(id): Path<i64>, Form(f): Form<Vec<(String, String)>>) -> AppResult<Response> {
    let f = Fm(f);
    let redirect = Some(f.s("redirect")).filter(|r| r.starts_with("/admin/") && !r.starts_with("//")).unwrap_or(format!("/admin/users/{id}"));
    let Some(amount) = calc::parse_amount(&f.s("amount")).filter(|a| !a.is_zero()) else {
        ctx.flash(&state, "error", "Montant invalide.").await;
        return Ok(to(&redirect));
    };
    let reason = f.s("reason");
    if reason.is_empty() {
        ctx.flash(&state, "error", "Le motif est obligatoire.").await;
        return Ok(to(&redirect));
    }
    let res: anyhow::Result<Decimal> = async {
        let mut tx = state.db.begin().await?;
        sqlx::query("SELECT id FROM users WHERE id=$1 FOR UPDATE").bind(id).fetch_optional(&mut *tx).await?.ok_or_else(|| anyhow::anyhow!("Client introuvable."))?;
        let bal = billing::adjust_credit(&mut tx, id, amount, &reason, None, Some(admin.id)).await?;
        tx.commit().await?;
        Ok(bal)
    }
    .await;
    let (_, sym) = billing::currency(&state).await;
    match res {
        Ok(bal) => {
            ctx.log(&state, "admin.user.credit", json!({"user_id": id, "amount": amount, "reason": reason})).await;
            if amount > Decimal::ZERO && f.b("notify") {
                if let Ok(u) = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id=$1").bind(id).fetch_one(&state.db).await {
                    mail::send_template(
                        &state,
                        &u.email,
                        "credit_added",
                        json!({"user": u, "amount": amount, "amount_fmt": calc::fmt_money(amount, &sym), "balance": bal, "balance_fmt": calc::fmt_money(bal, &sym), "reason": reason}),
                    );
                }
            }
            ctx.flash(&state, "success", format!("Crédit mis à jour : nouveau solde {}.", calc::fmt_money(bal, &sym))).await;
        }
        Err(e) => ctx.flash(&state, "error", e.to_string()).await,
    }
    Ok(to(&redirect))
}

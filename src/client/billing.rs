//! Espace client — factures, paiement, ajout de crédit. (agent billing)
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::AuthUser;
use crate::billing::{self, calc, gateways, NewItem};
use crate::error::{AppError, AppResult};
use crate::models::{Invoice, InvoiceItem};
use crate::state::AppState;
use crate::theme;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/client/invoices", get(list))
        .route("/client/invoices/{id}", get(show))
        .route("/client/invoices/{id}/pay/{gateway}", post(pay))
        .route("/client/credit", get(credit_page))
        .route("/client/credit/add", post(credit_add))
}

#[derive(Deserialize, Default)]
struct ListQuery {
    #[serde(default)]
    status: String,
    #[serde(default)]
    page: Option<i64>,
}

const PER_PAGE: i64 = 25;

async fn list(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Query(q): Query<ListQuery>) -> AppResult<Response> {
    let status = match q.status.as_str() {
        "unpaid" | "paid" | "cancelled" | "refunded" => q.status.clone(),
        _ => String::new(),
    };
    let page = q.page.unwrap_or(1).max(1);
    let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM invoices WHERE user_id=$1 AND status <> 'draft' AND ($2 = '' OR status = $2)")
        .bind(user.id)
        .bind(&status)
        .fetch_one(&state.db)
        .await?;
    let invoices = sqlx::query_as::<_, Invoice>(
        "SELECT * FROM invoices WHERE user_id=$1 AND status <> 'draft' AND ($2 = '' OR status = $2) \
         ORDER BY created_at DESC, id DESC LIMIT $3 OFFSET $4",
    )
    .bind(user.id)
    .bind(&status)
    .bind(PER_PAGE)
    .bind((page - 1) * PER_PAGE)
    .fetch_all(&state.db)
    .await?;
    let (unpaid_count, unpaid_total): (i64, Option<Decimal>) =
        sqlx::query_as(
            "SELECT COUNT(*), SUM(i.total - COALESCE((SELECT SUM(t.amount) FROM transactions t \
             WHERE t.invoice_id=i.id AND t.status IN ('completed','refunded')),0)) \
             FROM invoices i WHERE i.user_id=$1 AND i.status='unpaid'",
        )
            .bind(user.id)
            .fetch_one(&state.db)
            .await?;
    let mut c = tera::Context::new();
    let today = billing::today();
    let invoices: Vec<Value> = invoices
        .iter()
        .map(|i| {
            let mut v = serde_json::to_value(i).unwrap_or_default();
            v["overdue"] = json!(i.status == "unpaid" && i.due_date < today);
            v
        })
        .collect();
    c.insert("invoices", &invoices);
    c.insert("status", &status);
    c.insert("page", &page);
    c.insert("pages", &((total + PER_PAGE - 1) / PER_PAGE).max(1));
    c.insert("unpaid_count", &unpaid_count);
    c.insert("unpaid_total", &unpaid_total.unwrap_or_default());
    theme::render(&state, &ctx, "client/invoices.html", c).await
}

#[derive(Deserialize, Default)]
struct ShowQuery {
    #[serde(default)]
    paid: String,
}

async fn show(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Path(id): Path<i64>, Query(q): Query<ShowQuery>) -> AppResult<Response> {
    let inv = sqlx::query_as::<_, Invoice>("SELECT * FROM invoices WHERE id=$1 AND user_id=$2 AND status <> 'draft'")
        .bind(id)
        .bind(user.id)
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)?;
    let items = sqlx::query_as::<_, InvoiceItem>("SELECT * FROM invoice_items WHERE invoice_id=$1 ORDER BY id")
        .bind(id)
        .fetch_all(&state.db)
        .await?;
    let txs: Vec<(String, String, Decimal, chrono::DateTime<chrono::Utc>)> = sqlx::query_as(
        "SELECT gateway, external_id, amount, created_at FROM transactions WHERE invoice_id=$1 AND status IN ('completed','refunded') ORDER BY id",
    )
    .bind(id)
    .fetch_all(&state.db)
    .await?;
    let txs: Vec<Value> = txs
        .into_iter()
        .map(|(g, e, a, d)| json!({"gateway": gateway_label(&g), "reference": e, "amount": a, "date": d}))
        .collect();
    let balance = billing::invoice_balance(&state, &inv).await;
    let gw = gateways::enabled(&state).await;
    let mut conn = state.db.acquire().await?;
    let is_credit = billing::is_credit_invoice(&mut conn, id).await?;
    drop(conn);
    let mut c = tera::Context::new();
    c.insert("invoice", &inv);
    c.insert("items", &items);
    c.insert("transactions", &txs);
    c.insert("balance", &balance);
    c.insert("payable", &(inv.status == "unpaid" && balance > Decimal::ZERO));
    c.insert("overdue", &(inv.status == "unpaid" && inv.due_date < billing::today()));
    c.insert("show_credit_applied", &(inv.credit_applied > Decimal::ZERO));
    c.insert("gateways", &gw);
    c.insert("can_use_credit", &(gw.credit && !is_credit && user.credit > Decimal::ZERO));
    c.insert("client", &user);
    c.insert("just_paid", &(!q.paid.is_empty() && inv.status == "unpaid"));
    theme::render(&state, &ctx, "client/invoice.html", c).await
}

pub fn gateway_label(g: &str) -> &'static str {
    match g {
        "stripe" => "Carte bancaire (Stripe)",
        "paypal" => "PayPal",
        "credit" => "Crédit du compte",
        "bank" => "Virement bancaire",
        "manual" => "Paiement manuel",
        _ => "Autre",
    }
}

async fn pay(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Path((id, gateway)): Path<(i64, String)>) -> AppResult<Response> {
    let back = format!("/client/invoices/{id}");
    match billing::routes::start_payment(&state, &user, id, &gateway).await {
        Ok(url) => {
            if gateway == "credit" {
                ctx.flash(&state, "success", "Le crédit de votre compte a été appliqué à la facture.").await;
            }
            ctx.log(&state, "invoice.pay", json!({"invoice_id": id, "gateway": gateway})).await;
            Ok(Redirect::to(&url).into_response())
        }
        Err(e) => {
            tracing::warn!("paiement {gateway} facture {id} : {e:#}");
            ctx.flash(&state, "error", format!("Paiement impossible : {e}")).await;
            Ok(Redirect::to(&back).into_response())
        }
    }
}

async fn credit_page(State(state): State<AppState>, AuthUser(user, ctx): AuthUser) -> AppResult<Response> {
    let log: Vec<(Decimal, Decimal, String, Option<i64>, chrono::DateTime<chrono::Utc>)> = sqlx::query_as(
        "SELECT amount, balance_after, reason, invoice_id, created_at FROM credit_log WHERE user_id=$1 ORDER BY id DESC LIMIT 100",
    )
    .bind(user.id)
    .fetch_all(&state.db)
    .await?;
    let log: Vec<Value> = log
        .into_iter()
        .map(|(a, b, r, i, d)| json!({"amount": a, "balance": b, "reason": r, "invoice_id": i, "date": d}))
        .collect();
    let (min, max) = gateways::credit_bounds(&state).await;
    let gw = gateways::enabled(&state).await;
    let mut c = tera::Context::new();
    c.insert("log", &log);
    c.insert("min", &min);
    c.insert("max", &max);
    c.insert("can_add", &(gw.stripe || gw.paypal || gw.bank));
    theme::render(&state, &ctx, "client/credit.html", c).await
}

#[derive(Deserialize)]
struct AddCredit {
    amount: String,
}

async fn credit_add(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Form(f): Form<AddCredit>) -> AppResult<Response> {
    let (min, max) = gateways::credit_bounds(&state).await;
    let gw = gateways::enabled(&state).await;
    if !(gw.stripe || gw.paypal || gw.bank) {
        ctx.flash(&state, "error", "Aucun moyen de paiement n'est disponible pour ajouter du crédit.").await;
        return Ok(Redirect::to("/client/credit").into_response());
    }
    let Some(amount) = calc::parse_amount(&f.amount) else {
        ctx.flash(&state, "error", "Montant invalide.").await;
        return Ok(Redirect::to("/client/credit").into_response());
    };
    if amount < min || amount > max {
        let (_, sym) = billing::currency(&state).await;
        ctx.flash(
            &state,
            "error",
            format!("Le montant doit être compris entre {} et {}.", calc::fmt_money(min, &sym), calc::fmt_money(max, &sym)),
        )
        .await;
        return Ok(Redirect::to("/client/credit").into_response());
    }
    // Pas de facture de crédit impayée en double : on réutilise celle du même montant.
    let existing: Option<i64> = sqlx::query_scalar(
        "SELECT i.id FROM invoices i WHERE i.user_id=$1 AND i.status='unpaid' AND i.total=$2 \
         AND EXISTS (SELECT 1 FROM invoice_items ii WHERE ii.invoice_id=i.id AND ii.kind='credit') ORDER BY i.id DESC LIMIT 1",
    )
    .bind(user.id)
    .bind(amount)
    .fetch_optional(&state.db)
    .await?;
    let id = match existing {
        Some(id) => id,
        None => {
            let mut tx = state.db.begin().await?;
            let item = NewItem::simple("credit", "Ajout de fonds au crédit du compte", amount);
            // Pas de TVA sur un ajout de crédit : elle est appliquée sur les factures réglées avec ce crédit.
            let id = billing::create_invoice(&mut tx, &state, user.id, &[item], billing::today(), "", Decimal::ZERO).await?;
            tx.commit().await?;
            ctx.log(&state, "credit.invoice", json!({"invoice_id": id, "amount": amount})).await;
            id
        }
    };
    ctx.flash(&state, "info", "Facture d'ajout de crédit créée : choisissez votre moyen de paiement.").await;
    Ok(Redirect::to(&format!("/client/invoices/{id}")).into_response())
}

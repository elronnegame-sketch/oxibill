//! Webhooks / retours de paiement : /webhooks/stripe, /webhooks/paypal, /pay/... (agent billing)
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::Router;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{calc, gateways};
use crate::auth::Ctx;
use crate::models::{Invoice, User};
use crate::state::AppState;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/webhooks/stripe", post(stripe_webhook))
        .route("/webhooks/paypal", post(paypal_webhook))
        .route("/pay/paypal/return", get(paypal_return))
}

/// Démarre un paiement pour la facture d'un client. Renvoie l'URL vers laquelle rediriger.
/// Gateways : stripe | paypal | credit | bank. Les erreurs sont des messages affichables.
pub async fn start_payment(state: &AppState, user: &User, invoice_id: i64, gateway: &str) -> anyhow::Result<String> {
    let inv = sqlx::query_as::<_, Invoice>("SELECT * FROM invoices WHERE id=$1 AND user_id=$2")
        .bind(invoice_id)
        .bind(user.id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Facture introuvable."))?;
    if inv.status != "unpaid" {
        anyhow::bail!("Cette facture n'est pas en attente de paiement.");
    }
    let balance = super::invoice_balance(state, &inv).await;
    if balance <= Decimal::ZERO {
        anyhow::bail!("Cette facture est déjà soldée.");
    }
    let en = gateways::enabled(state).await;
    let back = format!("/client/invoices/{}", inv.id);
    match gateway {
        "stripe" if en.stripe => gateways::stripe_checkout(state, &inv, balance, &user.email).await,
        "paypal" if en.paypal => gateways::paypal_create(state, &inv, balance).await,
        "credit" if en.credit => {
            super::apply_credit(state, inv.id, user.id).await?;
            Ok(back)
        }
        "bank" if en.bank => Ok(format!("{back}#bank")),
        _ => anyhow::bail!("Ce moyen de paiement n'est pas disponible."),
    }
}

/// POST /webhooks/stripe
async fn stripe_webhook(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(secret) = gateways::stripe_webhook_secret(&state).await else {
        tracing::warn!("webhook Stripe reçu mais aucun secret de webhook n'est configuré");
        return (StatusCode::SERVICE_UNAVAILABLE, "webhook non configuré").into_response();
    };
    let sig = headers.get("stripe-signature").and_then(|v| v.to_str().ok()).unwrap_or("");
    if let Err(e) = gateways::verify_stripe_signature(&body, sig, &secret, chrono::Utc::now().timestamp(), 300) {
        tracing::warn!("webhook Stripe rejeté : {e}");
        return (StatusCode::BAD_REQUEST, "signature invalide").into_response();
    }
    let event: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return (StatusCode::BAD_REQUEST, "JSON invalide").into_response(),
    };
    let kind = event.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if !matches!(kind, "checkout.session.completed" | "checkout.session.async_payment_succeeded") {
        return (StatusCode::OK, "ignoré").into_response();
    }
    let obj = event.pointer("/data/object").cloned().unwrap_or(json!({}));
    if obj.get("payment_status").and_then(|v| v.as_str()) != Some("paid") {
        return (StatusCode::OK, "paiement non finalisé").into_response();
    }
    let invoice_id = obj
        .pointer("/metadata/invoice_id")
        .or_else(|| obj.get("client_reference_id"))
        .and_then(|v| v.as_str().and_then(|s| s.parse::<i64>().ok()).or_else(|| v.as_i64()));
    let Some(invoice_id) = invoice_id else {
        tracing::warn!("webhook Stripe sans invoice_id");
        return (StatusCode::OK, "sans facture").into_response();
    };
    let currency = obj.get("currency").and_then(|v| v.as_str()).unwrap_or("").to_uppercase();
    let minor = obj.get("amount_total").and_then(|v| v.as_i64()).unwrap_or(0);
    // amount_total est dans l'unité mineure de la devise (0, 2 ou 3 décimales selon Stripe).
    let amount = calc::from_minor(minor, &currency);
    let external = obj
        .get("payment_intent")
        .and_then(|v| v.as_str())
        .or_else(|| obj.get("id").and_then(|v| v.as_str()))
        .unwrap_or("")
        .to_string();
    match record_gateway_payment(&state, invoice_id, "stripe", &external, amount, &currency, obj).await {
        Ok(()) => (StatusCode::OK, "ok").into_response(),
        Err(e) => {
            tracing::error!("webhook Stripe (facture {invoice_id}) : {e:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, "erreur").into_response()
        }
    }
}

/// Vérifie devise / montant contre la facture puis enregistre le paiement.
async fn record_gateway_payment(
    state: &AppState,
    invoice_id: i64,
    gateway: &str,
    external_id: &str,
    amount: Decimal,
    currency: &str,
    raw: Value,
) -> anyhow::Result<()> {
    let Some(inv) = sqlx::query_as::<_, Invoice>("SELECT * FROM invoices WHERE id=$1")
        .bind(invoice_id)
        .fetch_optional(&state.db)
        .await?
    else {
        // Facture supprimée / inconnue : inutile de faire rejouer l'événement indéfiniment par la passerelle.
        tracing::error!("paiement {gateway} {external_id} ({amount} {currency}) pour une facture {invoice_id} introuvable : à traiter manuellement");
        return Ok(());
    };
    if !currency.eq_ignore_ascii_case(&inv.currency) {
        anyhow::bail!("devise {currency} différente de la facture ({})", inv.currency);
    }
    if amount <= Decimal::ZERO {
        anyhow::bail!("montant nul");
    }
    let balance = super::invoice_balance(state, &inv).await;
    if amount < balance {
        tracing::warn!("paiement {gateway} partiel sur {} : {amount} reçu pour {balance} dû", inv.number);
    }
    super::mark_invoice_paid_raw(state, inv.id, gateway, external_id, amount, raw).await
}

#[derive(Deserialize)]
struct PaypalReturn {
    #[serde(default)]
    token: String,
}

/// GET /pay/paypal/return?token=ORDER_ID — capture après approbation.
async fn paypal_return(State(state): State<AppState>, ctx: Ctx, Query(q): Query<PaypalReturn>) -> Response {
    match gateways::paypal_capture(&state, &q.token).await {
        Ok(cap) => {
            let id = cap.invoice_id;
            match record_gateway_payment(&state, id, "paypal", &cap.capture_id.clone(), cap.amount, &cap.currency.clone(), cap.raw).await {
                Ok(()) => ctx.flash(&state, "success", "Paiement PayPal reçu, merci !").await,
                Err(e) => {
                    tracing::error!("retour PayPal (facture {id}) : {e:#}");
                    ctx.flash(&state, "error", "Le paiement a été reçu mais n'a pas pu être enregistré automatiquement. Notre équipe va le traiter.").await;
                }
            }
            Redirect::to(&format!("/client/invoices/{id}")).into_response()
        }
        Err(e) => {
            tracing::warn!("capture PayPal {} : {e:#}", q.token);
            ctx.flash(&state, "error", format!("Paiement PayPal non finalisé : {e}")).await;
            Redirect::to("/client/invoices").into_response()
        }
    }
}

/// POST /webhooks/paypal — PAYMENT.CAPTURE.COMPLETED (optionnel, nécessite payments.paypal.webhook_id).
async fn paypal_webhook(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let event: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return (StatusCode::BAD_REQUEST, "JSON invalide").into_response(),
    };
    match gateways::paypal_verify_webhook(&state, &headers, &event).await {
        Ok(true) => {}
        Ok(false) => {
            tracing::warn!("webhook PayPal non vérifié (webhook_id absent ou signature invalide)");
            return (StatusCode::BAD_REQUEST, "non vérifié").into_response();
        }
        Err(e) => {
            tracing::error!("vérification webhook PayPal : {e:#}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "erreur").into_response();
        }
    }
    if event.get("event_type").and_then(|v| v.as_str()) != Some("PAYMENT.CAPTURE.COMPLETED") {
        return (StatusCode::OK, "ignoré").into_response();
    }
    let r = event.get("resource").cloned().unwrap_or(json!({}));
    let invoice_id = r.get("custom_id").and_then(|v| v.as_str()).and_then(|s| s.parse::<i64>().ok());
    let capture_id = r.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let amount = r.pointer("/amount/value").and_then(|v| v.as_str()).and_then(calc::parse_amount).unwrap_or_default();
    let currency = r.pointer("/amount/currency_code").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let (Some(invoice_id), false) = (invoice_id, capture_id.is_empty()) else {
        return (StatusCode::OK, "sans facture").into_response();
    };
    match record_gateway_payment(&state, invoice_id, "paypal", &capture_id, amount, &currency, event).await {
        Ok(()) => (StatusCode::OK, "ok").into_response(),
        Err(e) => {
            tracing::error!("webhook PayPal (facture {invoice_id}) : {e:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, "erreur").into_response()
        }
    }
}

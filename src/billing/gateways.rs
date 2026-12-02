//! Passerelles de paiement : Stripe (Checkout Session), PayPal (Orders v2), virement, crédit.
//! Réglages `payments` : {stripe:{enabled,secret_key,publishable_key,webhook_secret},
//! paypal:{enabled,client_id,client_secret,sandbox,webhook_id}, bank:{enabled,instructions},
//! credit:{enabled,min,max}}.
use hmac::{Hmac, Mac};
use rust_decimal::Decimal;
use serde::Serialize;
use serde_json::{json, Value};
use sha2::Sha256;

use super::calc;
use crate::models::{cfg_bool, cfg_str, Invoice};
use crate::state::AppState;

/// Passerelles actives (pour l'affichage des boutons).
#[derive(Debug, Clone, Default, Serialize)]
pub struct Enabled {
    pub stripe: bool,
    pub paypal: bool,
    pub bank: bool,
    pub credit: bool,
    pub bank_instructions: String,
}

pub async fn enabled(state: &AppState) -> Enabled {
    let p = crate::settings::get(&state.db, "payments").await;
    let sec = |k: &str| p.get(k).cloned().unwrap_or(json!({}));
    let stripe = sec("stripe");
    let paypal = sec("paypal");
    let bank = sec("bank");
    let credit = sec("credit");
    Enabled {
        stripe: cfg_bool(&stripe, "enabled") && cfg_str(&stripe, "secret_key").is_some(),
        paypal: cfg_bool(&paypal, "enabled") && cfg_str(&paypal, "client_id").is_some() && cfg_str(&paypal, "client_secret").is_some(),
        bank: cfg_bool(&bank, "enabled"),
        credit: credit.get("enabled").map(|_| cfg_bool(&credit, "enabled")).unwrap_or(true),
        bank_instructions: cfg_str(&bank, "instructions").unwrap_or_default(),
    }
}

async fn section(state: &AppState, key: &str) -> Value {
    crate::settings::get(&state.db, "payments").await.get(key).cloned().unwrap_or(json!({}))
}

/// Bornes d'ajout de crédit (payments.credit.min / max).
pub async fn credit_bounds(state: &AppState) -> (Decimal, Decimal) {
    let c = section(state, "credit").await;
    let min = calc::json_decimal(c.get("min"));
    let max = calc::json_decimal(c.get("max"));
    (
        if min > Decimal::ZERO { min } else { Decimal::new(5, 0) },
        if max > Decimal::ZERO { max } else { Decimal::new(1000, 0) },
    )
}

fn api_error(body: &Value, status: reqwest::StatusCode) -> String {
    body.pointer("/error/message")
        .or_else(|| body.pointer("/message"))
        .or_else(|| body.pointer("/error_description"))
        .or_else(|| body.pointer("/details/0/description"))
        .and_then(|v| v.as_str())
        .map(String::from)
        .unwrap_or_else(|| format!("HTTP {status}"))
}

// ---------------------------------------------------------------------------------------------
// Stripe
// ---------------------------------------------------------------------------------------------

/// Crée une Checkout Session Stripe pour le reste à payer et renvoie l'URL de paiement.
pub async fn stripe_checkout(state: &AppState, inv: &Invoice, amount: Decimal, email: &str) -> anyhow::Result<String> {
    let cfg = section(state, "stripe").await;
    let key = cfg_str(&cfg, "secret_key").ok_or_else(|| anyhow::anyhow!("Stripe n'est pas configuré."))?;
    let site = crate::settings::general_str(&state.db, "site_name", "Oxibill").await;
    let url = format!("{}/client/invoices/{}", state.cfg.app_url, inv.id);
    // Unité mineure de la devise (JPY : unités, KWD : millièmes, ISK/UGX : centièmes entiers…).
    let cents = calc::to_minor(amount, &inv.currency);
    if cents <= 0 {
        anyhow::bail!("Montant à payer nul.");
    }
    let form: Vec<(&str, String)> = vec![
        ("mode", "payment".into()),
        ("success_url", format!("{url}?paid=stripe")),
        ("cancel_url", url.clone()),
        ("client_reference_id", inv.id.to_string()),
        ("customer_email", email.to_string()),
        ("metadata[invoice_id]", inv.id.to_string()),
        ("payment_intent_data[metadata][invoice_id]", inv.id.to_string()),
        ("payment_intent_data[description]", format!("Facture {}", inv.number)),
        ("line_items[0][quantity]", "1".into()),
        ("line_items[0][price_data][currency]", inv.currency.to_lowercase()),
        ("line_items[0][price_data][unit_amount]", cents.to_string()),
        ("line_items[0][price_data][product_data][name]", format!("Facture {} — {}", inv.number, site)),
    ];
    let resp = state
        .http
        .post("https://api.stripe.com/v1/checkout/sessions")
        .bearer_auth(&key)
        .header("Idempotency-Key", format!("oxibill-inv-{}-{}-{}", inv.id, cents, chrono::Utc::now().timestamp() / 600))
        .form(&form)
        .send()
        .await?;
    let status = resp.status();
    let body: Value = resp.json().await.unwrap_or(json!({}));
    if !status.is_success() {
        anyhow::bail!("Stripe : {}", api_error(&body, status));
    }
    body.get("url").and_then(|v| v.as_str()).map(String::from).ok_or_else(|| anyhow::anyhow!("Stripe : URL de paiement absente"))
}

/// Vérifie l'en-tête `Stripe-Signature` (t=…,v1=…) : HMAC-SHA256 de « t.payload », tolérance en secondes.
pub fn verify_stripe_signature(payload: &[u8], header: &str, secret: &str, now: i64, tolerance: i64) -> Result<(), &'static str> {
    let mut ts: Option<i64> = None;
    let mut sigs: Vec<Vec<u8>> = vec![];
    for part in header.split(',') {
        let Some((k, v)) = part.trim().split_once('=') else { continue };
        match k {
            "t" => ts = v.parse().ok(),
            "v1" => {
                if let Ok(b) = hex::decode(v) {
                    sigs.push(b)
                }
            }
            _ => {}
        }
    }
    let ts = ts.ok_or("horodatage absent")?;
    if sigs.is_empty() {
        return Err("signature v1 absente");
    }
    if (now - ts).abs() > tolerance {
        return Err("horodatage hors tolérance");
    }
    for sig in sigs {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).map_err(|_| "clé invalide")?;
        mac.update(ts.to_string().as_bytes());
        mac.update(b".");
        mac.update(payload);
        if mac.verify_slice(&sig).is_ok() {
            return Ok(());
        }
    }
    Err("signature invalide")
}

pub async fn stripe_webhook_secret(state: &AppState) -> Option<String> {
    cfg_str(&section(state, "stripe").await, "webhook_secret")
}

// ---------------------------------------------------------------------------------------------
// PayPal
// ---------------------------------------------------------------------------------------------

async fn paypal_base(state: &AppState) -> (Value, &'static str) {
    let cfg = section(state, "paypal").await;
    let sandbox = cfg.get("sandbox").map(|_| cfg_bool(&cfg, "sandbox")).unwrap_or(true);
    (cfg, if sandbox { "https://api-m.sandbox.paypal.com" } else { "https://api-m.paypal.com" })
}

async fn paypal_token(state: &AppState) -> anyhow::Result<(String, &'static str, Value)> {
    let (cfg, base) = paypal_base(state).await;
    let id = cfg_str(&cfg, "client_id").ok_or_else(|| anyhow::anyhow!("PayPal n'est pas configuré."))?;
    let secret = cfg_str(&cfg, "client_secret").ok_or_else(|| anyhow::anyhow!("PayPal n'est pas configuré."))?;
    let resp = state
        .http
        .post(format!("{base}/v1/oauth2/token"))
        .basic_auth(id, Some(secret))
        .form(&[("grant_type", "client_credentials")])
        .send()
        .await?;
    let status = resp.status();
    let body: Value = resp.json().await.unwrap_or(json!({}));
    if !status.is_success() {
        anyhow::bail!("PayPal (authentification) : {}", api_error(&body, status));
    }
    let tok = body.get("access_token").and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("PayPal : jeton absent"))?;
    Ok((tok.to_string(), base, cfg))
}

/// Crée une commande PayPal et renvoie l'URL d'approbation.
pub async fn paypal_create(state: &AppState, inv: &Invoice, amount: Decimal) -> anyhow::Result<String> {
    let (tok, base, _) = paypal_token(state).await?;
    let site = crate::settings::general_str(&state.db, "site_name", "Oxibill").await;
    let body = json!({
        "intent": "CAPTURE",
        "purchase_units": [{
            "reference_id": inv.id.to_string(),
            "custom_id": inv.id.to_string(),
            "description": format!("Facture {}", inv.number),
            "amount": { "currency_code": inv.currency.to_uppercase(), "value": format!("{:.2}", calc::round2(amount)) }
        }],
        "payment_source": { "paypal": { "experience_context": {
            "brand_name": site.chars().take(127).collect::<String>(),
            "locale": "fr-FR",
            "shipping_preference": "NO_SHIPPING",
            "user_action": "PAY_NOW",
            "return_url": format!("{}/pay/paypal/return", state.cfg.app_url),
            "cancel_url": format!("{}/client/invoices/{}", state.cfg.app_url, inv.id),
        }}}
    });
    let resp = state.http.post(format!("{base}/v2/checkout/orders")).bearer_auth(&tok).json(&body).send().await?;
    let status = resp.status();
    let out: Value = resp.json().await.unwrap_or(json!({}));
    if !status.is_success() {
        anyhow::bail!("PayPal : {}", api_error(&out, status));
    }
    out.get("links")
        .and_then(|l| l.as_array())
        .and_then(|l| {
            l.iter()
                .find(|x| matches!(x.get("rel").and_then(|r| r.as_str()), Some("payer-action") | Some("approve")))
        })
        .and_then(|x| x.get("href").and_then(|h| h.as_str()))
        .map(String::from)
        .ok_or_else(|| anyhow::anyhow!("PayPal : lien d'approbation absent"))
}

/// Capture réussie : (invoice_id, capture_id, montant, devise, réponse brute).
#[derive(Debug)]
pub struct PaypalCapture {
    pub invoice_id: i64,
    pub capture_id: String,
    pub amount: Decimal,
    pub currency: String,
    pub raw: Value,
}

fn parse_capture(order: &Value) -> Option<PaypalCapture> {
    let pu = order.pointer("/purchase_units/0")?;
    let cap = pu.pointer("/payments/captures")?.as_array()?.iter().find(|c| c.get("status").and_then(|s| s.as_str()) == Some("COMPLETED"))?;
    let invoice_id = cap
        .get("custom_id")
        .or_else(|| pu.get("custom_id"))
        .or_else(|| pu.get("reference_id"))
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse().ok())?;
    Some(PaypalCapture {
        invoice_id,
        capture_id: cap.get("id")?.as_str()?.to_string(),
        amount: calc::parse_amount(cap.pointer("/amount/value")?.as_str()?)?,
        currency: cap.pointer("/amount/currency_code").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        raw: order.clone(),
    })
}

/// Capture la commande approuvée (ou relit une commande déjà capturée).
pub async fn paypal_capture(state: &AppState, order_id: &str) -> anyhow::Result<PaypalCapture> {
    if order_id.is_empty() || !order_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        anyhow::bail!("Référence PayPal invalide.");
    }
    let (tok, base, _) = paypal_token(state).await?;
    let resp = state
        .http
        .post(format!("{base}/v2/checkout/orders/{order_id}/capture"))
        .bearer_auth(&tok)
        .header("Content-Type", "application/json")
        .header("PayPal-Request-Id", format!("oxibill-capture-{order_id}"))
        .body("{}")
        .send()
        .await?;
    let status = resp.status();
    let mut out: Value = resp.json().await.unwrap_or(json!({}));
    if !status.is_success() {
        // Déjà capturée (retour rejoué) : on relit la commande.
        let already = out.pointer("/details/0/issue").and_then(|v| v.as_str()) == Some("ORDER_ALREADY_CAPTURED");
        if !already {
            anyhow::bail!("PayPal : {}", api_error(&out, status));
        }
        out = state.http.get(format!("{base}/v2/checkout/orders/{order_id}")).bearer_auth(&tok).send().await?.json().await?;
    }
    parse_capture(&out).ok_or_else(|| anyhow::anyhow!("PayPal : paiement non finalisé"))
}

/// Vérifie un webhook PayPal via l'API verify-webhook-signature (nécessite paypal.webhook_id).
pub async fn paypal_verify_webhook(state: &AppState, headers: &axum::http::HeaderMap, event: &Value) -> anyhow::Result<bool> {
    let (tok, base, cfg) = paypal_token(state).await?;
    let Some(webhook_id) = cfg_str(&cfg, "webhook_id") else { return Ok(false) };
    let h = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let body = json!({
        "auth_algo": h("paypal-auth-algo"),
        "cert_url": h("paypal-cert-url"),
        "transmission_id": h("paypal-transmission-id"),
        "transmission_sig": h("paypal-transmission-sig"),
        "transmission_time": h("paypal-transmission-time"),
        "webhook_id": webhook_id,
        "webhook_event": event,
    });
    let out: Value = state
        .http
        .post(format!("{base}/v1/notifications/verify-webhook-signature"))
        .bearer_auth(&tok)
        .json(&body)
        .send()
        .await?
        .json()
        .await?;
    Ok(out.get("verification_status").and_then(|v| v.as_str()) == Some("SUCCESS"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sign(secret: &str, t: i64, payload: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(format!("{t}.").as_bytes());
        mac.update(payload);
        hex::encode(mac.finalize().into_bytes())
    }

    #[test]
    fn stripe_signature() {
        let secret = "whsec_test";
        let payload = br#"{"id":"evt_1","type":"checkout.session.completed"}"#;
        let t = 1_700_000_000;
        let sig = sign(secret, t, payload);
        let header = format!("t={t},v1={sig},v0=deadbeef");
        assert!(verify_stripe_signature(payload, &header, secret, t + 10, 300).is_ok());
        // plusieurs v1 (rotation de secret)
        let header2 = format!("t={t},v1=00ff,v1={sig}");
        assert!(verify_stripe_signature(payload, &header2, secret, t, 300).is_ok());
        // mauvais secret / payload modifié / trop vieux / en-tête incomplet
        assert!(verify_stripe_signature(payload, &header, "autre", t, 300).is_err());
        assert!(verify_stripe_signature(b"{}", &header, secret, t, 300).is_err());
        assert_eq!(verify_stripe_signature(payload, &header, secret, t + 301, 300), Err("horodatage hors tolérance"));
        assert!(verify_stripe_signature(payload, &format!("v1={sig}"), secret, t, 300).is_err());
        assert!(verify_stripe_signature(payload, &format!("t={t}"), secret, t, 300).is_err());
    }

    #[test]
    fn paypal_capture_parsing() {
        let order = json!({"id":"5O1","status":"COMPLETED","purchase_units":[{"reference_id":"42","payments":{"captures":[
            {"id":"CAP1","status":"COMPLETED","custom_id":"42","amount":{"currency_code":"EUR","value":"19.99"}}]}}]});
        let c = parse_capture(&order).unwrap();
        assert_eq!(c.invoice_id, 42);
        assert_eq!(c.capture_id, "CAP1");
        assert_eq!(c.amount, Decimal::new(1999, 2));
        assert_eq!(c.currency, "EUR");
        let pending = json!({"purchase_units":[{"payments":{"captures":[{"id":"X","status":"PENDING","amount":{"value":"1.00"}}]}}]});
        assert!(parse_capture(&pending).is_none());
    }
}

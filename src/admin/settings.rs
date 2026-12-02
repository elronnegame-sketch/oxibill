//! Admin — paramètres : général, paiements, e-mail (avec test SMTP), informations système. (agent admin)
use axum::extract::State;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use serde_json::{json, Value};

use super::dashboard::{parse_dec, Fm};
use crate::auth::AdminUser;
use crate::error::AppResult;
use crate::models::{cfg_bool, cfg_str};
use crate::settings;
use crate::state::AppState;
use crate::theme;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/settings", get(index))
        .route("/settings/general", post(save_general))
        .route("/settings/payments", post(save_payments))
        .route("/settings/mail", post(save_mail))
        .route("/settings/mail/test", post(test_mail))
}

/// Verrou consultatif utilisé par le cron de facturation (voir billing::cron).
const CRON_LOCK_KEY: i64 = 74210002;

fn sec(v: &Value, k: &str) -> Value {
    v.get(k).cloned().unwrap_or_else(|| json!({}))
}

async fn index(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser) -> AppResult<Response> {
    let db = &state.db;
    let general = settings::get(db, "general").await;
    let payments = settings::get(db, "payments").await;
    let mail = settings::get(db, "mail").await;

    // Paiements : on n'expose jamais les secrets, seulement s'ils sont définis.
    let stripe = sec(&payments, "stripe");
    let paypal = sec(&payments, "paypal");
    let bank = sec(&payments, "bank");
    let credit = sec(&payments, "credit");
    let pay = json!({
        "stripe": {
            "enabled": cfg_bool(&stripe, "enabled"),
            "publishable_key": cfg_str(&stripe, "publishable_key").unwrap_or_default(),
            "has_secret_key": cfg_str(&stripe, "secret_key").is_some(),
            "has_webhook_secret": cfg_str(&stripe, "webhook_secret").is_some(),
        },
        "paypal": {
            "enabled": cfg_bool(&paypal, "enabled"),
            "client_id": cfg_str(&paypal, "client_id").unwrap_or_default(),
            "has_client_secret": cfg_str(&paypal, "client_secret").is_some(),
            "sandbox": cfg_bool(&paypal, "sandbox"),
            "webhook_id": cfg_str(&paypal, "webhook_id").unwrap_or_default(),
        },
        "bank": {"enabled": cfg_bool(&bank, "enabled"), "instructions": cfg_str(&bank, "instructions").unwrap_or_default()},
        "credit": {
            "enabled": credit.get("enabled").map(|_| cfg_bool(&credit, "enabled")).unwrap_or(true),
            "min": cfg_str(&credit, "min").unwrap_or_default(),
            "max": cfg_str(&credit, "max").unwrap_or_default(),
        },
    });
    let mail_v = json!({
        "enabled": cfg_bool(&mail, "enabled"),
        "host": cfg_str(&mail, "host").unwrap_or_default(),
        "port": cfg_str(&mail, "port").unwrap_or_else(|| "587".into()),
        "username": cfg_str(&mail, "username").unwrap_or_default(),
        "has_password": cfg_str(&mail, "password").is_some(),
        "from": cfg_str(&mail, "from").unwrap_or_default(),
        "from_name": cfg_str(&mail, "from_name").unwrap_or_default(),
        "tls": cfg_str(&mail, "tls").unwrap_or_else(|| "starttls".into()),
    });
    let gen = json!({
        "site_name": cfg_str(&general, "site_name").unwrap_or_default(),
        "site_url": cfg_str(&general, "site_url").unwrap_or_default(),
        "company_name": cfg_str(&general, "company_name").unwrap_or_default(),
        "company_address": cfg_str(&general, "company_address").unwrap_or_default(),
        "company_vat": cfg_str(&general, "company_vat").unwrap_or_default(),
        "company_siret": cfg_str(&general, "company_siret").unwrap_or_default(),
        "support_email": cfg_str(&general, "support_email").unwrap_or_default(),
        "currency": cfg_str(&general, "currency").unwrap_or_else(|| "EUR".into()),
        "currency_symbol": cfg_str(&general, "currency_symbol").unwrap_or_else(|| "€".into()),
        "tax_rate": cfg_str(&general, "tax_rate").unwrap_or_else(|| "0.00".into()),
        "invoice_prefix": cfg_str(&general, "invoice_prefix").unwrap_or_default(),
        "invoice_days_before": cfg_str(&general, "invoice_days_before").unwrap_or_else(|| "7".into()),
        "suspend_after_days": cfg_str(&general, "suspend_after_days").unwrap_or_else(|| "3".into()),
        "terminate_after_days": cfg_str(&general, "terminate_after_days").unwrap_or_else(|| "14".into()),
        // Même règle que le site public : absent = inscriptions ouvertes.
        "allow_registration": general.get("allow_registration").map(|_| cfg_bool(&general, "allow_registration")).unwrap_or(true),
        "maintenance": cfg_bool(&general, "maintenance"),
        "default_language": cfg_str(&general, "default_language").unwrap_or_else(|| "fr".into()),
    });

    // Informations système
    let pg_version: String = sqlx::query_scalar("SHOW server_version").fetch_one(db).await.unwrap_or_default();
    let db_size: String =
        sqlx::query_scalar("SELECT pg_size_pretty(pg_database_size(current_database()))").fetch_one(db).await.unwrap_or_default();
    let migrations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations").fetch_one(db).await.unwrap_or(0);
    let cron_running: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pg_locks WHERE locktype='advisory' AND classid=0 AND objid=$1::oid AND objsubid=1 AND granted)",
    )
    .bind(CRON_LOCK_KEY)
    .fetch_one(db)
    .await
    .unwrap_or(false);
    let last_invoice: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT MAX(created_at) FROM invoices").fetch_one(db).await.unwrap_or(None);
    let (overdue, sessions, users, services): (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM services WHERE status='active' AND next_due IS NOT NULL AND next_due < CURRENT_DATE - 1), \
                (SELECT COUNT(*) FROM sessions WHERE expires_at > now()), \
                (SELECT COUNT(*) FROM users), (SELECT COUNT(*) FROM services)",
    )
    .fetch_one(db)
    .await
    .unwrap_or((0, 0, 0, 0));
    let expired_sessions: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE expires_at <= now()").fetch_one(db).await.unwrap_or(0);
    let sys = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "app_url": state.cfg.app_url,
        "secure_cookies": state.cfg.secure_cookies,
        "default_key": state.cfg.app_key.starts_with("change-me"),
        "pg_version": pg_version, "db_size": db_size, "migrations": migrations,
        "cron_running": cron_running, "last_invoice": last_invoice, "overdue": overdue,
        "expired_sessions": expired_sessions,
        "sessions": sessions, "users": users, "services": services,
        "templates_dir": state.cfg.templates_dir, "themes_dir": state.cfg.themes_dir, "uploads_dir": state.cfg.uploads_dir,
        "stripe_webhook": format!("{}/webhooks/stripe", state.cfg.app_url),
        "paypal_webhook": format!("{}/webhooks/paypal", state.cfg.app_url),
    });

    let mut c = tera::Context::new();
    c.insert("g", &gen);
    c.insert("pay", &pay);
    c.insert("mail", &mail_v);
    c.insert("sys", &sys);
    theme::render(&state, &ctx, "admin/settings.html", c).await
}

fn redirect(tab: &str) -> Response {
    Redirect::to(&format!("/admin/settings#{tab}")).into_response()
}

fn int_in(f: &Fm, k: &str, label: &str, min: i64, max: i64) -> Result<i64, String> {
    match f.s(k).parse::<i64>() {
        Ok(n) if (min..=max).contains(&n) => Ok(n),
        _ => Err(format!("{label} : entier entre {min} et {max} attendu.")),
    }
}

async fn save_general(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Form(f): Form<Vec<(String, String)>>) -> AppResult<Response> {
    let f = Fm(f);
    let res: Result<Value, String> = (|| {
        let site_name = f.s("site_name");
        if site_name.is_empty() {
            return Err("Le nom du site est obligatoire.".to_string());
        }
        let site_url = f.s("site_url").trim_end_matches('/').to_string();
        if !(site_url.starts_with("http://") || site_url.starts_with("https://")) {
            return Err("L'URL du site doit commencer par http:// ou https://.".into());
        }
        let currency = f.s("currency").to_uppercase();
        if currency.len() != 3 || !currency.chars().all(|c| c.is_ascii_alphabetic()) {
            return Err("Devise : code ISO 4217 à 3 lettres (EUR, USD…).".into());
        }
        let tax = parse_dec(&f.s("tax_rate"))
            .filter(|d| *d >= rust_decimal::Decimal::ZERO && *d <= rust_decimal::Decimal::from(100))
            .ok_or("Taux de TVA invalide (0 à 100).")?;
        let support_email = f.s("support_email");
        if !support_email.is_empty() && !support_email.contains('@') {
            return Err("Adresse e-mail du support invalide.".into());
        }
        Ok(json!({
            "site_name": site_name,
            "site_url": site_url,
            "company_name": f.s("company_name"),
            "company_address": f.raw("company_address").trim(),
            "company_vat": f.s("company_vat"),
            "company_siret": f.s("company_siret"),
            "support_email": support_email,
            "currency": currency,
            "currency_symbol": if f.s("currency_symbol").is_empty() { "€".to_string() } else { f.s("currency_symbol") },
            "tax_rate": format!("{:.2}", tax),
            "invoice_prefix": f.s("invoice_prefix"),
            "invoice_days_before": int_in(&f, "invoice_days_before", "Facturation anticipée", 0, 90)?,
            "suspend_after_days": int_in(&f, "suspend_after_days", "Suspension après", 0, 365)?,
            "terminate_after_days": int_in(&f, "terminate_after_days", "Résiliation après", 0, 365)?,
            "allow_registration": f.b("allow_registration"),
            "maintenance": f.b("maintenance"),
            "default_language": if f.s("default_language") == "en" { "en" } else { "fr" },
        }))
    })();
    match res {
        Ok(patch) => {
            settings::merge(&state.db, "general", patch).await?;
            ctx.log(&state, "admin.settings.general", json!({})).await;
            ctx.flash(&state, "success", "Paramètres généraux enregistrés.").await;
        }
        Err(e) => ctx.flash(&state, "error", e).await,
    }
    Ok(redirect("general"))
}

/// Remplace un secret seulement si un nouveau est saisi (`clear_<k>` pour l'effacer).
fn keep_secret(f: &Fm, field: &str, old: &Value, key: &str) -> String {
    if f.b(&format!("clear_{field}")) {
        return String::new();
    }
    let v = f.s(field);
    if v.is_empty() { cfg_str(old, key).unwrap_or_default() } else { v }
}

async fn save_payments(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Form(f): Form<Vec<(String, String)>>) -> AppResult<Response> {
    let f = Fm(f);
    let old = settings::get(&state.db, "payments").await;
    let (os, op) = (sec(&old, "stripe"), sec(&old, "paypal"));
    let min = parse_dec(&f.s("credit_min"));
    let max = parse_dec(&f.s("credit_max"));
    if (!f.s("credit_min").is_empty() && min.is_none()) || (!f.s("credit_max").is_empty() && max.is_none()) {
        ctx.flash(&state, "error", "Montants minimum / maximum de crédit invalides.").await;
        return Ok(redirect("payments"));
    }
    if let (Some(a), Some(b)) = (min, max) {
        if a > b {
            ctx.flash(&state, "error", "Le minimum d'ajout de crédit dépasse le maximum.").await;
            return Ok(redirect("payments"));
        }
    }
    let stripe_secret = keep_secret(&f, "stripe_secret_key", &os, "secret_key");
    if f.b("stripe_enabled") && stripe_secret.is_empty() {
        ctx.flash(&state, "warning", "Stripe est activé mais aucune clé secrète n'est enregistrée : il restera indisponible.").await;
    }
    let mut new = old.as_object().cloned().unwrap_or_default();
    new.insert(
        "stripe".into(),
        json!({
            "enabled": f.b("stripe_enabled"),
            "publishable_key": f.s("stripe_publishable_key"),
            "secret_key": stripe_secret,
            "webhook_secret": keep_secret(&f, "stripe_webhook_secret", &os, "webhook_secret"),
        }),
    );
    new.insert(
        "paypal".into(),
        json!({
            "enabled": f.b("paypal_enabled"),
            "client_id": f.s("paypal_client_id"),
            "client_secret": keep_secret(&f, "paypal_client_secret", &op, "client_secret"),
            "sandbox": f.b("paypal_sandbox"),
            "webhook_id": f.s("paypal_webhook_id"),
        }),
    );
    new.insert("bank".into(), json!({"enabled": f.b("bank_enabled"), "instructions": f.raw("bank_instructions").trim()}));
    new.insert(
        "credit".into(),
        json!({
            "enabled": f.b("credit_enabled"),
            "min": min.map(|d| format!("{d:.2}")).unwrap_or_default(),
            "max": max.map(|d| format!("{d:.2}")).unwrap_or_default(),
        }),
    );
    settings::set(&state.db, "payments", Value::Object(new)).await?;
    ctx.log(&state, "admin.settings.payments", json!({})).await;
    ctx.flash(&state, "success", "Moyens de paiement enregistrés.").await;
    Ok(redirect("payments"))
}

async fn save_mail(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Form(f): Form<Vec<(String, String)>>) -> AppResult<Response> {
    let f = Fm(f);
    let old = settings::get(&state.db, "mail").await;
    let port = match f.s("port").parse::<u16>() {
        Ok(p) if p > 0 => p,
        _ => {
            ctx.flash(&state, "error", "Port SMTP invalide.").await;
            return Ok(redirect("mail"));
        }
    };
    let tls = match f.s("tls").as_str() {
        t @ ("none" | "starttls" | "tls") => t.to_string(),
        _ => "starttls".into(),
    };
    let from = f.s("from");
    if !from.contains('@') {
        ctx.flash(&state, "error", "Adresse d'expédition invalide.").await;
        return Ok(redirect("mail"));
    }
    if f.b("enabled") && f.s("host").is_empty() {
        ctx.flash(&state, "error", "Indiquez le serveur SMTP pour activer l'envoi d'e-mails.").await;
        return Ok(redirect("mail"));
    }
    settings::merge(
        &state.db,
        "mail",
        json!({
            "enabled": f.b("enabled"),
            "host": f.s("host"),
            "port": port,
            "username": f.s("username"),
            "password": keep_secret(&f, "password", &old, "password"),
            "from": from,
            "from_name": f.s("from_name"),
            "tls": tls,
        }),
    )
    .await?;
    ctx.log(&state, "admin.settings.mail", json!({})).await;
    ctx.flash(&state, "success", "Configuration e-mail enregistrée.").await;
    Ok(redirect("mail"))
}

async fn test_mail(State(state): State<AppState>, AdminUser(admin, ctx): AdminUser, Form(f): Form<Vec<(String, String)>>) -> AppResult<Response> {
    let f = Fm(f);
    let to = if f.s("to").is_empty() { admin.email.clone() } else { f.s("to") };
    if !to.contains('@') {
        ctx.flash(&state, "error", "Adresse de destination invalide.").await;
        return Ok(redirect("mail"));
    }
    let site = settings::general_str(&state.db, "site_name", "Oxibill").await;
    let html = format!(
        "<p>Bonjour,</p><p>Cet e-mail de test confirme que l'envoi SMTP de <strong>{}</strong> fonctionne.</p><p>— {}</p>",
        crate::error::html_escape(&site),
        crate::error::html_escape(&site)
    );
    let r = tokio::time::timeout(
        std::time::Duration::from_secs(40),
        crate::mail::send_raw(&state, &to, &format!("[{site}] E-mail de test"), &html),
    )
    .await
    .unwrap_or_else(|_| Err(anyhow::anyhow!("délai dépassé (40 s)")));
    match r {
        Ok(()) => ctx.flash(&state, "success", format!("E-mail de test envoyé à {to}.")).await,
        Err(e) => ctx.flash(&state, "error", format!("Échec de l'envoi : {e:#}")).await,
    }
    Ok(redirect("mail"))
}

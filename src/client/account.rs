//! Espace client : tableau de bord, profil, sécurité (mdp, 2FA), clés API. (agent auth)
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::auth::{self, random_token, AuthUser};
use crate::error::AppResult;
use crate::models::User;
use crate::site::auth_routes::{
    build_totp, countries_json, new_totp_secret, rate_hit, rate_limited, send_verification, valid_country, valid_email,
    verify_totp_once,
};
use crate::state::AppState;
use crate::{settings, theme};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/client", get(dashboard))
        .route("/client/verify/resend", post(resend_verification))
        .route("/client/profile", get(profile_page).post(profile_save))
        .route("/client/profile/email", post(email_change))
        .route("/client/security", get(security_page))
        .route("/client/security/password", post(password_change))
        .route("/client/security/2fa/setup", post(twofa_setup))
        .route("/client/security/2fa/enable", post(twofa_enable))
        .route("/client/security/2fa/cancel", post(twofa_cancel))
        .route("/client/security/2fa/disable", post(twofa_disable))
        .route("/client/security/sessions/revoke-others", post(sessions_revoke_others))
        .route("/client/security/sessions/{hid}/revoke", post(session_revoke))
        .route("/client/api-keys", get(api_keys_page).post(api_key_create))
        .route("/client/api-keys/{id}/delete", post(api_key_delete))
}

fn redirect(to: &str) -> AppResult<Response> {
    Ok(Redirect::to(to).into_response())
}

/// Hash SHA-256 hexadécimal (clés API).
pub fn sha256_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

fn trimmed(s: &str, max: usize) -> String {
    s.trim().chars().take(max).collect()
}

// ---------------------------------------------------------------------------
// Tableau de bord
// ---------------------------------------------------------------------------

async fn dashboard(State(state): State<AppState>, AuthUser(user, ctx): AuthUser) -> AppResult<Response> {
    let uid = user.id;
    let active_services: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM services WHERE user_id=$1 AND status='active'").bind(uid).fetch_one(&state.db).await?;
    let (unpaid_count, unpaid_total): (i64, rust_decimal::Decimal) = sqlx::query_as(
        // Reste à payer réel : total − paiements reçus (mêmes règles que billing::invoice_balance :
        // transactions `completed` et `refunded`, les remboursements étant des montants négatifs).
        "SELECT COUNT(*), COALESCE(SUM(GREATEST(i.total - COALESCE((SELECT SUM(t.amount) FROM transactions t \
           WHERE t.invoice_id = i.id AND t.status IN ('completed','refunded')), 0), 0)), 0)::NUMERIC(12,2) \
         FROM invoices i WHERE i.user_id=$1 AND i.status='unpaid'",
    )
    .bind(uid)
    .fetch_one(&state.db)
    .await?;
    let open_tickets: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM tickets WHERE user_id=$1 AND status <> 'closed'").bind(uid).fetch_one(&state.db).await?;
    let services: Value = sqlx::query_scalar(
        "SELECT COALESCE(json_agg(t), '[]'::json) FROM (\
           SELECT s.id, s.label, s.hostname, s.status, s.price, s.billing_cycle, s.next_due, \
                  COALESCE(p.name, 'Produit supprimé') AS product_name \
           FROM services s LEFT JOIN products p ON p.id = s.product_id \
           WHERE s.user_id=$1 AND s.status NOT IN ('terminated','cancelled') ORDER BY s.created_at DESC LIMIT 5) t",
    )
    .bind(uid)
    .fetch_one(&state.db)
    .await?;
    let invoices: Value = sqlx::query_scalar(
        "SELECT COALESCE(json_agg(t), '[]'::json) FROM (\
           SELECT id, number, status, total, due_date, created_at FROM invoices \
           WHERE user_id=$1 AND status <> 'draft' ORDER BY created_at DESC LIMIT 5) t",
    )
    .bind(uid)
    .fetch_one(&state.db)
    .await?;
    let tickets: Value = sqlx::query_scalar(
        "SELECT COALESCE(json_agg(t), '[]'::json) FROM (\
           SELECT id, subject, status, updated_at FROM tickets \
           WHERE user_id=$1 AND status <> 'closed' ORDER BY updated_at DESC LIMIT 5) t",
    )
    .bind(uid)
    .fetch_one(&state.db)
    .await?;
    let theme_cfg = settings::get(&state.db, "theme").await;
    let show_ann = theme_cfg.get("show_announcements").map(|_| crate::models::cfg_bool(&theme_cfg, "show_announcements")).unwrap_or(true);
    let announcements: Value = if show_ann {
        sqlx::query_scalar(
            "SELECT COALESCE(json_agg(t), '[]'::json) FROM (\
               SELECT id, title, body, created_at FROM announcements WHERE published ORDER BY created_at DESC LIMIT 3) t",
        )
        .fetch_one(&state.db)
        .await?
    } else {
        json!([])
    };
    let mut c = tera::Context::new();
    c.insert("stats", &json!({
        "active_services": active_services,
        "unpaid_count": unpaid_count,
        "unpaid_total": unpaid_total,
        "open_tickets": open_tickets,
        "credit": user.credit,
    }));
    c.insert("services", &services);
    c.insert("invoices", &invoices);
    c.insert("tickets", &tickets);
    c.insert("announcements", &announcements);
    c.insert("show_announcements", &show_ann);
    c.insert("email_verified", &user.email_verified);
    theme::render(&state, &ctx, "client/dashboard.html", c).await
}

async fn resend_verification(State(state): State<AppState>, AuthUser(user, ctx): AuthUser) -> AppResult<Response> {
    if user.email_verified {
        ctx.flash(&state, "info", "Votre adresse e-mail est déjà vérifiée.").await;
        return redirect("/client");
    }
    let key = format!("verify-resend|{}", user.id);
    if let Some(msg) = rate_limited(&key, 3) {
        ctx.flash(&state, "error", msg).await;
        return redirect("/client");
    }
    rate_hit(&key);
    send_verification(&state, &user, "email_verify").await?;
    ctx.flash(&state, "success", format!("Un nouveau lien de vérification a été envoyé à {}.", user.email)).await;
    redirect("/client")
}

// ---------------------------------------------------------------------------
// Profil
// ---------------------------------------------------------------------------

#[derive(Deserialize, serde::Serialize, Default)]
struct ProfileForm {
    #[serde(default)]
    first_name: String,
    #[serde(default)]
    last_name: String,
    #[serde(default)]
    company: String,
    #[serde(default)]
    address: String,
    #[serde(default)]
    city: String,
    #[serde(default)]
    zip: String,
    #[serde(default)]
    country: String,
    #[serde(default)]
    phone: String,
    #[serde(default)]
    vat_number: String,
}

async fn render_profile(state: &AppState, ctx: &auth::Ctx, user: &User, form: Value, errors: Vec<String>) -> AppResult<Response> {
    let mut c = tera::Context::new();
    c.insert("form", &form);
    c.insert("errors", &errors);
    c.insert("countries", &countries_json());
    c.insert("account", user);
    theme::render(state, ctx, "client/profile.html", c).await
}

async fn profile_page(State(state): State<AppState>, AuthUser(user, ctx): AuthUser) -> AppResult<Response> {
    let form = serde_json::to_value(&user).unwrap_or_default();
    render_profile(&state, &ctx, &user, form, vec![]).await
}

async fn profile_save(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Form(f): Form<ProfileForm>) -> AppResult<Response> {
    let f = ProfileForm {
        first_name: trimmed(&f.first_name, 100),
        last_name: trimmed(&f.last_name, 100),
        company: trimmed(&f.company, 150),
        address: trimmed(&f.address, 255),
        city: trimmed(&f.city, 100),
        zip: trimmed(&f.zip, 20),
        country: f.country.trim().to_uppercase(),
        phone: trimmed(&f.phone, 40),
        vat_number: trimmed(&f.vat_number, 40).to_uppercase().replace(' ', ""),
    };
    let mut errors = vec![];
    if f.first_name.is_empty() {
        errors.push("Le prénom est obligatoire.".to_string());
    }
    if f.last_name.is_empty() {
        errors.push("Le nom est obligatoire.".to_string());
    }
    if !valid_country(&f.country) {
        errors.push("Pays invalide.".to_string());
    }
    if !f.phone.is_empty() && !f.phone.chars().all(|c| c.is_ascii_digit() || " +-.()".contains(c)) {
        errors.push("Numéro de téléphone invalide.".to_string());
    }
    if !f.vat_number.is_empty() && !f.vat_number.chars().all(|c| c.is_ascii_alphanumeric()) {
        errors.push("Numéro de TVA invalide.".to_string());
    }
    if !errors.is_empty() {
        let mut form = serde_json::to_value(&f).unwrap_or_default();
        form["email"] = json!(user.email);
        return render_profile(&state, &ctx, &user, form, errors).await;
    }
    sqlx::query(
        "UPDATE users SET first_name=$2, last_name=$3, company=$4, address=$5, city=$6, zip=$7, country=$8, phone=$9, \
         vat_number=$10, updated_at=now() WHERE id=$1",
    )
    .bind(user.id)
    .bind(&f.first_name)
    .bind(&f.last_name)
    .bind(&f.company)
    .bind(&f.address)
    .bind(&f.city)
    .bind(&f.zip)
    .bind(&f.country)
    .bind(&f.phone)
    .bind(&f.vat_number)
    .execute(&state.db)
    .await?;
    ctx.log(&state, "account.profile_updated", json!({})).await;
    ctx.flash(&state, "success", "Profil mis à jour.").await;
    redirect("/client/profile")
}

#[derive(Deserialize)]
struct EmailChangeForm {
    #[serde(default)]
    new_email: String,
    #[serde(default)]
    password: String,
}

async fn email_change(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Form(f): Form<EmailChangeForm>) -> AppResult<Response> {
    let email = f.new_email.trim().to_lowercase();
    let key = format!("pwcheck|{}", user.id);
    if let Some(msg) = rate_limited(&key, 10) {
        ctx.flash(&state, "error", msg).await;
        return redirect("/client/profile");
    }
    if !auth::verify_password(&f.password, &user.password_hash) {
        rate_hit(&key);
        ctx.flash(&state, "error", "Mot de passe incorrect : l'adresse e-mail n'a pas été modifiée.").await;
        return redirect("/client/profile");
    }
    if !valid_email(&email) {
        ctx.flash(&state, "error", "Adresse e-mail invalide.").await;
        return redirect("/client/profile");
    }
    if email == user.email {
        ctx.flash(&state, "info", "C'est déjà votre adresse actuelle.").await;
        return redirect("/client/profile");
    }
    let taken: Option<i64> = sqlx::query_scalar("SELECT id FROM users WHERE email=$1").bind(&email).fetch_optional(&state.db).await?;
    if taken.is_some() {
        ctx.flash(&state, "error", "Cette adresse e-mail est déjà utilisée par un autre compte.").await;
        return redirect("/client/profile");
    }
    let updated = sqlx::query_as::<_, User>(
        "UPDATE users SET email=$2, email_verified=FALSE, updated_at=now() WHERE id=$1 RETURNING *",
    )
    .bind(user.id)
    .bind(&email)
    .fetch_one(&state.db)
    .await;
    let updated = match updated {
        Ok(u) => u,
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
            ctx.flash(&state, "error", "Cette adresse e-mail est déjà utilisée par un autre compte.").await;
            return redirect("/client/profile");
        }
        Err(e) => return Err(e.into()),
    };
    ctx.log(&state, "account.email_changed", json!({"old": user.email, "new": email})).await;
    send_verification(&state, &updated, "email_verify").await?;
    ctx.flash(&state, "success", format!("Adresse e-mail modifiée. Un lien de vérification a été envoyé à {email}.")).await;
    redirect("/client/profile")
}

// ---------------------------------------------------------------------------
// Sécurité
// ---------------------------------------------------------------------------

async fn security_page(State(state): State<AppState>, AuthUser(user, ctx): AuthUser) -> AppResult<Response> {
    let has_2fa = user.totp_secret.as_deref().map(|s| !s.is_empty()).unwrap_or(false);
    let mut setup: Option<Value> = None;
    if !has_2fa {
        if let Some(secret) = ctx.get_data("totp_setup").and_then(|v| v.as_str()) {
            let site_name = settings::general_str(&state.db, "site_name", "Oxibill").await;
            if let Some(t) = build_totp(secret, &user.email, &site_name) {
                // Secret groupé par 4 caractères pour la saisie manuelle.
                let grouped = secret
                    .chars()
                    .collect::<Vec<_>>()
                    .chunks(4)
                    .map(|c| c.iter().collect::<String>())
                    .collect::<Vec<_>>()
                    .join(" ");
                setup = Some(json!({"secret": grouped, "url": t.get_url()}));
            }
        }
    }
    let sessions: Value = sqlx::query_scalar(
        "SELECT COALESCE(json_agg(t), '[]'::json) FROM (\
           SELECT left(encode(sha256(convert_to(id,'UTF8')),'hex'),24) AS hid, ip, user_agent, created_at, expires_at, \
                  (id = $2) AS current \
           FROM sessions WHERE user_id=$1 AND expires_at > now() AND pending_2fa = FALSE \
           ORDER BY (id = $2) DESC, created_at DESC) t",
    )
    .bind(user.id)
    .bind(&ctx.session_id)
    .fetch_one(&state.db)
    .await?;
    let mut c = tera::Context::new();
    c.insert("has_2fa", &has_2fa);
    c.insert("setup", &setup);
    c.insert("sessions", &sessions);
    theme::render(&state, &ctx, "client/security.html", c).await
}

#[derive(Deserialize)]
struct PasswordForm {
    #[serde(default)]
    current_password: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    password_confirm: String,
}

async fn password_change(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Form(f): Form<PasswordForm>) -> AppResult<Response> {
    let key = format!("pwcheck|{}", user.id);
    if let Some(msg) = rate_limited(&key, 10) {
        ctx.flash(&state, "error", msg).await;
        return redirect("/client/security");
    }
    if !auth::verify_password(&f.current_password, &user.password_hash) {
        rate_hit(&key);
        ctx.flash(&state, "error", "Mot de passe actuel incorrect.").await;
        return redirect("/client/security");
    }
    if f.password.chars().count() < 8 {
        ctx.flash(&state, "error", "Le nouveau mot de passe doit contenir au moins 8 caractères.").await;
        return redirect("/client/security");
    }
    if f.password.len() > 256 {
        ctx.flash(&state, "error", "Le nouveau mot de passe est trop long.").await;
        return redirect("/client/security");
    }
    if f.password != f.password_confirm {
        ctx.flash(&state, "error", "Les deux mots de passe ne correspondent pas.").await;
        return redirect("/client/security");
    }
    let hash = auth::hash_password(&f.password)?;
    sqlx::query("UPDATE users SET password_hash=$2, updated_at=now() WHERE id=$1").bind(user.id).bind(&hash).execute(&state.db).await?;
    // Les autres sessions sont déconnectées.
    sqlx::query("DELETE FROM sessions WHERE user_id=$1 AND id <> $2").bind(user.id).bind(&ctx.session_id).execute(&state.db).await?;
    sqlx::query("DELETE FROM tokens WHERE user_id=$1 AND kind='password_reset'").bind(user.id).execute(&state.db).await?;
    ctx.log(&state, "account.password_changed", json!({})).await;
    ctx.flash(&state, "success", "Mot de passe modifié. Vos autres sessions ont été déconnectées.").await;
    redirect("/client/security")
}

async fn twofa_setup(State(state): State<AppState>, AuthUser(user, ctx): AuthUser) -> AppResult<Response> {
    if user.totp_secret.as_deref().map(|s| !s.is_empty()).unwrap_or(false) {
        ctx.flash(&state, "info", "La double authentification est déjà active.").await;
        return redirect("/client/security");
    }
    ctx.set_data(&state, "totp_setup", json!(new_totp_secret())).await?;
    redirect("/client/security#2fa")
}

#[derive(Deserialize)]
struct CodeForm {
    #[serde(default)]
    code: String,
}

async fn twofa_enable(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Form(f): Form<CodeForm>) -> AppResult<Response> {
    if user.totp_secret.as_deref().map(|s| !s.is_empty()).unwrap_or(false) {
        ctx.flash(&state, "info", "La double authentification est déjà active.").await;
        return redirect("/client/security");
    }
    let Some(secret) = ctx.get_data("totp_setup").and_then(|v| v.as_str()).map(String::from) else {
        ctx.flash(&state, "error", "Aucune configuration en cours. Recommencez l'activation.").await;
        return redirect("/client/security");
    };
    let key = format!("2fa-setup|{}", user.id);
    if let Some(msg) = rate_limited(&key, 10) {
        ctx.flash(&state, "error", msg).await;
        return redirect("/client/security#2fa");
    }
    if !verify_totp_once(user.id, &secret, &f.code) {
        rate_hit(&key);
        ctx.flash(&state, "error", "Code invalide. Vérifiez l'heure de votre téléphone et réessayez.").await;
        return redirect("/client/security#2fa");
    }
    sqlx::query("UPDATE users SET totp_secret=$2, updated_at=now() WHERE id=$1").bind(user.id).bind(&secret).execute(&state.db).await?;
    sqlx::query("UPDATE sessions SET data = data - 'totp_setup' WHERE id=$1").bind(&ctx.session_id).execute(&state.db).await?;
    ctx.log(&state, "account.2fa_enabled", json!({})).await;
    ctx.flash(&state, "success", "Double authentification activée. Elle vous sera demandée à chaque connexion.").await;
    redirect("/client/security")
}

async fn twofa_cancel(State(state): State<AppState>, AuthUser(_user, ctx): AuthUser) -> AppResult<Response> {
    sqlx::query("UPDATE sessions SET data = data - 'totp_setup' WHERE id=$1").bind(&ctx.session_id).execute(&state.db).await?;
    ctx.flash(&state, "info", "Activation de la double authentification annulée.").await;
    redirect("/client/security")
}

#[derive(Deserialize)]
struct PasswordOnly {
    #[serde(default)]
    password: String,
}

async fn twofa_disable(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Form(f): Form<PasswordOnly>) -> AppResult<Response> {
    let key = format!("pwcheck|{}", user.id);
    if let Some(msg) = rate_limited(&key, 10) {
        ctx.flash(&state, "error", msg).await;
        return redirect("/client/security");
    }
    if !auth::verify_password(&f.password, &user.password_hash) {
        rate_hit(&key);
        ctx.flash(&state, "error", "Mot de passe incorrect : la double authentification reste active.").await;
        return redirect("/client/security");
    }
    sqlx::query("UPDATE users SET totp_secret=NULL, updated_at=now() WHERE id=$1").bind(user.id).execute(&state.db).await?;
    ctx.log(&state, "account.2fa_disabled", json!({})).await;
    ctx.flash(&state, "success", "Double authentification désactivée.").await;
    redirect("/client/security")
}

async fn session_revoke(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Path(hid): Path<String>) -> AppResult<Response> {
    if hid.len() != 24 || !hid.chars().all(|c| c.is_ascii_hexdigit()) {
        ctx.flash(&state, "error", "Session introuvable.").await;
        return redirect("/client/security");
    }
    let r = sqlx::query(
        "DELETE FROM sessions WHERE user_id=$1 AND id <> $2 AND left(encode(sha256(convert_to(id,'UTF8')),'hex'),24) = $3",
    )
    .bind(user.id)
    .bind(&ctx.session_id)
    .bind(hid.to_lowercase())
    .execute(&state.db)
    .await?;
    if r.rows_affected() > 0 {
        ctx.log(&state, "account.session_revoked", json!({})).await;
        ctx.flash(&state, "success", "Session révoquée.").await;
    } else {
        ctx.flash(&state, "error", "Session introuvable (ou session actuelle : utilisez « Déconnexion »).").await;
    }
    redirect("/client/security")
}

async fn sessions_revoke_others(State(state): State<AppState>, AuthUser(user, ctx): AuthUser) -> AppResult<Response> {
    let r = sqlx::query("DELETE FROM sessions WHERE user_id=$1 AND id <> $2").bind(user.id).bind(&ctx.session_id).execute(&state.db).await?;
    ctx.log(&state, "account.sessions_revoked", json!({"count": r.rows_affected()})).await;
    ctx.flash(&state, "success", format!("{} autre(s) session(s) déconnectée(s).", r.rows_affected())).await;
    redirect("/client/security")
}

// ---------------------------------------------------------------------------
// Clés API
// ---------------------------------------------------------------------------

const MAX_API_KEYS: i64 = 25;

async fn api_keys_page(State(state): State<AppState>, AuthUser(user, ctx): AuthUser) -> AppResult<Response> {
    let keys: Value = sqlx::query_scalar(
        "SELECT COALESCE(json_agg(t), '[]'::json) FROM (\
           SELECT id, name, last_used_at, created_at FROM api_keys WHERE user_id=$1 ORDER BY created_at DESC) t",
    )
    .bind(user.id)
    .fetch_one(&state.db)
    .await?;
    // Clé fraîchement créée : affichée une seule fois puis retirée de la session.
    let new_key = ctx.get_data("new_api_key").cloned().filter(|v| v.is_object());
    if new_key.is_some() {
        sqlx::query("UPDATE sessions SET data = data - 'new_api_key' WHERE id=$1").bind(&ctx.session_id).execute(&state.db).await?;
    }
    let mut c = tera::Context::new();
    c.insert("keys", &keys);
    c.insert("new_key", &new_key);
    c.insert("max_keys", &MAX_API_KEYS);
    theme::render(&state, &ctx, "client/api_keys.html", c).await
}

#[derive(Deserialize)]
struct ApiKeyForm {
    #[serde(default)]
    name: String,
}

async fn api_key_create(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Form(f): Form<ApiKeyForm>) -> AppResult<Response> {
    let name = trimmed(&f.name, 100);
    if name.is_empty() {
        ctx.flash(&state, "error", "Donnez un nom à la clé (ex. « Script de sauvegarde »).").await;
        return redirect("/client/api-keys");
    }
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM api_keys WHERE user_id=$1").bind(user.id).fetch_one(&state.db).await?;
    if count >= MAX_API_KEYS {
        ctx.flash(&state, "error", format!("Limite de {MAX_API_KEYS} clés atteinte. Supprimez-en une avant d'en créer une nouvelle.")).await;
        return redirect("/client/api-keys");
    }
    let key = format!("oxi_{}", random_token(40));
    sqlx::query("INSERT INTO api_keys (user_id, name, key_hash) VALUES ($1,$2,$3)")
        .bind(user.id)
        .bind(&name)
        .bind(sha256_hex(&key))
        .execute(&state.db)
        .await?;
    ctx.set_data(&state, "new_api_key", json!({"name": name, "key": key})).await?;
    ctx.log(&state, "account.api_key_created", json!({"name": name})).await;
    ctx.flash(&state, "success", "Clé API créée. Copiez-la maintenant : elle ne sera plus affichée.").await;
    redirect("/client/api-keys")
}

async fn api_key_delete(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Path(id): Path<i64>) -> AppResult<Response> {
    let r = sqlx::query("DELETE FROM api_keys WHERE id=$1 AND user_id=$2").bind(id).bind(user.id).execute(&state.db).await?;
    if r.rows_affected() > 0 {
        ctx.log(&state, "account.api_key_deleted", json!({"id": id})).await;
        ctx.flash(&state, "success", "Clé API supprimée.").await;
    } else {
        ctx.flash(&state, "error", "Clé introuvable.").await;
    }
    redirect("/client/api-keys")
}

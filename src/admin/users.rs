//! Admin — utilisateurs : liste, fiche, création/édition, rôle, verrouillage, 2FA,
//! mot de passe, connexion en tant que, suppression. (agent admin)
use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use serde_json::json;

use super::dashboard::{json_fetch, json_qb, page_of, pager, rows_by, Fm, PER_PAGE};
use crate::auth::{self, AdminUser};
use crate::error::{AppError, AppResult};
use crate::models::User;
use crate::state::AppState;
use crate::theme;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/users", get(list).post(create))
        .route("/users/new", get(new_form))
        .route("/users/{id}", get(show).post(update))
        .route("/users/{id}/edit", get(edit_form))
        .route("/users/{id}/notes", post(save_notes))
        .route("/users/{id}/role", post(set_role))
        .route("/users/{id}/lock", post(toggle_lock))
        .route("/users/{id}/disable-2fa", post(disable_2fa))
        .route("/users/{id}/reset-password", post(reset_password))
        .route("/users/{id}/verify-email", post(verify_email))
        .route("/users/{id}/impersonate", post(impersonate))
        .route("/users/{id}/delete", post(delete))
}

fn back(id: i64) -> Response {
    Redirect::to(&format!("/admin/users/{id}")).into_response()
}

async fn load_user(state: &AppState, id: i64) -> AppResult<User> {
    sqlx::query_as::<_, User>("SELECT * FROM users WHERE id=$1")
        .bind(id)
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)
}

fn valid_email(e: &str) -> bool {
    let Some((local, domain)) = e.split_once('@') else { return false };
    !local.is_empty() && domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.') && !e.contains(char::is_whitespace)
}

// ---------------------------------------------------------------- liste

async fn list(
    State(state): State<AppState>,
    AdminUser(_a, ctx): AdminUser,
    Query(q): Query<HashMap<String, String>>,
) -> AppResult<Response> {
    let page = page_of(&q);
    let search = q.get("q").map(|s| s.trim().to_string()).unwrap_or_default();
    let role = q.get("role").cloned().unwrap_or_default();
    let status = q.get("status").cloned().unwrap_or_default();

    let filters = |qb: &mut sqlx::QueryBuilder<'_, sqlx::Postgres>| {
        qb.push(" WHERE TRUE");
        if !search.is_empty() {
            let like = format!("%{}%", search.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"));
            qb.push(" AND (u.email ILIKE ").push_bind(like.clone());
            qb.push(" OR u.first_name ILIKE ").push_bind(like.clone());
            qb.push(" OR u.last_name ILIKE ").push_bind(like.clone());
            qb.push(" OR (u.first_name || ' ' || u.last_name) ILIKE ").push_bind(like.clone());
            qb.push(" OR u.company ILIKE ").push_bind(like);
            if let Ok(id) = search.trim_start_matches('#').parse::<i64>() {
                qb.push(" OR u.id = ").push_bind(id);
            }
            qb.push(")");
        }
        if role == "admin" || role == "client" {
            qb.push(" AND u.role = ").push_bind(role.clone());
        }
        match status.as_str() {
            "locked" => {
                qb.push(" AND u.locked");
            }
            "active" => {
                qb.push(" AND NOT u.locked");
            }
            _ => {}
        }
    };

    let mut cq = sqlx::QueryBuilder::new("SELECT COUNT(*) FROM users u");
    filters(&mut cq);
    let total: i64 = cq.build_query_scalar().fetch_one(&state.db).await?;

    let mut qb = json_qb();
    qb.push(
        "SELECT u.id, u.email, u.first_name, u.last_name, u.company, u.role, u.locked, u.credit, u.created_at, \
                (u.totp_secret IS NOT NULL) AS has_2fa, \
                (SELECT COUNT(*) FROM services s WHERE s.user_id = u.id AND s.status IN ('active','suspended','provisioning','pending')) AS services, \
                (SELECT COALESCE(SUM(GREATEST(i.total - (SELECT COALESCE(SUM(t.amount),0) FROM transactions t WHERE t.invoice_id = i.id AND t.status IN ('completed','refunded')), 0)), 0) FROM invoices i WHERE i.user_id = u.id AND i.status = 'unpaid') AS unpaid \
         FROM users u",
    );
    filters(&mut qb);
    qb.push(" ORDER BY u.id DESC LIMIT ").push_bind(PER_PAGE).push(" OFFSET ").push_bind((page - 1) * PER_PAGE);
    let users = json_fetch(qb, &state.db).await?;

    let mut c = tera::Context::new();
    c.insert("users", &users);
    c.insert("q", &search);
    c.insert("role", &role);
    c.insert("status", &status);
    c.insert("pager", &pager("/admin/users", &q, page, total));
    theme::render(&state, &ctx, "admin/users.html", c).await
}

// ---------------------------------------------------------------- création / édition

async fn new_form(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser) -> AppResult<Response> {
    let mut c = tera::Context::new();
    c.insert("u", &json!({"country": "FR", "role": "client", "language": "fr", "email_verified": true}));
    c.insert("is_new", &true);
    theme::render(&state, &ctx, "admin/users_form.html", c).await
}

async fn edit_form(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    let u = load_user(&state, id).await?;
    let mut c = tera::Context::new();
    c.insert("u", &u);
    c.insert("is_new", &false);
    theme::render(&state, &ctx, "admin/users_form.html", c).await
}

/// Champs de profil communs à la création et à l'édition.
struct Profile {
    email: String,
    first_name: String,
    last_name: String,
    company: String,
    address: String,
    city: String,
    zip: String,
    country: String,
    phone: String,
    vat_number: String,
    language: String,
    email_verified: bool,
}

fn read_profile(f: &Fm) -> Result<Profile, String> {
    let email = f.s("email").to_lowercase();
    if !valid_email(&email) {
        return Err("Adresse e-mail invalide.".into());
    }
    let country = f.s("country").to_uppercase();
    let p = Profile {
        email,
        first_name: f.s("first_name"),
        last_name: f.s("last_name"),
        company: f.s("company"),
        address: f.s("address"),
        city: f.s("city"),
        zip: f.s("zip"),
        country: if country.len() == 2 { country } else { "FR".into() },
        phone: f.s("phone"),
        vat_number: f.s("vat_number"),
        language: if f.s("language").is_empty() { "fr".into() } else { f.s("language") },
        email_verified: f.b("email_verified"),
    };
    for (v, label) in [(&p.first_name, "Prénom"), (&p.last_name, "Nom"), (&p.company, "Société")] {
        if v.chars().count() > 120 {
            return Err(format!("{label} : 120 caractères maximum."));
        }
    }
    Ok(p)
}

async fn email_taken(state: &AppState, email: &str, except: i64) -> AppResult<bool> {
    Ok(sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM users WHERE email=$1 AND id<>$2)")
        .bind(email)
        .bind(except)
        .fetch_one(&state.db)
        .await?)
}

async fn create(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Form(f): Form<Vec<(String, String)>>) -> AppResult<Response> {
    let f = Fm(f);
    let p = match read_profile(&f) {
        Ok(p) => p,
        Err(e) => {
            ctx.flash(&state, "error", e).await;
            return Ok(Redirect::to("/admin/users/new").into_response());
        }
    };
    if email_taken(&state, &p.email, 0).await? {
        ctx.flash(&state, "error", "Un compte existe déjà avec cette adresse e-mail.").await;
        return Ok(Redirect::to("/admin/users/new").into_response());
    }
    let mut password = f.s("password");
    let generated = password.is_empty();
    if generated {
        password = crate::crypto::random_password(14);
    } else if password.chars().count() < 8 {
        ctx.flash(&state, "error", "Le mot de passe doit contenir au moins 8 caractères.").await;
        return Ok(Redirect::to("/admin/users/new").into_response());
    }
    let role = if f.s("role") == "admin" { "admin" } else { "client" };
    let hash = auth::hash_password(&password)?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO users (email, password_hash, first_name, last_name, company, address, city, zip, country, phone, \
                            vat_number, role, email_verified, language) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14) RETURNING id",
    )
    .bind(&p.email)
    .bind(hash)
    .bind(&p.first_name)
    .bind(&p.last_name)
    .bind(&p.company)
    .bind(&p.address)
    .bind(&p.city)
    .bind(&p.zip)
    .bind(&p.country)
    .bind(&p.phone)
    .bind(&p.vat_number)
    .bind(role)
    .bind(p.email_verified)
    .bind(&p.language)
    .fetch_one(&state.db)
    .await?;
    ctx.log(&state, "admin.user.create", json!({"user_id": id, "email": p.email, "role": role})).await;
    if f.b("send_welcome") {
        let name = format!("{} {}", p.first_name, p.last_name).trim().to_string();
        crate::mail::send_template(
            &state,
            &p.email,
            "welcome",
            json!({"user": {"id": id, "email": p.email, "first_name": p.first_name, "last_name": p.last_name, "name": name}}),
        );
    }
    if generated {
        ctx.flash(&state, "success", format!("Compte créé. Mot de passe généré : {password} (notez-le, il ne sera plus affiché)."))
            .await;
    } else {
        ctx.flash(&state, "success", "Compte créé.").await;
    }
    Ok(back(id))
}

async fn update(
    State(state): State<AppState>,
    AdminUser(_a, ctx): AdminUser,
    Path(id): Path<i64>,
    Form(f): Form<Vec<(String, String)>>,
) -> AppResult<Response> {
    let f = Fm(f);
    let u = load_user(&state, id).await?;
    let p = match read_profile(&f) {
        Ok(p) => p,
        Err(e) => {
            ctx.flash(&state, "error", e).await;
            return Ok(Redirect::to(&format!("/admin/users/{id}/edit")).into_response());
        }
    };
    if email_taken(&state, &p.email, id).await? {
        ctx.flash(&state, "error", "Cette adresse e-mail est déjà utilisée par un autre compte.").await;
        return Ok(Redirect::to(&format!("/admin/users/{id}/edit")).into_response());
    }
    sqlx::query(
        "UPDATE users SET email=$2, first_name=$3, last_name=$4, company=$5, address=$6, city=$7, zip=$8, country=$9, \
                phone=$10, vat_number=$11, language=$12, email_verified=$13, updated_at=now() WHERE id=$1",
    )
    .bind(id)
    .bind(&p.email)
    .bind(&p.first_name)
    .bind(&p.last_name)
    .bind(&p.company)
    .bind(&p.address)
    .bind(&p.city)
    .bind(&p.zip)
    .bind(&p.country)
    .bind(&p.phone)
    .bind(&p.vat_number)
    .bind(&p.language)
    .bind(p.email_verified)
    .execute(&state.db)
    .await?;
    ctx.log(&state, "admin.user.update", json!({"user_id": id, "email": p.email, "old_email": u.email})).await;
    ctx.flash(&state, "success", "Profil mis à jour.").await;
    Ok(back(id))
}

// ---------------------------------------------------------------- fiche

async fn show(State(state): State<AppState>, AdminUser(admin, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    let u = load_user(&state, id).await?;
    let db = &state.db;
    let services = rows_by(
        db,
        "SELECT s.id, s.status, COALESCE(NULLIF(s.label, ''), p.name, 'Service #' || s.id) AS label, s.hostname, s.price, \
                s.billing_cycle, s.next_due, p.name AS product, sv.name AS server \
         FROM services s LEFT JOIN products p ON p.id = s.product_id LEFT JOIN servers sv ON sv.id = s.server_id \
         WHERE s.user_id = $1 ORDER BY s.id DESC",
        id,
    )
    .await?;
    let invoices = rows_by(
        db,
        "SELECT id, number, status, total, due_date, paid_at, created_at FROM invoices WHERE user_id=$1 ORDER BY id DESC LIMIT 100",
        id,
    )
    .await?;
    let tickets = rows_by(
        db,
        "SELECT id, subject, status, priority, department, updated_at FROM tickets WHERE user_id=$1 ORDER BY updated_at DESC LIMIT 100",
        id,
    )
    .await?;
    let transactions = rows_by(
        db,
        "SELECT t.id, t.gateway, t.external_id, t.amount, t.currency, t.status, t.created_at, t.invoice_id, i.number AS invoice_number \
         FROM transactions t LEFT JOIN invoices i ON i.id = t.invoice_id WHERE t.user_id=$1 ORDER BY t.id DESC LIMIT 100",
        id,
    )
    .await?;
    let activity = rows_by(
        db,
        "SELECT action, details, ip, created_at FROM activity_log WHERE user_id=$1 ORDER BY id DESC LIMIT 20",
        id,
    )
    .await?;
    let (paid_total, unpaid_total, sessions): (rust_decimal::Decimal, rust_decimal::Decimal, i64) = sqlx::query_as(
        "SELECT (SELECT COALESCE(SUM(total),0) FROM invoices WHERE user_id=$1 AND status='paid'), \
                (SELECT COALESCE(SUM(GREATEST(i.total - (SELECT COALESCE(SUM(t.amount),0) FROM transactions t WHERE t.invoice_id = i.id AND t.status IN ('completed','refunded')), 0)),0) FROM invoices i WHERE i.user_id=$1 AND i.status='unpaid'), \
                (SELECT COUNT(*) FROM sessions WHERE user_id=$1 AND expires_at > now())",
    )
    .bind(id)
    .fetch_one(db)
    .await?;

    let mut c = tera::Context::new();
    c.insert("u", &u);
    c.insert("full_name", &u.full_name());
    c.insert("has_2fa", &u.totp_secret.is_some());
    c.insert("is_self", &(admin.id == u.id));
    c.insert("services", &services);
    c.insert("invoices", &invoices);
    c.insert("tickets", &tickets);
    c.insert("transactions", &transactions);
    c.insert("activity", &activity);
    c.insert("totals", &json!({"paid": paid_total, "unpaid": unpaid_total, "has_unpaid": unpaid_total > rust_decimal::Decimal::ZERO, "sessions": sessions}));
    theme::render(&state, &ctx, "admin/users_show.html", c).await
}

// ---------------------------------------------------------------- actions

async fn save_notes(
    State(state): State<AppState>,
    AdminUser(_a, ctx): AdminUser,
    Path(id): Path<i64>,
    Form(f): Form<Vec<(String, String)>>,
) -> AppResult<Response> {
    let f = Fm(f);
    load_user(&state, id).await?;
    sqlx::query("UPDATE users SET notes=$2, updated_at=now() WHERE id=$1")
        .bind(id)
        .bind(f.raw("notes").trim())
        .execute(&state.db)
        .await?;
    ctx.flash(&state, "success", "Notes enregistrées.").await;
    Ok(Redirect::to(&format!("/admin/users/{id}#notes")).into_response())
}

async fn set_role(
    State(state): State<AppState>,
    AdminUser(admin, ctx): AdminUser,
    Path(id): Path<i64>,
    Form(f): Form<Vec<(String, String)>>,
) -> AppResult<Response> {
    let f = Fm(f);
    let u = load_user(&state, id).await?;
    let role = match f.s("role").as_str() {
        "admin" => "admin",
        "client" => "client",
        _ => return Err(AppError::bad("Rôle inconnu")),
    };
    if admin.id == id && role != "admin" {
        ctx.flash(&state, "error", "Vous ne pouvez pas retirer vos propres droits d'administrateur.").await;
        return Ok(back(id));
    }
    sqlx::query("UPDATE users SET role=$2, updated_at=now() WHERE id=$1").bind(id).bind(role).execute(&state.db).await?;
    ctx.log(&state, "admin.user.role", json!({"user_id": id, "from": u.role, "to": role})).await;
    ctx.flash(&state, "success", if role == "admin" { "Le compte est désormais administrateur." } else { "Le compte est désormais client." }).await;
    Ok(back(id))
}

async fn toggle_lock(State(state): State<AppState>, AdminUser(admin, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    let u = load_user(&state, id).await?;
    if admin.id == id {
        ctx.flash(&state, "error", "Vous ne pouvez pas verrouiller votre propre compte.").await;
        return Ok(back(id));
    }
    let locked = !u.locked;
    sqlx::query("UPDATE users SET locked=$2, updated_at=now() WHERE id=$1").bind(id).bind(locked).execute(&state.db).await?;
    if locked {
        // Déconnecte immédiatement l'utilisateur.
        sqlx::query("DELETE FROM sessions WHERE user_id=$1").bind(id).execute(&state.db).await?;
    }
    ctx.log(&state, if locked { "admin.user.lock" } else { "admin.user.unlock" }, json!({"user_id": id})).await;
    ctx.flash(&state, "success", if locked { "Compte verrouillé, sessions fermées." } else { "Compte déverrouillé." }).await;
    Ok(back(id))
}

async fn disable_2fa(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    load_user(&state, id).await?;
    sqlx::query("UPDATE users SET totp_secret=NULL, updated_at=now() WHERE id=$1").bind(id).execute(&state.db).await?;
    ctx.log(&state, "admin.user.disable_2fa", json!({"user_id": id})).await;
    ctx.flash(&state, "success", "Double authentification désactivée.").await;
    Ok(back(id))
}

async fn verify_email(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    load_user(&state, id).await?;
    sqlx::query("UPDATE users SET email_verified=TRUE, updated_at=now() WHERE id=$1").bind(id).execute(&state.db).await?;
    ctx.flash(&state, "success", "Adresse e-mail marquée comme vérifiée.").await;
    Ok(back(id))
}

async fn reset_password(
    State(state): State<AppState>,
    AdminUser(admin, ctx): AdminUser,
    Path(id): Path<i64>,
    Form(f): Form<Vec<(String, String)>>,
) -> AppResult<Response> {
    let f = Fm(f);
    let u = load_user(&state, id).await?;
    let mut password = f.s("password");
    let generated = password.is_empty();
    if generated {
        password = crate::crypto::random_password(14);
    } else if password.chars().count() < 8 {
        ctx.flash(&state, "error", "Le mot de passe doit contenir au moins 8 caractères.").await;
        return Ok(back(id));
    }
    let hash = auth::hash_password(&password)?;
    sqlx::query("UPDATE users SET password_hash=$2, updated_at=now() WHERE id=$1").bind(id).bind(hash).execute(&state.db).await?;
    // Ferme les sessions de l'utilisateur (sauf la nôtre si on modifie son propre compte).
    sqlx::query("DELETE FROM sessions WHERE user_id=$1 AND id<>$2").bind(id).bind(&ctx.session_id).execute(&state.db).await?;
    sqlx::query("DELETE FROM tokens WHERE user_id=$1 AND kind='password_reset'").bind(id).execute(&state.db).await?;
    ctx.log(&state, "admin.user.reset_password", json!({"user_id": id, "email": u.email})).await;
    if generated {
        ctx.flash(&state, "success", format!("Nouveau mot de passe : {password} — communiquez-le au client, il ne sera plus affiché."))
            .await;
    } else {
        ctx.flash(&state, "success", if admin.id == id { "Votre mot de passe a été modifié." } else { "Mot de passe modifié, sessions du client fermées." })
            .await;
    }
    Ok(back(id))
}

async fn impersonate(State(state): State<AppState>, AdminUser(admin, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    let u = load_user(&state, id).await?;
    if admin.id == id {
        return Ok(Redirect::to("/client").into_response());
    }
    if u.locked {
        ctx.flash(&state, "error", "Ce compte est verrouillé : déverrouillez-le avant de vous y connecter.").await;
        return Ok(back(id));
    }
    ctx.log(&state, "admin.user.impersonate", json!({"user_id": id, "email": u.email, "admin_id": admin.id, "admin_email": admin.email}))
        .await;
    auth::impersonate_response(&state, &ctx, admin.id, id).await
}

async fn delete(
    State(state): State<AppState>,
    AdminUser(admin, ctx): AdminUser,
    Path(id): Path<i64>,
    Form(f): Form<Vec<(String, String)>>,
) -> AppResult<Response> {
    let f = Fm(f);
    let u = load_user(&state, id).await?;
    if admin.id == id {
        ctx.flash(&state, "error", "Vous ne pouvez pas supprimer votre propre compte.").await;
        return Ok(back(id));
    }
    if f.s("confirm_email").to_lowercase() != u.email {
        ctx.flash(&state, "error", "Confirmation incorrecte : saisissez l'adresse e-mail exacte du compte.").await;
        return Ok(back(id));
    }
    let live: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM services WHERE user_id=$1 AND status IN ('active','suspended','provisioning','pending')",
    )
    .bind(id)
    .fetch_one(&state.db)
    .await?;
    if live > 0 {
        ctx.flash(
            &state,
            "error",
            format!("Ce client possède encore {live} service(s) actif(s), suspendu(s) ou en attente : résiliez-les d'abord."),
        )
        .await;
        return Ok(back(id));
    }
    sqlx::query("DELETE FROM users WHERE id=$1").bind(id).execute(&state.db).await?;
    ctx.log(&state, "admin.user.delete", json!({"user_id": id, "email": u.email})).await;
    ctx.flash(&state, "success", format!("Le compte {} a été supprimé.", u.email)).await;
    Ok(Redirect::to("/admin/users").into_response())
}

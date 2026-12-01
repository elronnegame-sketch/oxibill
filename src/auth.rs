//! Sessions (table `sessions`, cookie `sid`), contexte de requête `Ctx`, extracteurs et CSRF.
//!
//! - Chaque requête dynamique passe par `session_middleware` : la session est chargée (ou créée
//!   pour un visiteur) et un `Ctx` est inséré dans les extensions de la requête.
//! - CSRF : toute requête POST/PUT/PATCH/DELETE doit fournir le jeton de session, au choix :
//!   champ de formulaire `_csrf` (urlencoded), en-tête `X-CSRF-Token`, ou paramètre `?_csrf=` dans
//!   l'URL (obligatoire pour les formulaires multipart). Les chemins `/webhooks/` et `/api/` sont exemptés.
//! - Extracteurs : `Ctx` (toujours), `AuthUser` (connecté, sinon redirection /login),
//!   `AdminUser` (rôle admin, sinon 403).
use axum::body::Body;
use axum::extract::{FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderValue, Method};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use chrono::{Duration, Utc};
use rand::distributions::Alphanumeric;
use rand::Rng;
use serde_json::{json, Value};

use crate::error::{AppError, AppResult};
use crate::models::User;
use crate::state::AppState;

pub const COOKIE: &str = "sid";
const USER_SESSION_DAYS: i64 = 30;
const GUEST_SESSION_DAYS: i64 = 2;

pub fn random_token(len: usize) -> String {
    rand::thread_rng().sample_iter(&Alphanumeric).take(len).map(char::from).collect()
}

#[derive(Debug, Clone)]
pub struct Ctx {
    pub session_id: String,
    pub csrf: String,
    pub user: Option<User>,
    /// user_id en attente de validation 2FA (session à moitié connectée)
    pub pending_2fa_user: Option<i64>,
    pub data: Value,
    pub ip: String,
    pub user_agent: String,
    pub path: String,
}

impl Ctx {
    pub fn user_id(&self) -> Option<i64> {
        self.user.as_ref().map(|u| u.id)
    }

    /// Ajoute un message flash affiché à la prochaine page rendue. kind: success | error | info | warning
    pub async fn flash(&self, state: &AppState, kind: &str, msg: impl Into<String>) {
        let msg: String = msg.into();
        let _ = sqlx::query(
            "UPDATE sessions SET data = jsonb_set(data, '{flash}', COALESCE(data->'flash','[]'::jsonb) || $2::jsonb) WHERE id = $1",
        )
        .bind(&self.session_id)
        .bind(json!([{ "kind": kind, "msg": msg }]))
        .execute(&state.db)
        .await;
    }

    /// Récupère et vide les flash.
    pub async fn take_flash(&self, state: &AppState) -> Value {
        let row: Option<(Option<Value>,)> = sqlx::query_as(
            "UPDATE sessions s SET data = s.data - 'flash' FROM (SELECT data->'flash' AS f FROM sessions WHERE id=$1) old \
             WHERE s.id=$1 RETURNING old.f",
        )
        .bind(&self.session_id)
        .fetch_optional(&state.db)
        .await
        .ok()
        .flatten();
        row.and_then(|r| r.0).unwrap_or_else(|| json!([]))
    }

    /// Lit une clé de `sessions.data` (ex: "cart").
    pub fn get_data(&self, key: &str) -> Option<&Value> {
        self.data.get(key)
    }

    /// Écrit une clé de `sessions.data`.
    pub async fn set_data(&self, state: &AppState, key: &str, value: Value) -> AppResult<()> {
        sqlx::query("UPDATE sessions SET data = jsonb_set(data, ARRAY[$2], $3::jsonb, true) WHERE id=$1")
            .bind(&self.session_id)
            .bind(key)
            .bind(value)
            .execute(&state.db)
            .await?;
        Ok(())
    }

    pub async fn log(&self, state: &AppState, action: &str, details: Value) {
        log_activity(state, self.user_id(), action, details, &self.ip).await;
    }
}

pub async fn log_activity(state: &AppState, user_id: Option<i64>, action: &str, details: Value, ip: &str) {
    let _ = sqlx::query("INSERT INTO activity_log (user_id, action, details, ip) VALUES ($1,$2,$3,$4)")
        .bind(user_id)
        .bind(action)
        .bind(details)
        .bind(ip)
        .execute(&state.db)
        .await;
}

fn cookie_header(state: &AppState, sid: &str, days: i64) -> HeaderValue {
    let secure = if state.cfg.secure_cookies { "; Secure" } else { "" };
    HeaderValue::from_str(&format!(
        "{COOKIE}={sid}; Path=/; HttpOnly; SameSite=Lax; Max-Age={}{secure}",
        days * 86400
    ))
    .expect("cookie valide")
}

fn read_cookie(parts_headers: &axum::http::HeaderMap) -> Option<String> {
    parts_headers.get_all(header::COOKIE).iter().find_map(|v| {
        v.to_str().ok()?.split(';').find_map(|kv| {
            let (k, v) = kv.trim().split_once('=')?;
            (k == COOKIE && !v.is_empty()).then(|| v.to_string())
        })
    })
}

fn client_ip(req: &Request) -> String {
    let h = req.headers();
    h.get("cf-connecting-ip")
        .or_else(|| h.get("x-real-ip"))
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .or_else(|| {
            h.get("x-forwarded-for")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.split(',').next())
                .map(|s| s.trim().to_string())
        })
        .unwrap_or_default()
}

/// Middleware principal : charge/crée la session, vérifie le CSRF.
pub async fn session_middleware(State(state): State<AppState>, req: Request, next: Next) -> Response {
    match session_inner(state, req, next).await {
        Ok(r) => r,
        Err(e) => e.into_response(),
    }
}

async fn session_inner(state: AppState, req: Request, next: Next) -> AppResult<Response> {
    let ip = client_ip(&req);
    let ua = req
        .headers()
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .chars()
        .take(250)
        .collect::<String>();
    let path = req.uri().path().to_string();

    let mut set_cookie: Option<HeaderValue> = None;
    let existing = match read_cookie(req.headers()) {
        Some(sid) => sqlx::query_as::<_, (String, Option<i64>, String, bool, Value)>(
            "SELECT id, user_id, csrf, pending_2fa, data FROM sessions WHERE id=$1 AND expires_at > now()",
        )
        .bind(&sid)
        .fetch_optional(&state.db)
        .await?,
        None => None,
    };
    let (sid, user_id, csrf, pending, data) = match existing {
        Some(s) => s,
        None => {
            let sid = random_token(48);
            let csrf = random_token(40);
            sqlx::query("INSERT INTO sessions (id, csrf, ip, user_agent, expires_at) VALUES ($1,$2,$3,$4,$5)")
                .bind(&sid)
                .bind(&csrf)
                .bind(&ip)
                .bind(&ua)
                .bind(Utc::now() + Duration::days(GUEST_SESSION_DAYS))
                .execute(&state.db)
                .await?;
            set_cookie = Some(cookie_header(&state, &sid, GUEST_SESSION_DAYS));
            (sid, None, csrf, false, json!({}))
        }
    };

    let mut user = None;
    let mut pending_2fa_user = None;
    if let Some(uid) = user_id {
        if pending {
            pending_2fa_user = Some(uid);
        } else {
            user = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id=$1 AND locked = FALSE")
                .bind(uid)
                .fetch_optional(&state.db)
                .await?;
        }
    }

    // --- CSRF ---
    let mut req = req;
    let needs_csrf = !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS)
        && !path.starts_with("/webhooks/")
        && !path.starts_with("/api/");
    if needs_csrf {
        let header_tok = req.headers().get("x-csrf-token").and_then(|v| v.to_str().ok()).map(String::from);
        let query_tok = req.uri().query().and_then(|q| {
            serde_urlencoded::from_str::<Vec<(String, String)>>(q)
                .ok()?
                .into_iter()
                .find(|(k, _)| k == "_csrf")
                .map(|(_, v)| v)
        });
        let mut ok = header_tok.as_deref() == Some(csrf.as_str()) || query_tok.as_deref() == Some(csrf.as_str());
        let is_form = req
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|c| c.starts_with("application/x-www-form-urlencoded"))
            .unwrap_or(false);
        if !ok && is_form {
            let (parts, body) = req.into_parts();
            let bytes = axum::body::to_bytes(body, 8 * 1024 * 1024)
                .await
                .map_err(|_| AppError::bad("Requête trop volumineuse"))?;
            if let Ok(fields) = serde_urlencoded::from_bytes::<Vec<(String, String)>>(&bytes) {
                ok = fields.iter().any(|(k, v)| k == "_csrf" && v == &csrf);
            }
            req = Request::from_parts(parts, Body::from(bytes));
        }
        if !ok {
            return Err(AppError::bad("Jeton CSRF invalide ou expiré. Rechargez la page et réessayez."));
        }
    }

    req.extensions_mut().insert(Ctx {
        session_id: sid,
        csrf,
        user,
        pending_2fa_user,
        data,
        ip,
        user_agent: ua,
        path,
    });
    let mut resp = next.run(req).await;
    if let Some(c) = set_cookie {
        // Ne pas écraser un cookie posé par le handler (login/logout).
        if !resp.headers().contains_key(header::SET_COOKIE) {
            resp.headers_mut().append(header::SET_COOKIE, c);
        }
    }
    Ok(resp)
}

/// Ouvre une session authentifiée (rotation de l'id de session, conserve panier etc.)
/// puis redirige vers `redirect_to`. `pending_2fa=true` => l'utilisateur doit encore passer /2fa.
pub async fn login_response(
    state: &AppState,
    ctx: &Ctx,
    user_id: i64,
    pending_2fa: bool,
    redirect_to: &str,
) -> AppResult<Response> {
    let sid = random_token(48);
    let csrf = random_token(40);
    let mut data = ctx.data.clone();
    if let Some(o) = data.as_object_mut() {
        o.remove("flash");
    }
    sqlx::query("DELETE FROM sessions WHERE id=$1").bind(&ctx.session_id).execute(&state.db).await?;
    sqlx::query(
        "INSERT INTO sessions (id, user_id, csrf, pending_2fa, data, ip, user_agent, expires_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8)",
    )
    .bind(&sid)
    .bind(user_id)
    .bind(&csrf)
    .bind(pending_2fa)
    .bind(data)
    .bind(&ctx.ip)
    .bind(&ctx.user_agent)
    .bind(Utc::now() + Duration::days(USER_SESSION_DAYS))
    .execute(&state.db)
    .await?;
    if !pending_2fa {
        log_activity(state, Some(user_id), "auth.login", json!({}), &ctx.ip).await;
    }
    let mut resp = Redirect::to(redirect_to).into_response();
    resp.headers_mut().append(header::SET_COOKIE, cookie_header(state, &sid, USER_SESSION_DAYS));
    Ok(resp)
}

/// Termine la session (validation 2FA réussie => pending_2fa=false).
pub async fn complete_2fa(state: &AppState, ctx: &Ctx) -> AppResult<()> {
    sqlx::query("UPDATE sessions SET pending_2fa = FALSE WHERE id=$1").bind(&ctx.session_id).execute(&state.db).await?;
    log_activity(state, ctx.pending_2fa_user, "auth.login", json!({"2fa": true}), &ctx.ip).await;
    Ok(())
}

pub async fn logout_response(state: &AppState, ctx: &Ctx, redirect_to: &str) -> AppResult<Response> {
    sqlx::query("DELETE FROM sessions WHERE id=$1").bind(&ctx.session_id).execute(&state.db).await?;
    let mut resp = Redirect::to(redirect_to).into_response();
    resp.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_static("sid=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0"),
    );
    Ok(resp)
}

pub fn hash_password(pw: &str) -> anyhow::Result<String> {
    use argon2::password_hash::{rand_core::OsRng, PasswordHasher, SaltString};
    let salt = SaltString::generate(&mut OsRng);
    Ok(argon2::Argon2::default()
        .hash_password(pw.as_bytes(), &salt)
        .map_err(|e| anyhow::anyhow!("hash: {e}"))?
        .to_string())
}

pub fn verify_password(pw: &str, hash: &str) -> bool {
    use argon2::password_hash::{PasswordHash, PasswordVerifier};
    PasswordHash::new(hash)
        .map(|h| argon2::Argon2::default().verify_password(pw.as_bytes(), &h).is_ok())
        .unwrap_or(false)
}

// ---------- Extracteurs ----------

impl<S: Send + Sync> FromRequestParts<S> for Ctx {
    type Rejection = AppError;
    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<Ctx>()
            .cloned()
            .ok_or_else(|| AppError::Other(anyhow::anyhow!("session_middleware absent")))
    }
}

/// Utilisateur connecté (sinon redirection vers /login?next=...).
pub struct AuthUser(pub User, pub Ctx);

impl<S: Send + Sync> FromRequestParts<S> for AuthUser {
    type Rejection = AppError;
    async fn from_request_parts(parts: &mut Parts, s: &S) -> Result<Self, Self::Rejection> {
        let ctx = Ctx::from_request_parts(parts, s).await?;
        match ctx.user.clone() {
            Some(u) => Ok(AuthUser(u, ctx)),
            None if ctx.pending_2fa_user.is_some() => Err(AppError::Redirect("/2fa".into())),
            None => Err(AppError::Redirect(format!("/login?next={}", urlencoding::encode(&ctx.path)))),
        }
    }
}

/// Administrateur (sinon 403).
pub struct AdminUser(pub User, pub Ctx);

impl<S: Send + Sync> FromRequestParts<S> for AdminUser {
    type Rejection = AppError;
    async fn from_request_parts(parts: &mut Parts, s: &S) -> Result<Self, Self::Rejection> {
        let AuthUser(u, ctx) = AuthUser::from_request_parts(parts, s).await?;
        if u.is_admin() {
            Ok(AdminUser(u, ctx))
        } else {
            Err(AppError::Forbidden)
        }
    }
}

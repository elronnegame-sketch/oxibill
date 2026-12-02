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
const PENDING_2FA_MINUTES: i64 = 15;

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

/// Le pair TCP est-il un proxy de confiance (boucle locale ou réseau privé) ?
/// `TRUST_PROXY=1` force la confiance (proxy distant, ex. Cloudflare sans proxy local),
/// `TRUST_PROXY=0` ignore toujours les en-têtes de proxy.
fn trusted_proxy(peer: Option<std::net::IpAddr>) -> bool {
    match std::env::var("TRUST_PROXY").ok().as_deref().map(str::trim) {
        Some("1" | "true" | "yes") => return true,
        Some("0" | "false" | "no") => return false,
        _ => {}
    }
    match peer {
        Some(std::net::IpAddr::V4(v4)) => v4.is_loopback() || v4.is_private(),
        Some(std::net::IpAddr::V6(v6)) => {
            v6.is_loopback()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || v6.to_ipv4_mapped().map(|v4| v4.is_loopback() || v4.is_private()).unwrap_or(false)
        }
        None => false,
    }
}

/// Adresse IP du client. Les en-têtes `X-Real-IP` / `CF-Connecting-IP` / `X-Forwarded-For` ne sont
/// pris en compte que si la connexion vient d'un proxy de confiance (sinon ils sont falsifiables
/// et permettraient de contourner la limitation des tentatives). Pour `X-Forwarded-For`, c'est la
/// DERNIÈRE adresse (ajoutée par notre proxy) qui est retenue, la première étant fournie par le client.
fn client_ip(req: &Request) -> String {
    let peer = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|c| c.0.ip());
    header_ip(req.headers(), peer).unwrap_or_else(|| peer.map(|p| p.to_string()).unwrap_or_default())
}

fn header_ip(h: &axum::http::HeaderMap, peer: Option<std::net::IpAddr>) -> Option<String> {
    if !trusted_proxy(peer) {
        return None;
    }
    let valid = |s: &str| s.trim().parse::<std::net::IpAddr>().ok().map(|ip| ip.to_string());
    h.get("x-real-ip")
        .or_else(|| h.get("cf-connecting-ip"))
        .and_then(|v| v.to_str().ok())
        .and_then(valid)
        .or_else(|| {
            h.get("x-forwarded-for")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.rsplit(',').next())
                .and_then(valid)
        })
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

    let ctx = Ctx { session_id: sid, csrf, user, pending_2fa_user, data, ip, user_agent: ua, path };

    // --- Mode maintenance (réglage general.maintenance) ---
    let is_admin = ctx.user.as_ref().map(|u| u.is_admin()).unwrap_or(false);
    let mut resp = if !is_admin
        && maintenance_blocks(&ctx.path)
        && crate::models::cfg_bool(&crate::settings::get(&state.db, "general").await, "maintenance")
    {
        let mut r = match crate::theme::render(&state, &ctx, "site/maintenance.html", tera::Context::new()).await {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("maintenance: {e:?}");
                axum::response::Html("<h1>Maintenance en cours</h1>").into_response()
            }
        };
        *r.status_mut() = axum::http::StatusCode::SERVICE_UNAVAILABLE;
        r.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from_static("600"));
        r
    } else {
        req.extensions_mut().insert(ctx);
        next.run(req).await
    };
    if let Some(c) = set_cookie {
        // Ne pas écraser un cookie posé par le handler (login/logout).
        if !resp.headers().contains_key(header::SET_COOKIE) {
            resp.headers_mut().append(header::SET_COOKIE, c);
        }
    }
    Ok(resp)
}

/// Chemins bloqués par le mode maintenance (pour les non-admins). Restent accessibles :
/// connexion / 2FA / déconnexion, retour d'usurpation, administration (protégée par `AdminUser`),
/// CSS du thème et webhooks de paiement. (`/static`, `/uploads` et `/health` sont hors middleware.)
pub fn maintenance_blocks(path: &str) -> bool {
    const OPEN: [&str; 8] = ["/login", "/2fa", "/logout", "/theme.css", "/admin", "/static/", "/uploads/", "/health"];
    if path.starts_with("/webhooks/") {
        return false;
    }
    !OPEN.iter().any(|p| path == *p || (path.starts_with(*p) && (p.ends_with('/') || path[p.len()..].starts_with('/'))))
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
    // Seuls le panier et la destination post-2FA survivent au changement de session : les
    // données propres à un compte (secret 2FA en cours, clé API à afficher, usurpation…) d'une
    // session précédente ne doivent pas passer à un autre utilisateur.
    let mut data = json!({});
    for k in ["cart", "after_login"] {
        if let Some(v) = ctx.data.get(k) {
            data[k] = v.clone();
        }
    }
    let sid = open_session(state, ctx, user_id, pending_2fa, data).await?;
    if !pending_2fa {
        log_activity(state, Some(user_id), "auth.login", json!({}), &ctx.ip).await;
    }
    let mut resp = Redirect::to(redirect_to).into_response();
    resp.headers_mut().append(header::SET_COOKIE, cookie_header(state, &sid, USER_SESSION_DAYS));
    Ok(resp)
}

/// Supprime la session courante et en crée une nouvelle (nouvel id + nouveau jeton CSRF).
async fn open_session(state: &AppState, ctx: &Ctx, user_id: i64, pending_2fa: bool, data: Value) -> AppResult<String> {
    let sid = random_token(48);
    let csrf = random_token(40);
    // Session « à moitié connectée » (2FA en attente) : courte durée de vie.
    let expires = if pending_2fa {
        Utc::now() + Duration::minutes(PENDING_2FA_MINUTES)
    } else {
        Utc::now() + Duration::days(USER_SESSION_DAYS)
    };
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
    .bind(expires)
    .execute(&state.db)
    .await?;
    Ok(sid)
}

/// Durée maximale d'une session d'usurpation (« se connecter en tant que »).
const IMPERSONATION_HOURS: i64 = 4;

/// « Se connecter en tant que » : l'admin `admin_id` ouvre une session au nom de `target_uid`
/// (rotation de session) ; l'id de l'admin est conservé dans `sessions.data.impersonator`
/// pour permettre le retour via POST `/admin/return`. Redirige vers `/client`.
/// L'appelant doit avoir vérifié que `admin_id` est bien l'administrateur connecté (`AdminUser`).
pub async fn impersonate_response(state: &AppState, ctx: &Ctx, admin_id: i64, target_uid: i64) -> AppResult<Response> {
    let sid = open_session(state, ctx, target_uid, false, json!({ "impersonator": admin_id })).await?;
    sqlx::query("UPDATE sessions SET expires_at = $2 WHERE id=$1")
        .bind(&sid)
        .bind(Utc::now() + Duration::hours(IMPERSONATION_HOURS))
        .execute(&state.db)
        .await?;
    log_activity(state, Some(admin_id), "auth.impersonate", json!({ "user_id": target_uid }), &ctx.ip).await;
    let mut resp = Redirect::to("/client").into_response();
    resp.headers_mut().append(header::SET_COOKIE, cookie_header(state, &sid, USER_SESSION_DAYS));
    Ok(resp)
}

/// Fin d'usurpation : rouvre une session pour l'admin d'origine (s'il est toujours admin et non
/// verrouillé) et redirige vers `/admin/users/{id}`. Sans usurpation en cours : None.
pub async fn end_impersonation(state: &AppState, ctx: &Ctx) -> AppResult<Option<Response>> {
    let Some(admin_id) = ctx.get_data("impersonator").and_then(|v| v.as_i64()) else { return Ok(None) };
    let admin = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id=$1 AND locked = FALSE")
        .bind(admin_id)
        .fetch_optional(&state.db)
        .await?
        .filter(|u| u.is_admin());
    let Some(admin) = admin else {
        return Ok(Some(logout_response(state, ctx, "/login").await?));
    };
    let target = ctx.user_id();
    let sid = open_session(state, ctx, admin.id, false, json!({})).await?;
    log_activity(state, Some(admin.id), "auth.impersonate_end", json!({ "user_id": target }), &ctx.ip).await;
    let dest = match target {
        Some(uid) => format!("/admin/users/{uid}"),
        None => "/admin".into(),
    };
    let mut resp = Redirect::to(&dest).into_response();
    resp.headers_mut().append(header::SET_COOKIE, cookie_header(state, &sid, USER_SESSION_DAYS));
    Ok(Some(resp))
}

/// Termine la session (validation 2FA réussie => pending_2fa=false, durée de vie normale).
pub async fn complete_2fa(state: &AppState, ctx: &Ctx) -> AppResult<()> {
    sqlx::query("UPDATE sessions SET pending_2fa = FALSE, expires_at = $2 WHERE id=$1")
        .bind(&ctx.session_id)
        .bind(Utc::now() + Duration::days(USER_SESSION_DAYS))
        .execute(&state.db)
        .await?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderMap;

    fn hm(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, v.parse().unwrap());
        }
        h
    }

    #[test]
    fn maintenance_paths() {
        for open in ["/login", "/2fa", "/logout", "/theme.css", "/admin", "/admin/users", "/admin/return", "/webhooks/stripe"] {
            assert!(!maintenance_blocks(open), "{open}");
        }
        for blocked in ["/", "/store", "/client", "/cart", "/register", "/loginx", "/administrator", "/api/services"] {
            assert!(maintenance_blocks(blocked), "{blocked}");
        }
    }

    #[test]
    fn proxy_headers_ignored_from_public_peer() {
        if std::env::var("TRUST_PROXY").is_ok() {
            return;
        }
        let h = hm(&[("x-forwarded-for", "1.2.3.4"), ("x-real-ip", "5.6.7.8")]);
        assert_eq!(header_ip(&h, Some("203.0.113.9".parse().unwrap())), None);
        assert_eq!(header_ip(&h, None), None);
    }

    #[test]
    fn proxy_headers_from_local_proxy() {
        if std::env::var("TRUST_PROXY").is_ok() {
            return;
        }
        let lo = Some("127.0.0.1".parse().unwrap());
        assert_eq!(header_ip(&hm(&[("x-real-ip", "5.6.7.8")]), lo).as_deref(), Some("5.6.7.8"));
        // Dernière entrée de X-Forwarded-For (la première est fournie par le client).
        assert_eq!(header_ip(&hm(&[("x-forwarded-for", "6.6.6.6, 9.9.9.9")]), lo).as_deref(), Some("9.9.9.9"));
        // Valeur non IP ignorée.
        assert_eq!(header_ip(&hm(&[("x-real-ip", "nope")]), lo), None);
    }
}

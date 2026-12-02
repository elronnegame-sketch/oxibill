//! Routes d'authentification : /login /register /logout /2fa /forgot /reset /verify. (agent auth)
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration as StdDuration, Instant};

use axum::extract::{Path, Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use chrono::{Duration, Utc};
use once_cell::sync::Lazy;
use serde::Deserialize;
use serde_json::{json, Value};
use totp_rs::{Algorithm, Secret, TOTP};

use crate::auth::{self, random_token, Ctx};
use crate::error::{AppError, AppResult};
use crate::models::User;
use crate::state::AppState;
use crate::{mail, settings, theme};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/login", get(login_page).post(login_submit))
        .route("/register", get(register_page).post(register_submit))
        .route("/logout", post(logout))
        .route("/2fa", get(twofa_page).post(twofa_submit))
        .route("/forgot", get(forgot_page).post(forgot_submit))
        .route("/reset/{token}", get(reset_page).post(reset_submit))
        .route("/verify/{token}", get(verify_email))
        .route("/admin/return", post(admin_return))
}

/// Fin de « se connecter en tant que » : retour à la session de l'administrateur d'origine.
async fn admin_return(State(state): State<AppState>, ctx: Ctx) -> AppResult<Response> {
    match auth::end_impersonation(&state, &ctx).await? {
        Some(resp) => {
            let sid = session_id_of(&resp);
            flash_sid(&state, sid, "success", "Vous êtes de retour sur votre compte administrateur.").await;
            Ok(resp)
        }
        None => Ok(Redirect::to("/client").into_response()),
    }
}

// ---------------------------------------------------------------------------
// Utilitaires partagés (utilisés aussi par client/account.rs)
// ---------------------------------------------------------------------------

/// Pays proposés dans les formulaires (code ISO, libellé).
pub const COUNTRIES: &[(&str, &str)] = &[
    ("FR", "France"), ("BE", "Belgique"), ("CH", "Suisse"), ("LU", "Luxembourg"), ("MC", "Monaco"),
    ("CA", "Canada"), ("DE", "Allemagne"), ("AT", "Autriche"), ("ES", "Espagne"), ("PT", "Portugal"),
    ("IT", "Italie"), ("NL", "Pays-Bas"), ("GB", "Royaume-Uni"), ("IE", "Irlande"), ("PL", "Pologne"),
    ("CZ", "Tchéquie"), ("SE", "Suède"), ("NO", "Norvège"), ("DK", "Danemark"), ("FI", "Finlande"),
    ("GR", "Grèce"), ("RO", "Roumanie"), ("US", "États-Unis"), ("MA", "Maroc"), ("DZ", "Algérie"),
    ("TN", "Tunisie"), ("SN", "Sénégal"), ("CI", "Côte d'Ivoire"), ("CM", "Cameroun"), ("RE", "La Réunion"),
    ("GP", "Guadeloupe"), ("MQ", "Martinique"), ("GF", "Guyane"), ("NC", "Nouvelle-Calédonie"), ("PF", "Polynésie française"),
];

pub fn countries_json() -> Value {
    Value::Array(COUNTRIES.iter().map(|(c, n)| json!({"code": c, "name": n})).collect())
}

pub fn valid_country(c: &str) -> bool {
    COUNTRIES.iter().any(|(code, _)| *code == c)
}

/// `next` sûr : chemin relatif uniquement (pas de schéma, pas de `//`, pas de `\\`).
/// Les caractères non ASCII sont encodés (%XX) pour produire un en-tête `Location` valide.
pub fn safe_next(next: Option<&str>) -> Option<String> {
    let n = next?.trim();
    if n.starts_with('/')
        && !n.starts_with("//")
        && !n.contains('\\')
        && !n.chars().any(|c| c.is_control() || c == ' ')
        && n.len() <= 512
        && !n.starts_with("/logout")
        && !n.starts_with("/login")
        && !n.starts_with("/2fa")
    {
        let mut out = String::with_capacity(n.len());
        for c in n.chars() {
            if c.is_ascii() {
                out.push(c);
            } else {
                let mut buf = [0u8; 4];
                for b in c.encode_utf8(&mut buf).bytes() {
                    out.push_str(&format!("%{b:02X}"));
                }
            }
        }
        Some(out)
    } else {
        None
    }
}

/// Validation simple d'une adresse e-mail.
pub fn valid_email(e: &str) -> bool {
    let e = e.trim();
    if e.len() > 254 || e.contains(char::is_whitespace) {
        return false;
    }
    match e.split_once('@') {
        Some((l, d)) => !l.is_empty() && d.contains('.') && !d.starts_with('.') && !d.ends_with('.') && !d.contains('@'),
        None => false,
    }
}

/// URL publique de base (sans slash final).
pub async fn base_url(state: &AppState) -> String {
    let s = settings::general_str(&state.db, "site_url", "").await;
    let s = s.trim().trim_end_matches('/').to_string();
    if s.starts_with("http://") || s.starts_with("https://") {
        s
    } else {
        state.cfg.app_url.clone()
    }
}

/// Construit l'objet TOTP (SHA1, 6 chiffres, 30 s, tolérance ±1 pas) depuis un secret base32.
pub fn build_totp(secret_b32: &str, account: &str, issuer: &str) -> Option<TOTP> {
    let bytes = Secret::Encoded(secret_b32.trim().to_string()).to_bytes().ok()?;
    if bytes.len() < 10 {
        return None;
    }
    let issuer = issuer.replace(':', " ");
    Some(TOTP::new_unchecked(
        Algorithm::SHA1,
        6,
        1,
        30,
        bytes,
        if issuer.trim().is_empty() { None } else { Some(issuer) },
        account.replace(':', " "),
    ))
}

/// Génère un nouveau secret TOTP (base32, 160 bits).
pub fn new_totp_secret() -> String {
    match Secret::generate_secret().to_encoded() {
        Secret::Encoded(s) => s,
        Secret::Raw(b) => Secret::Raw(b).to_encoded().to_string(),
    }
}

/// Vérifie un code TOTP (espaces tolérés), sans protection anti-rejeu (voir `verify_totp_once`).
#[allow(dead_code)]
pub fn verify_totp(secret_b32: &str, code: &str) -> bool {
    totp_step(secret_b32, code, now_secs()).is_some()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Pas de temps (fenêtre de 30 s, tolérance ±1) correspondant au code, s'il est valide.
fn totp_step(secret_b32: &str, code: &str, now: u64) -> Option<u64> {
    let code: String = code.chars().filter(|c| !c.is_whitespace()).collect();
    if code.len() != 6 || !code.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let t = build_totp(secret_b32, "x", "x")?;
    let cur = now / 30;
    [cur.saturating_sub(1), cur, cur + 1].into_iter().find(|step| t.generate(step * 30) == code)
}

static TOTP_USED: Lazy<Mutex<HashMap<i64, u64>>> = Lazy::new(|| Mutex::new(HashMap::new()));

/// Comme `verify_totp`, mais refuse la réutilisation d'un code (ou d'un code plus ancien)
/// déjà accepté pour cet utilisateur (anti-rejeu).
pub fn verify_totp_once(user_id: i64, secret_b32: &str, code: &str) -> bool {
    let Some(step) = totp_step(secret_b32, code, now_secs()) else { return false };
    let mut m = TOTP_USED.lock().unwrap_or_else(|e| e.into_inner());
    if m.get(&user_id).map(|last| step <= *last).unwrap_or(false) {
        return false;
    }
    if m.len() > 10_000 {
        let min = now_secs() / 30 - 2;
        m.retain(|_, s| *s >= min);
    }
    m.insert(user_id, step);
    true
}

/// Limiteur simple en mémoire : N échecs par fenêtre glissante, par clé.
struct Limiter {
    hits: Mutex<HashMap<String, Vec<Instant>>>,
}

static LIMITER: Lazy<Limiter> = Lazy::new(|| Limiter { hits: Mutex::new(HashMap::new()) });
const WINDOW: StdDuration = StdDuration::from_secs(15 * 60);

impl Limiter {
    /// Nombre d'échecs dans la fenêtre + secondes avant la libération d'une tentative.
    fn count(&self, key: &str) -> (usize, u64) {
        let mut m = self.hits.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        // Nettoyage opportuniste
        if m.len() > 10_000 {
            m.retain(|_, v| v.iter().any(|t| now.duration_since(*t) < WINDOW));
        }
        match m.get_mut(key) {
            Some(v) => {
                v.retain(|t| now.duration_since(*t) < WINDOW);
                let wait = v.first().map(|t| WINDOW.saturating_sub(now.duration_since(*t)).as_secs()).unwrap_or(0);
                (v.len(), wait)
            }
            None => (0, 0),
        }
    }
    fn hit(&self, key: &str) {
        let mut m = self.hits.lock().unwrap_or_else(|e| e.into_inner());
        m.entry(key.to_string()).or_default().push(Instant::now());
    }
    fn clear(&self, key: &str) {
        let mut m = self.hits.lock().unwrap_or_else(|e| e.into_inner());
        m.remove(key);
    }
}

/// Renvoie Some(message) si la clé a dépassé `max` tentatives sur 15 min.
pub fn rate_limited(key: &str, max: usize) -> Option<String> {
    let (n, wait) = LIMITER.count(key);
    if n >= max {
        let min = wait.div_ceil(60).max(1);
        Some(format!("Trop de tentatives. Réessayez dans {min} minute{}.", if min > 1 { "s" } else { "" }))
    } else {
        None
    }
}
pub fn rate_hit(key: &str) {
    LIMITER.hit(key)
}
pub fn rate_clear(key: &str) {
    LIMITER.clear(key)
}

static DUMMY_HASH: Lazy<String> = Lazy::new(|| auth::hash_password("oxibill-dummy-password").unwrap_or_default());

/// Extrait l'id de session posé par `login_response` (cookie `sid`).
pub fn session_id_of(resp: &Response) -> Option<String> {
    resp.headers().get_all(header::SET_COOKIE).iter().find_map(|v| {
        let s = v.to_str().ok()?;
        let rest = s.strip_prefix(&format!("{}=", auth::COOKIE))?;
        let sid = rest.split(';').next().unwrap_or("");
        (!sid.is_empty()).then(|| sid.to_string())
    })
}

/// Ajoute un flash à une session donnée par son id.
pub async fn flash_sid(state: &AppState, sid: Option<String>, kind: &str, msg: &str) {
    let Some(sid) = sid else { return };
    let _ = sqlx::query(
        "UPDATE sessions SET data = jsonb_set(data, '{flash}', COALESCE(data->'flash','[]'::jsonb) || $2::jsonb) WHERE id = $1",
    )
    .bind(sid)
    .bind(json!([{ "kind": kind, "msg": msg }]))
    .execute(&state.db)
    .await;
}

/// Crée un jeton (table `tokens`) et le renvoie.
pub async fn create_token(state: &AppState, user_id: i64, kind: &str, ttl: Duration) -> AppResult<String> {
    sqlx::query("DELETE FROM tokens WHERE (user_id=$1 AND kind=$2) OR expires_at < now()")
        .bind(user_id)
        .bind(kind)
        .execute(&state.db)
        .await?;
    let token = random_token(64);
    sqlx::query("INSERT INTO tokens (token, user_id, kind, expires_at) VALUES ($1,$2,$3,$4)")
        .bind(&token)
        .bind(user_id)
        .bind(kind)
        .bind(Utc::now() + ttl)
        .execute(&state.db)
        .await?;
    Ok(token)
}

/// Variables communes pour les e-mails adressés à un utilisateur.
pub async fn mail_vars(state: &AppState, user: &User) -> Value {
    let site_name = settings::general_str(&state.db, "site_name", "Oxibill").await;
    let base = base_url(state).await;
    json!({
        "user": {
            "id": user.id, "email": user.email, "first_name": user.first_name,
            "last_name": user.last_name, "company": user.company, "name": user.full_name(),
        },
        "first_name": user.first_name,
        "name": user.full_name(),
        "email": user.email,
        "site_name": site_name,
        "site_url": base,
        "login_url": format!("{base}/login"),
        "client_url": format!("{base}/client"),
    })
}

/// Envoie un lien de vérification d'e-mail (valable 48 h). `key` = modèle d'e-mail à utiliser.
pub async fn send_verification(state: &AppState, user: &User, key: &str) -> AppResult<()> {
    let token = create_token(state, user.id, "email_verify", Duration::hours(48)).await?;
    let mut vars = mail_vars(state, user).await;
    let url = format!("{}/verify/{token}", base_url(state).await);
    vars["verify_url"] = json!(url);
    vars["verification_url"] = json!(url);
    mail::send_template(state, &user.email, key, vars);
    Ok(())
}

fn ctx_with(pairs: Vec<(&str, Value)>) -> tera::Context {
    let mut c = tera::Context::new();
    for (k, v) in pairs {
        c.insert(k, &v);
    }
    c
}

// ---------------------------------------------------------------------------
// Connexion
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct NextQuery {
    next: Option<String>,
}

#[derive(Deserialize)]
struct LoginForm {
    #[serde(default)]
    email: String,
    #[serde(default)]
    password: String,
    next: Option<String>,
}

async fn login_page(State(state): State<AppState>, ctx: Ctx, Query(q): Query<NextQuery>) -> AppResult<Response> {
    if ctx.user.is_some() {
        return Ok(Redirect::to(&safe_next(q.next.as_deref()).unwrap_or_else(|| "/client".into())).into_response());
    }
    render_login(&state, &ctx, "", safe_next(q.next.as_deref()), None).await
}

async fn render_login(state: &AppState, ctx: &Ctx, email: &str, next: Option<String>, error: Option<String>) -> AppResult<Response> {
    let allow = registration_allowed(state).await;
    let c = ctx_with(vec![
        ("email", json!(email)),
        ("next", json!(next.unwrap_or_default())),
        ("error", json!(error)),
        ("allow_registration", json!(allow)),
    ]);
    theme::render(state, ctx, "auth/login.html", c).await
}

async fn login_submit(State(state): State<AppState>, ctx: Ctx, Form(f): Form<LoginForm>) -> AppResult<Response> {
    let email = f.email.trim().to_lowercase();
    let next = safe_next(f.next.as_deref());
    let key = format!("login|{}|{}", ctx.ip, email);
    // Limite globale par compte (toutes IP confondues) contre le brute-force distribué.
    let key_email = format!("login-email|{email}");
    if let Some(msg) = rate_limited(&key, 10).or_else(|| rate_limited(&key_email, 30)) {
        return render_login(&state, &ctx, &email, next, Some(msg)).await;
    }
    if email.is_empty() || f.password.is_empty() {
        return render_login(&state, &ctx, &email, next, Some("Veuillez saisir votre e-mail et votre mot de passe.".into())).await;
    }
    let user = sqlx::query_as::<_, User>("SELECT * FROM users WHERE email=$1").bind(&email).fetch_optional(&state.db).await?;
    let ok = match &user {
        Some(u) => auth::verify_password(&f.password, &u.password_hash),
        None => {
            // Temps de réponse constant que le compte existe ou non.
            let _ = auth::verify_password(&f.password, &DUMMY_HASH);
            false
        }
    };
    let Some(user) = user.filter(|_| ok) else {
        rate_hit(&key);
        rate_hit(&key_email);
        auth::log_activity(&state, None, "auth.login_failed", json!({"email": email}), &ctx.ip).await;
        return render_login(&state, &ctx, &email, next, Some("E-mail ou mot de passe incorrect.".into())).await;
    };
    if user.locked {
        return render_login(
            &state,
            &ctx,
            &email,
            next,
            Some("Ce compte est verrouillé. Contactez le support.".into()),
        )
        .await;
    }
    rate_clear(&key);
    let dest = next.unwrap_or_else(|| if user.is_admin() { "/admin".into() } else { "/client".into() });
    let has_2fa = user.totp_secret.as_deref().map(|s| !s.is_empty()).unwrap_or(false);
    if has_2fa {
        let mut c2 = ctx.clone();
        if let Some(o) = c2.data.as_object_mut() {
            o.insert("after_login".into(), json!(dest));
        } else {
            c2.data = json!({"after_login": dest});
        }
        return auth::login_response(&state, &c2, user.id, true, "/2fa").await;
    }
    let resp = auth::login_response(&state, &ctx, user.id, false, &dest).await?;
    let sid = session_id_of(&resp);
    flash_sid(&state, sid, "success", &format!("Bienvenue, {} !", first_or_email(&user))).await;
    Ok(resp)
}

fn first_or_email(u: &User) -> String {
    if u.first_name.trim().is_empty() { u.email.clone() } else { u.first_name.clone() }
}

async fn logout(State(state): State<AppState>, ctx: Ctx) -> AppResult<Response> {
    if let Some(uid) = ctx.user_id().or(ctx.pending_2fa_user) {
        auth::log_activity(&state, Some(uid), "auth.logout", json!({}), &ctx.ip).await;
    }
    auth::logout_response(&state, &ctx, "/").await
}

// ---------------------------------------------------------------------------
// Double authentification
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct CodeForm {
    #[serde(default)]
    code: String,
}

async fn twofa_page(State(state): State<AppState>, ctx: Ctx) -> AppResult<Response> {
    if ctx.user.is_some() {
        return Ok(Redirect::to("/client").into_response());
    }
    if ctx.pending_2fa_user.is_none() {
        return Ok(Redirect::to("/login").into_response());
    }
    theme::render(&state, &ctx, "auth/2fa.html", ctx_with(vec![("error", Value::Null)])).await
}

async fn twofa_submit(State(state): State<AppState>, ctx: Ctx, Form(f): Form<CodeForm>) -> AppResult<Response> {
    let Some(uid) = ctx.pending_2fa_user else {
        return Ok(Redirect::to("/login").into_response());
    };
    let key = format!("2fa|{uid}");
    let render_err = |msg: String| {
        let state = state.clone();
        let ctx = ctx.clone();
        async move { theme::render(&state, &ctx, "auth/2fa.html", ctx_with(vec![("error", json!(msg))])).await }
    };
    if let Some(msg) = rate_limited(&key, 10) {
        return render_err(msg).await;
    }
    let user = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id=$1").bind(uid).fetch_optional(&state.db).await?;
    let Some(user) = user else {
        return auth::logout_response(&state, &ctx, "/login").await;
    };
    if user.locked {
        return auth::logout_response(&state, &ctx, "/login").await;
    }
    let Some(secret) = user.totp_secret.clone().filter(|s| !s.is_empty()) else {
        // 2FA désactivée entre-temps : on termine la connexion.
        auth::complete_2fa(&state, &ctx).await?;
        return Ok(Redirect::to("/client").into_response());
    };
    if !verify_totp_once(uid, &secret, &f.code) {
        rate_hit(&key);
        auth::log_activity(&state, Some(uid), "auth.2fa_failed", json!({}), &ctx.ip).await;
        return render_err("Code invalide. Vérifiez l'heure de votre appareil et réessayez.".into()).await;
    }
    rate_clear(&key);
    auth::complete_2fa(&state, &ctx).await?;
    let dest = ctx
        .get_data("after_login")
        .and_then(|v| v.as_str())
        .and_then(|s| safe_next(Some(s)))
        .unwrap_or_else(|| "/client".into());
    let _ = sqlx::query("UPDATE sessions SET data = data - 'after_login' WHERE id=$1").bind(&ctx.session_id).execute(&state.db).await;
    ctx.flash(&state, "success", format!("Bienvenue, {} !", first_or_email(&user))).await;
    Ok(Redirect::to(&dest).into_response())
}

// ---------------------------------------------------------------------------
// Inscription
// ---------------------------------------------------------------------------

async fn registration_allowed(state: &AppState) -> bool {
    let g = settings::get(&state.db, "general").await;
    match g.get("allow_registration") {
        None | Some(Value::Null) => true,
        Some(_) => crate::models::cfg_bool(&g, "allow_registration"),
    }
}

#[derive(Deserialize, Default, serde::Serialize)]
struct RegisterForm {
    #[serde(default)]
    first_name: String,
    #[serde(default)]
    last_name: String,
    #[serde(default)]
    email: String,
    #[serde(default, skip_serializing)]
    password: String,
    #[serde(default, skip_serializing)]
    password_confirm: String,
    #[serde(default)]
    company: String,
    #[serde(default)]
    country: String,
    #[serde(default)]
    accept_terms: Option<String>,
}

async fn render_register(state: &AppState, ctx: &Ctx, form: &RegisterForm, errors: Vec<String>) -> AppResult<Response> {
    let mut c = tera::Context::new();
    c.insert("form", form);
    c.insert("errors", &errors);
    c.insert("countries", &countries_json());
    c.insert("allow_registration", &registration_allowed(state).await);
    theme::render(state, ctx, "auth/register.html", c).await
}

async fn register_page(State(state): State<AppState>, ctx: Ctx) -> AppResult<Response> {
    if ctx.user.is_some() {
        return Ok(Redirect::to("/client").into_response());
    }
    let form = RegisterForm { country: "FR".into(), ..Default::default() };
    render_register(&state, &ctx, &form, vec![]).await
}

async fn register_submit(State(state): State<AppState>, ctx: Ctx, Form(mut f): Form<RegisterForm>) -> AppResult<Response> {
    if ctx.user.is_some() {
        return Ok(Redirect::to("/client").into_response());
    }
    if !registration_allowed(&state).await {
        return Err(AppError::bad("Les inscriptions sont actuellement fermées."));
    }
    let key = format!("register|{}", ctx.ip);
    f.first_name = f.first_name.trim().chars().take(100).collect();
    f.last_name = f.last_name.trim().chars().take(100).collect();
    f.company = f.company.trim().chars().take(150).collect();
    f.email = f.email.trim().to_lowercase();
    f.country = f.country.trim().to_uppercase();
    let mut errors = vec![];
    if let Some(msg) = rate_limited(&key, 10) {
        errors.push(msg);
    }
    if f.first_name.is_empty() {
        errors.push("Le prénom est obligatoire.".into());
    }
    if f.last_name.is_empty() {
        errors.push("Le nom est obligatoire.".into());
    }
    if !valid_email(&f.email) {
        errors.push("Adresse e-mail invalide.".into());
    }
    if f.password.chars().count() < 8 {
        errors.push("Le mot de passe doit contenir au moins 8 caractères.".into());
    } else if f.password.len() > 256 {
        errors.push("Le mot de passe est trop long.".into());
    }
    if f.password != f.password_confirm {
        errors.push("Les deux mots de passe ne correspondent pas.".into());
    }
    if !valid_country(&f.country) {
        errors.push("Pays invalide.".into());
    }
    if f.accept_terms.is_none() {
        errors.push("Vous devez accepter les conditions générales.".into());
    }
    if errors.is_empty() {
        let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM users WHERE email=$1").bind(&f.email).fetch_optional(&state.db).await?;
        if exists.is_some() {
            // Compte aussi dans la limite : empêche l'énumération massive d'adresses.
            rate_hit(&key);
            errors.push("Un compte existe déjà avec cette adresse e-mail.".into());
        }
    }
    if !errors.is_empty() {
        return render_register(&state, &ctx, &f, errors).await;
    }
    let hash = auth::hash_password(&f.password)?;
    let user = sqlx::query_as::<_, User>(
        "INSERT INTO users (email, password_hash, first_name, last_name, company, country) VALUES ($1,$2,$3,$4,$5,$6) \
         ON CONFLICT (email) DO NOTHING RETURNING *",
    )
    .bind(&f.email)
    .bind(&hash)
    .bind(&f.first_name)
    .bind(&f.last_name)
    .bind(&f.company)
    .bind(&f.country)
    .fetch_optional(&state.db)
    .await?;
    let Some(user) = user else {
        return render_register(&state, &ctx, &f, vec!["Un compte existe déjà avec cette adresse e-mail.".into()]).await;
    };
    rate_hit(&key);
    auth::log_activity(&state, Some(user.id), "auth.register", json!({"email": user.email}), &ctx.ip).await;
    send_verification(&state, &user, "welcome").await?;
    let resp = auth::login_response(&state, &ctx, user.id, false, "/client").await?;
    let sid = session_id_of(&resp);
    flash_sid(
        &state,
        sid,
        "success",
        "Compte créé ! Un e-mail de confirmation vous a été envoyé pour vérifier votre adresse.",
    )
    .await;
    Ok(resp)
}

// ---------------------------------------------------------------------------
// Mot de passe oublié / réinitialisation
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct EmailForm {
    #[serde(default)]
    email: String,
}

async fn forgot_page(State(state): State<AppState>, ctx: Ctx) -> AppResult<Response> {
    theme::render(&state, &ctx, "auth/forgot.html", ctx_with(vec![("error", Value::Null)])).await
}

async fn forgot_submit(State(state): State<AppState>, ctx: Ctx, Form(f): Form<EmailForm>) -> AppResult<Response> {
    let email = f.email.trim().to_lowercase();
    let key = format!("forgot|{}", ctx.ip);
    if let Some(msg) = rate_limited(&key, 5) {
        return theme::render(&state, &ctx, "auth/forgot.html", ctx_with(vec![("error", json!(msg))])).await;
    }
    if !valid_email(&email) {
        return theme::render(&state, &ctx, "auth/forgot.html", ctx_with(vec![("error", json!("Adresse e-mail invalide."))]))
            .await;
    }
    rate_hit(&key);
    let user = sqlx::query_as::<_, User>("SELECT * FROM users WHERE email=$1 AND locked = FALSE")
        .bind(&email)
        .fetch_optional(&state.db)
        .await?;
    if let Some(user) = user {
        let token = create_token(&state, user.id, "password_reset", Duration::hours(1)).await?;
        let mut vars = mail_vars(&state, &user).await;
        vars["reset_url"] = json!(format!("{}/reset/{token}", base_url(&state).await));
        vars["expires_minutes"] = json!(60);
        mail::send_template(&state, &user.email, "password_reset", vars);
        auth::log_activity(&state, Some(user.id), "auth.password_reset_requested", json!({}), &ctx.ip).await;
    }
    ctx.flash(
        &state,
        "info",
        "Si un compte existe avec cette adresse, un e-mail contenant un lien de réinitialisation (valable 1 heure) vient d'être envoyé.",
    )
    .await;
    Ok(Redirect::to("/login").into_response())
}

async fn valid_token_user(state: &AppState, token: &str, kind: &str) -> AppResult<Option<i64>> {
    if token.len() != 64 || !token.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Ok(None);
    }
    Ok(sqlx::query_scalar("SELECT user_id FROM tokens WHERE token=$1 AND kind=$2 AND expires_at > now()")
        .bind(token)
        .bind(kind)
        .fetch_optional(&state.db)
        .await?)
}

async fn reset_page(State(state): State<AppState>, ctx: Ctx, Path(token): Path<String>) -> AppResult<Response> {
    if valid_token_user(&state, &token, "password_reset").await?.is_none() {
        ctx.flash(&state, "error", "Ce lien de réinitialisation est invalide ou a expiré. Faites une nouvelle demande.").await;
        return Ok(Redirect::to("/forgot").into_response());
    }
    theme::render(&state, &ctx, "auth/reset.html", ctx_with(vec![("token", json!(token)), ("errors", json!([]))])).await
}

#[derive(Deserialize)]
struct ResetForm {
    #[serde(default)]
    password: String,
    #[serde(default)]
    password_confirm: String,
}

async fn reset_submit(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(token): Path<String>,
    Form(f): Form<ResetForm>,
) -> AppResult<Response> {
    let Some(uid) = valid_token_user(&state, &token, "password_reset").await? else {
        ctx.flash(&state, "error", "Ce lien de réinitialisation est invalide ou a expiré. Faites une nouvelle demande.").await;
        return Ok(Redirect::to("/forgot").into_response());
    };
    let mut errors: Vec<String> = vec![];
    if f.password.chars().count() < 8 {
        errors.push("Le mot de passe doit contenir au moins 8 caractères.".into());
    } else if f.password.len() > 256 {
        errors.push("Le mot de passe est trop long.".into());
    }
    if f.password != f.password_confirm {
        errors.push("Les deux mots de passe ne correspondent pas.".into());
    }
    if !errors.is_empty() {
        return theme::render(&state, &ctx, "auth/reset.html", ctx_with(vec![("token", json!(token)), ("errors", json!(errors))]))
            .await;
    }
    let hash = auth::hash_password(&f.password)?;
    let mut tx = state.db.begin().await?;
    // Le jeton est consommé : une seule utilisation.
    let deleted = sqlx::query("DELETE FROM tokens WHERE token=$1 AND kind='password_reset'").bind(&token).execute(&mut *tx).await?;
    if deleted.rows_affected() == 0 {
        return Err(AppError::bad("Lien déjà utilisé."));
    }
    sqlx::query("UPDATE users SET password_hash=$2, email_verified=TRUE, updated_at=now() WHERE id=$1")
        .bind(uid)
        .bind(&hash)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM tokens WHERE user_id=$1 AND kind='password_reset'").bind(uid).execute(&mut *tx).await?;
    // Déconnecte toutes les sessions existantes de l'utilisateur.
    sqlx::query("DELETE FROM sessions WHERE user_id=$1").bind(uid).execute(&mut *tx).await?;
    tx.commit().await?;
    auth::log_activity(&state, Some(uid), "auth.password_reset", json!({}), &ctx.ip).await;
    ctx.flash(&state, "success", "Votre mot de passe a été modifié. Vous pouvez maintenant vous connecter.").await;
    Ok(Redirect::to("/login").into_response())
}

// ---------------------------------------------------------------------------
// Vérification d'e-mail
// ---------------------------------------------------------------------------

async fn verify_email(State(state): State<AppState>, ctx: Ctx, Path(token): Path<String>) -> AppResult<Response> {
    let dest = if ctx.user.is_some() { "/client" } else { "/login" };
    let Some(uid) = valid_token_user(&state, &token, "email_verify").await? else {
        ctx.flash(&state, "error", "Ce lien de vérification est invalide ou a expiré.").await;
        return Ok(Redirect::to(dest).into_response());
    };
    sqlx::query("UPDATE users SET email_verified=TRUE, updated_at=now() WHERE id=$1").bind(uid).execute(&state.db).await?;
    sqlx::query("DELETE FROM tokens WHERE user_id=$1 AND kind='email_verify'").bind(uid).execute(&state.db).await?;
    auth::log_activity(&state, Some(uid), "auth.email_verified", json!({}), &ctx.ip).await;
    ctx.flash(&state, "success", "Votre adresse e-mail est vérifiée. Merci !").await;
    Ok(Redirect::to(dest).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_next_rejects_external() {
        for bad in ["//evil.com", "/\\evil.com", "https://evil.com", "evil.com", "/\r\nX: y", "/login?next=/x", "/logout", "/2fa", "", "/ a"] {
            assert_eq!(safe_next(Some(bad)), None, "{bad:?}");
        }
        assert_eq!(safe_next(None), None);
    }

    #[test]
    fn safe_next_accepts_and_encodes() {
        assert_eq!(safe_next(Some("/client/invoices/3?x=1")).as_deref(), Some("/client/invoices/3?x=1"));
        assert_eq!(safe_next(Some("/é")).as_deref(), Some("/%C3%A9"));
        // Le résultat doit toujours être un en-tête HTTP valide.
        assert!(axum::http::HeaderValue::from_str(&safe_next(Some("/produit/café")).unwrap()).is_ok());
    }

    #[test]
    fn totp_replay_refused() {
        let secret = new_totp_secret();
        let t = build_totp(&secret, "x", "x").unwrap();
        let code = t.generate(now_secs());
        assert!(verify_totp(&secret, &code));
        assert!(verify_totp_once(-42, &secret, &code));
        assert!(!verify_totp_once(-42, &secret, &code), "le même code ne doit pas être accepté deux fois");
        assert!(!verify_totp(&secret, "12345"));
        assert!(!verify_totp(&secret, "abcdef"));
    }

    #[test]
    fn email_validation() {
        assert!(valid_email("a@b.fr"));
        assert!(!valid_email("a@b"));
        assert!(!valid_email("a b@c.fr"));
        assert!(!valid_email("@c.fr"));
        assert!(!valid_email("a@.fr"));
    }
}

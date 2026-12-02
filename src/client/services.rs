//! Espace client — services : liste, détail, power, réinstallation, fichiers, sauvegardes, IP. (agent services)
//!
//! Accès : le propriétaire du service ou un administrateur (mêmes URL).
//! Un service dont le statut n'est pas `active` est en lecture seule : aucune action distante.
//! La console (page, infos, relais WebSocket) est dans `crate::console`.
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::auth::AuthUser;
use crate::error::{AppError, AppResult};
use crate::models::{IpAddress, OsTemplate, Server, Service, User};
use crate::modules::{self, Capabilities, PowerAction, Provisioner};
use crate::provisioning;
use crate::state::AppState;
use crate::theme;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/client/services", get(list))
        .route("/client/services/{id}", get(show))
        .route("/client/services/{id}/status.json", get(status_json))
        .route("/client/services/{id}/password", get(password_json))
        .route("/client/services/{id}/power/{action}", post(power))
        .route("/client/services/{id}/command", post(command))
        .route("/client/services/{id}/reinstall", post(reinstall))
        .route("/client/services/{id}/reinstall/status", get(reinstall_status))
        .route("/client/services/{id}/reset-password", post(reset_password))
        .route("/client/services/{id}/hostname", post(set_hostname))
        .route("/client/services/{id}/label", post(set_label))
        .route("/client/services/{id}/rdns", post(set_rdns))
        .route("/client/services/{id}/cancel", post(request_cancel))
        .route("/client/services/{id}/cancel/revoke", post(revoke_cancel))
        .route("/client/services/{id}/backups.json", get(backups_list))
        .route("/client/services/{id}/backups", post(backup_create))
        .route("/client/services/{id}/backups/{bid}/restore", post(backup_restore))
        .route("/client/services/{id}/backups/{bid}/delete", post(backup_delete))
        .route("/client/services/{id}/files", get(files_page))
        .route("/client/services/{id}/files/edit", get(file_edit))
        .route("/client/services/{id}/files/save", post(file_save))
        .route("/client/services/{id}/files/new", post(file_new))
        .route("/client/services/{id}/files/mkdir", post(file_mkdir))
        .route("/client/services/{id}/files/rename", post(file_rename))
        .route("/client/services/{id}/files/delete", post(file_delete))
        .route("/client/services/{id}/files/download", get(file_download))
        .route("/client/services/{id}/files/upload-url", post(file_upload_url))
}

// ---------------------------------------------------------------------------
// Accès / helpers partagés (aussi utilisés par crate::console)
// ---------------------------------------------------------------------------

/// Charge un service accessible à `user` (propriétaire ou admin). 404 sinon (pas d'énumération).
pub(crate) async fn load_service(state: &AppState, user: &User, id: i64) -> AppResult<Service> {
    let svc = sqlx::query_as::<_, Service>("SELECT * FROM services WHERE id=$1")
        .bind(id)
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)?;
    if svc.user_id != user.id && !user.is_admin() {
        return Err(AppError::NotFound);
    }
    Ok(svc)
}

/// Serveur + module du service (None si le service n'est rattaché à aucun serveur).
pub(crate) async fn module_for(state: &AppState, svc: &Service) -> AppResult<Option<(Server, Box<dyn Provisioner>)>> {
    let Some(sid) = svc.server_id else { return Ok(None) };
    let Some(server) = sqlx::query_as::<_, Server>("SELECT * FROM servers WHERE id=$1").bind(sid).fetch_optional(&state.db).await? else {
        return Ok(None);
    };
    match modules::for_server(&server) {
        Ok(m) => Ok(Some((server, m))),
        Err(e) => {
            tracing::warn!("service {}: module indisponible: {e:#}", svc.id);
            Ok(None)
        }
    }
}

/// Seul un service actif accepte des actions distantes.
pub(crate) fn is_actionable(svc: &Service) -> bool {
    svc.status == "active"
}

/// Message d'erreur distant présentable (détail complet pour un admin, générique sinon).
pub(crate) fn remote_err(svc_id: i64, e: &anyhow::Error, admin: bool) -> String {
    tracing::warn!("service {svc_id}: erreur module: {e:#}");
    let top = e.to_string();
    if admin {
        format!("Erreur du module : {e:#}")
    } else if top.contains("non supportée") {
        top
    } else {
        "Le serveur distant n'a pas pu traiter la demande. Réessayez plus tard ou contactez le support.".into()
    }
}

/// Erreur JSON `{"error": "..."}` (compatible avec `OXI.post`).
pub(crate) struct JsonErr(pub StatusCode, pub String);

impl JsonErr {
    pub fn bad(msg: impl Into<String>) -> Self {
        JsonErr(StatusCode::BAD_REQUEST, msg.into())
    }
}

impl IntoResponse for JsonErr {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<AppError> for JsonErr {
    fn from(e: AppError) -> Self {
        match e {
            AppError::NotFound | AppError::Db(sqlx::Error::RowNotFound) => JsonErr(StatusCode::NOT_FOUND, "Service introuvable".into()),
            AppError::Forbidden => JsonErr(StatusCode::FORBIDDEN, "Accès refusé".into()),
            AppError::BadRequest(m) => JsonErr(StatusCode::BAD_REQUEST, m),
            AppError::Redirect(_) => JsonErr(StatusCode::UNAUTHORIZED, "Session expirée, reconnectez-vous.".into()),
            other => {
                tracing::error!("erreur interne: {other:?}");
                JsonErr(StatusCode::INTERNAL_SERVER_ERROR, "Erreur interne du serveur".into())
            }
        }
    }
}

pub(crate) type JResult = Result<Json<Value>, JsonErr>;

/// Service actif + module, ou erreur JSON.
async fn actionable_module(state: &AppState, user: &User, id: i64) -> Result<(Service, Box<dyn Provisioner>, Capabilities), JsonErr> {
    let svc = load_service(state, user, id).await?;
    if !is_actionable(&svc) {
        return Err(JsonErr(StatusCode::CONFLICT, "Ce service n'est pas actif : aucune action n'est possible.".into()));
    }
    let (_, m) = module_for(state, &svc).await?.ok_or_else(|| JsonErr::bad("Ce service n'est rattaché à aucun serveur."))?;
    let caps = m.capabilities();
    Ok((svc, m, caps))
}

/// Idem pour les handlers de formulaires (PRG) : renvoie un message d'erreur à flasher.
async fn actionable_module_form(state: &AppState, user: &User, id: i64) -> AppResult<Result<(Service, Box<dyn Provisioner>, Capabilities), String>> {
    let svc = load_service(state, user, id).await?;
    if !is_actionable(&svc) {
        return Ok(Err("Ce service n'est pas actif : aucune action n'est possible.".into()));
    }
    match module_for(state, &svc).await? {
        Some((_, m)) => {
            let caps = m.capabilities();
            Ok(Ok((svc, m, caps)))
        }
        None => Ok(Err("Ce service n'est rattaché à aucun serveur.".into())),
    }
}

/// Nom affiché d'un service : libellé, sinon nom d'hôte, sinon « Service #id ».
pub(crate) fn display_name(svc: &Service) -> String {
    if !svc.label.trim().is_empty() {
        svc.label.trim().to_string()
    } else if !svc.hostname.trim().is_empty() {
        svc.hostname.trim().to_string()
    } else {
        format!("Service #{}", svc.id)
    }
}

/// Message d'évènement présenté au client : les erreurs techniques des panels (hôtes internes,
/// détails d'API, parfois des URL) ne sont visibles que par l'administration.
fn client_event_message(action: &str, message: String) -> String {
    if action.ends_with(".failed") || action.ends_with(".warning") {
        "Incident technique : notre équipe a été informée.".into()
    } else {
        message
    }
}

/// Identifiant de sauvegarde transmis par le navigateur (uuid, volid Proxmox…) : jeu de caractères
/// restreint, sans « .. » (il est inséré dans des chemins d'API).
fn valid_backup_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 255
        && !id.contains("..")
        && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '/'))
}

fn svc_url(id: i64, tab: &str) -> String {
    if tab.is_empty() { format!("/client/services/{id}") } else { format!("/client/services/{id}#{tab}") }
}

static HOSTNAME_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"^(?i)[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?(\.[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?)*\.?$").expect("regex")
});

fn valid_hostname(h: &str) -> bool {
    !h.is_empty() && h.len() <= 253 && HOSTNAME_RE.is_match(h)
}

// ---------------------------------------------------------------------------
// Liste
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, sqlx::FromRow)]
struct ServiceRow {
    #[sqlx(flatten)]
    #[serde(flatten)]
    service: Service,
    product_name: Option<String>,
    primary_ip: Option<String>,
}

#[derive(Deserialize, Default)]
struct ListQuery {
    #[serde(default)]
    status: String,
    #[serde(default)]
    q: String,
    #[serde(default)]
    view: String,
}

const STATUSES: &[&str] = &["active", "pending", "provisioning", "suspended", "failed", "cancelled", "terminated"];

async fn list(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Query(q): Query<ListQuery>) -> AppResult<Response> {
    let status = if STATUSES.contains(&q.status.as_str()) { q.status.clone() } else { String::new() };
    let search = q.q.trim().chars().take(100).collect::<String>();
    let like = format!("%{}%", search.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"));
    let rows = sqlx::query_as::<_, ServiceRow>(
        "SELECT s.*, p.name AS product_name, \
           (SELECT a.address FROM ip_addresses a WHERE a.service_id = s.id ORDER BY a.is_primary DESC, a.id LIMIT 1) AS primary_ip \
         FROM services s LEFT JOIN products p ON p.id = s.product_id \
         WHERE s.user_id = $1 AND ($2 = '' OR s.status = $2) \
           AND ($3 = '' OR s.label ILIKE $4 OR s.hostname ILIKE $4 OR p.name ILIKE $4 \
                OR EXISTS (SELECT 1 FROM ip_addresses a WHERE a.service_id = s.id AND a.address ILIKE $4)) \
         ORDER BY (s.status = 'terminated' OR s.status = 'cancelled'), s.next_due NULLS LAST, s.id DESC",
    )
    .bind(user.id)
    .bind(&status)
    .bind(&search)
    .bind(&like)
    .fetch_all(&state.db)
    .await?;
    let counts: Vec<(String, i64)> = sqlx::query_as("SELECT status, COUNT(*) FROM services WHERE user_id=$1 GROUP BY status")
        .bind(user.id)
        .fetch_all(&state.db)
        .await?;
    let counts: HashMap<String, i64> = counts.into_iter().collect();
    let total: i64 = counts.values().sum();
    let status_counts: Vec<Value> = STATUSES
        .iter()
        .filter_map(|s| counts.get(*s).map(|n| json!({"status": s, "count": n})))
        .collect();
    let rows: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let name = display_name(&r.service);
            let mut v = serde_json::to_value(&r).unwrap_or_default();
            v["name"] = json!(name);
            v
        })
        .collect();

    let mut c = tera::Context::new();
    c.insert("services", &rows);
    c.insert("status", &status);
    c.insert("q", &search);
    c.insert("view", if q.view == "table" { "table" } else { "cards" });
    c.insert("status_counts", &status_counts);
    c.insert("total", &total);
    theme::render(&state, &ctx, "client/services.html", c).await
}

// ---------------------------------------------------------------------------
// Détail
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct TemplateGroup {
    family: String,
    label: &'static str,
    items: Vec<OsTemplate>,
}

fn family_label(f: &str) -> &'static str {
    match f {
        "linux" => "Linux",
        "windows" => "Windows",
        "game" => "Jeux",
        "bsd" => "BSD",
        _ => "Autres",
    }
}

/// Mot à taper pour confirmer une réinstallation.
fn confirm_word(svc: &Service) -> String {
    if !svc.hostname.trim().is_empty() {
        svc.hostname.trim().to_string()
    } else {
        format!("service-{}", svc.id)
    }
}

async fn show(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Path(id): Path<i64>) -> AppResult<Response> {
    let svc = load_service(&state, &user, id).await?;
    let product: Option<(String, String)> = match svc.product_id {
        Some(pid) => sqlx::query_as("SELECT name, description FROM products WHERE id=$1").bind(pid).fetch_optional(&state.db).await?,
        None => None,
    };
    let module = module_for(&state, &svc).await?;
    let caps = module.as_ref().map(|(_, m)| m.capabilities()).unwrap_or_default();
    let server_kind = module.as_ref().map(|(s, _)| s.kind.clone()).unwrap_or_default();

    let ips: Vec<IpAddress> = sqlx::query_as("SELECT * FROM ip_addresses WHERE service_id=$1 ORDER BY is_primary DESC, id")
        .bind(id)
        .fetch_all(&state.db)
        .await?;

    // Identifiants : tout sauf les secrets.
    let mut creds = serde_json::Map::new();
    let mut has_password = false;
    if let Some(o) = svc.credentials.as_object() {
        for (k, v) in o {
            if k == "password_enc" {
                has_password = true;
                continue;
            }
            if k == "password" || k.ends_with("_enc") || k.contains("token") || k.contains("secret") {
                continue;
            }
            if matches!(v, Value::String(s) if !s.is_empty()) || v.is_number() {
                creds.insert(k.clone(), v.clone());
            }
        }
    }

    let templates: Vec<OsTemplate> = match svc.server_id {
        Some(sid) if caps.reinstall => sqlx::query_as(
            "SELECT * FROM os_templates WHERE server_id=$1 AND visible ORDER BY family, sort, name",
        )
        .bind(sid)
        .fetch_all(&state.db)
        .await?,
        _ => vec![],
    };
    let mut groups: Vec<TemplateGroup> = vec![];
    for t in templates {
        match groups.iter_mut().find(|g| g.family == t.family) {
            Some(g) => g.items.push(t),
            None => groups.push(TemplateGroup { family: t.family.clone(), label: family_label(&t.family), items: vec![t] }),
        }
    }

    let unpaid: Option<(i64, String, rust_decimal::Decimal, chrono::NaiveDate)> = sqlx::query_as(
        "SELECT DISTINCT i.id, i.number, i.total, i.due_date FROM invoices i JOIN invoice_items it ON it.invoice_id = i.id \
         WHERE it.service_id = $1 AND i.status = 'unpaid' ORDER BY i.due_date LIMIT 1",
    )
    .bind(id)
    .fetch_optional(&state.db)
    .await?;

    let events: Vec<(String, String, chrono::DateTime<chrono::Utc>, Option<String>)> = sqlx::query_as(
        "SELECT e.action, e.message, e.created_at, \
           CASE WHEN u.id IS NULL THEN NULL WHEN u.role = 'admin' AND u.id <> $2 THEN 'Équipe' \
                ELSE NULLIF(trim(u.first_name || ' ' || u.last_name), '') END \
         FROM service_events e LEFT JOIN users u ON u.id = e.user_id \
         WHERE e.service_id = $1 ORDER BY e.id DESC LIMIT 200",
    )
    .bind(id)
    .bind(svc.user_id)
    .fetch_all(&state.db)
    .await?;
    let admin_view = user.is_admin();
    let events: Vec<Value> = events
        .into_iter()
        .map(|(a, m, t, who)| {
            let m = if admin_view { m } else { client_event_message(&a, m) };
            json!({ "action": a, "message": m, "at": t, "who": who })
        })
        .collect();

    let owner: Option<(String, String)> = if svc.user_id != user.id {
        sqlx::query_as("SELECT email, trim(first_name || ' ' || last_name) FROM users WHERE id=$1")
            .bind(svc.user_id)
            .fetch_optional(&state.db)
            .await?
    } else {
        None
    };

    let actionable = is_actionable(&svc) && module.is_some();
    let mut c = tera::Context::new();
    c.insert("service", &svc);
    c.insert("name", &display_name(&svc));
    c.insert("product_name", &product.as_ref().map(|p| p.0.clone()));
    c.insert("caps", &caps);
    c.insert("has_module", &module.is_some());
    c.insert("server_kind", &server_kind);
    c.insert("ips", &ips);
    c.insert("primary_ip", &ips.first().map(|i| i.address.clone()));
    c.insert("creds", &creds);
    c.insert("has_password", &has_password);
    c.insert("template_groups", &groups);
    c.insert("unpaid", &unpaid.map(|(iid, num, total, due)| json!({"id": iid, "number": num, "total": total, "due_date": due})));
    c.insert("events", &events);
    c.insert("actionable", &actionable);
    c.insert("read_only", &!actionable);
    c.insert("confirm_word", &confirm_word(&svc));
    c.insert("owner", &owner.map(|(e, n)| json!({"email": e, "name": n})));
    c.insert("cancellable", &matches!(svc.status.as_str(), "active" | "suspended" | "pending"));
    theme::render(&state, &ctx, "client/service/show.html", c).await
}

// ---------------------------------------------------------------------------
// Statut / mot de passe
// ---------------------------------------------------------------------------

fn pct(used: u64, total: u64) -> f64 {
    if total == 0 { 0.0 } else { ((used as f64 / total as f64) * 1000.0).round() / 10.0 }
}

async fn status_json(State(state): State<AppState>, AuthUser(user, _ctx): AuthUser, Path(id): Path<i64>) -> JResult {
    let svc = load_service(&state, &user, id).await?;
    if !is_actionable(&svc) {
        return Ok(Json(json!({ "state": svc.status, "read_only": true })));
    }
    let Some((_, m)) = module_for(&state, &svc).await? else {
        return Ok(Json(json!({ "state": "unknown", "read_only": true })));
    };
    if !m.capabilities().stats && !m.capabilities().power {
        return Ok(Json(json!({ "state": "unknown", "stats": false })));
    }
    match tokio::time::timeout(Duration::from_secs(15), m.status(&svc)).await {
        Ok(Ok(st)) => Ok(Json(json!({
            "state": st.state,
            "stats": m.capabilities().stats,
            "cpu_percent": (st.cpu_percent * 10.0).round() / 10.0,
            "cpu_cores": st.cpu_cores,
            "mem_used": st.mem_used, "mem_total": st.mem_total, "mem_pct": pct(st.mem_used, st.mem_total),
            "disk_used": st.disk_used, "disk_total": st.disk_total, "disk_pct": pct(st.disk_used, st.disk_total),
            "net_in": st.net_in, "net_out": st.net_out,
            "uptime": st.uptime,
        }))),
        Ok(Err(e)) => Err(JsonErr(StatusCode::BAD_GATEWAY, remote_err(id, &e, user.is_admin()))),
        Err(_) => Err(JsonErr(StatusCode::GATEWAY_TIMEOUT, "Le serveur distant ne répond pas.".into())),
    }
}

async fn password_json(State(state): State<AppState>, AuthUser(user, _ctx): AuthUser, Path(id): Path<i64>) -> JResult {
    let svc = load_service(&state, &user, id).await?;
    if matches!(svc.status.as_str(), "terminated" | "cancelled") {
        return Err(JsonErr(StatusCode::CONFLICT, "Service résilié.".into()));
    }
    let pw = provisioning::decrypt_password(&state, &svc).ok_or_else(|| JsonErr(StatusCode::NOT_FOUND, "Aucun mot de passe enregistré.".into()))?;
    Ok(Json(json!({ "password": pw })))
}

// ---------------------------------------------------------------------------
// Alimentation / commande
// ---------------------------------------------------------------------------

static POWER_LAST: Lazy<Mutex<HashMap<i64, Instant>>> = Lazy::new(Default::default);
const POWER_COOLDOWN: Duration = Duration::from_secs(5);

fn power_label(a: PowerAction) -> &'static str {
    match a {
        PowerAction::Start => "Démarrage",
        PowerAction::Stop => "Arrêt forcé",
        PowerAction::Restart => "Redémarrage",
        PowerAction::Shutdown => "Arrêt",
        PowerAction::Kill => "Arrêt forcé (kill)",
    }
}

async fn power(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Path((id, action)): Path<(i64, String)>) -> JResult {
    let act = PowerAction::parse(&action).ok_or_else(|| JsonErr::bad("Action inconnue."))?;
    let (svc, m, caps) = actionable_module(&state, &user, id).await?;
    if !caps.power {
        return Err(JsonErr::bad("La gestion de l'alimentation n'est pas disponible pour ce service."));
    }
    {
        let mut map = POWER_LAST.lock().expect("verrou");
        let now = Instant::now();
        map.retain(|_, t| now.duration_since(*t) < Duration::from_secs(60));
        if let Some(t) = map.get(&id) {
            let left = POWER_COOLDOWN.saturating_sub(now.duration_since(*t));
            if !left.is_zero() {
                return Err(JsonErr(
                    StatusCode::TOO_MANY_REQUESTS,
                    format!("Veuillez patienter {} s avant une nouvelle action.", left.as_secs().max(1)),
                ));
            }
        }
        map.insert(id, now);
    }
    match m.power(&svc, act).await {
        Ok(()) => {
            provisioning::event(&state, id, Some(user.id), &format!("power.{action}"), &format!("{} demandé", power_label(act))).await;
            ctx.log(&state, "service.power", json!({"service_id": id, "action": action})).await;
            Ok(Json(json!({ "ok": true, "message": format!("{} demandé.", power_label(act)) })))
        }
        Err(e) => {
            provisioning::event(&state, id, Some(user.id), &format!("power.{action}"), &format!("{} : échec", power_label(act))).await;
            Err(JsonErr(StatusCode::BAD_GATEWAY, remote_err(id, &e, user.is_admin())))
        }
    }
}

#[derive(Deserialize)]
struct CommandBody {
    command: String,
}

async fn command(State(state): State<AppState>, AuthUser(user, _ctx): AuthUser, Path(id): Path<i64>, Json(b): Json<CommandBody>) -> JResult {
    let (svc, m, caps) = actionable_module(&state, &user, id).await?;
    if !caps.command {
        return Err(JsonErr::bad("L'envoi de commandes n'est pas disponible pour ce service."));
    }
    let cmd = b.command.trim();
    if cmd.is_empty() || cmd.len() > 2000 {
        return Err(JsonErr::bad("Commande vide ou trop longue."));
    }
    m.send_command(&svc, cmd).await.map_err(|e| JsonErr(StatusCode::BAD_GATEWAY, remote_err(id, &e, user.is_admin())))?;
    Ok(Json(json!({ "ok": true })))
}

// ---------------------------------------------------------------------------
// Réinstallation (tâche de fond + mot de passe affiché une seule fois)
// ---------------------------------------------------------------------------

enum JobState {
    Running,
    Done(String),
    Failed(String),
}

struct ReinstallJob {
    user_id: i64,
    started: Instant,
    state: JobState,
}

static REINSTALL_JOBS: Lazy<Mutex<HashMap<i64, ReinstallJob>>> = Lazy::new(Default::default);

#[derive(Deserialize)]
struct ReinstallBody {
    template_id: Option<i64>,
    confirm: String,
}

async fn reinstall(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Path(id): Path<i64>, Json(b): Json<ReinstallBody>) -> JResult {
    let (svc, _m, caps) = actionable_module(&state, &user, id).await?;
    if !caps.reinstall {
        return Err(JsonErr::bad("La réinstallation n'est pas disponible pour ce service."));
    }
    if b.confirm.trim() != confirm_word(&svc) {
        return Err(JsonErr::bad("La confirmation ne correspond pas : saisissez exactement le nom indiqué."));
    }
    let template_id = match b.template_id {
        Some(tid) => {
            let ok: Option<(i64,)> = sqlx::query_as("SELECT id FROM os_templates WHERE id=$1 AND server_id=$2 AND visible")
                .bind(tid)
                .bind(svc.server_id)
                .fetch_optional(&state.db)
                .await
                .map_err(AppError::from)?;
            if ok.is_none() {
                return Err(JsonErr::bad("Modèle d'installation invalide."));
            }
            Some(tid)
        }
        None if caps.templates => return Err(JsonErr::bad("Choisissez un système à installer.")),
        None => None,
    };
    {
        let mut jobs = REINSTALL_JOBS.lock().expect("verrou");
        jobs.retain(|_, j| j.started.elapsed() < Duration::from_secs(3600));
        if matches!(jobs.get(&id), Some(j) if matches!(j.state, JobState::Running)) {
            return Err(JsonErr(StatusCode::CONFLICT, "Une réinstallation est déjà en cours.".into()));
        }
        jobs.insert(id, ReinstallJob { user_id: user.id, started: Instant::now(), state: JobState::Running });
    }
    ctx.log(&state, "service.reinstall", json!({"service_id": id, "template_id": template_id})).await;
    let st = state.clone();
    let uid = user.id;
    let admin = user.is_admin();
    tokio::spawn(async move {
        let res = provisioning::reinstall(&st, id, template_id, Some(uid)).await;
        let new_state = match res {
            Ok(pw) => JobState::Done(pw),
            Err(e) => JobState::Failed(remote_err(id, &e, admin)),
        };
        if let Some(j) = REINSTALL_JOBS.lock().expect("verrou").get_mut(&id) {
            j.state = new_state;
        }
    });
    Ok(Json(json!({ "ok": true, "message": "Réinstallation lancée." })))
}

async fn reinstall_status(State(state): State<AppState>, AuthUser(user, _ctx): AuthUser, Path(id): Path<i64>) -> JResult {
    load_service(&state, &user, id).await?;
    let mut jobs = REINSTALL_JOBS.lock().expect("verrou");
    let Some(job) = jobs.get(&id) else {
        return Ok(Json(json!({ "state": "none" })));
    };
    let out = match &job.state {
        JobState::Running => json!({ "state": "running", "elapsed": job.started.elapsed().as_secs() }),
        JobState::Done(pw) if job.user_id == user.id => json!({ "state": "done", "password": pw }),
        JobState::Done(_) => json!({ "state": "done" }),
        JobState::Failed(msg) => json!({ "state": "failed", "error": msg }),
    };
    // Le résultat n'est délivré qu'une fois (mot de passe affiché une seule fois).
    if !matches!(job.state, JobState::Running) && job.user_id == user.id {
        jobs.remove(&id);
    }
    Ok(Json(out))
}

// ---------------------------------------------------------------------------
// Paramètres
// ---------------------------------------------------------------------------

async fn reset_password(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Path(id): Path<i64>) -> JResult {
    let (svc, m, caps) = actionable_module(&state, &user, id).await?;
    if !caps.reset_password {
        return Err(JsonErr::bad("La réinitialisation du mot de passe n'est pas disponible pour ce service."));
    }
    let pw = crate::crypto::random_password(16);
    if let Err(e) = m.reset_password(&svc, &pw).await {
        provisioning::event(&state, id, Some(user.id), "password.reset", "Réinitialisation du mot de passe : échec").await;
        return Err(JsonErr(StatusCode::BAD_GATEWAY, remote_err(id, &e, user.is_admin())));
    }
    let enc = crate::crypto::encrypt(&state.cfg.app_key, &pw);
    sqlx::query(
        "UPDATE services SET credentials = jsonb_set(credentials - 'password', '{password_enc}', to_jsonb($2::text), true), updated_at = now() WHERE id=$1",
    )
    .bind(id)
    .bind(enc)
    .execute(&state.db)
    .await
    .map_err(AppError::from)?;
    provisioning::event(&state, id, Some(user.id), "password.reset", "Mot de passe réinitialisé").await;
    ctx.log(&state, "service.password_reset", json!({"service_id": id})).await;
    Ok(Json(json!({ "ok": true, "password": pw })))
}

#[derive(Deserialize)]
struct HostnameForm {
    hostname: String,
}

async fn set_hostname(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Path(id): Path<i64>, Form(f): Form<HostnameForm>) -> AppResult<Response> {
    let back = svc_url(id, "settings");
    let (svc, m, caps) = match actionable_module_form(&state, &user, id).await? {
        Ok(x) => x,
        Err(msg) => {
            ctx.flash(&state, "error", msg).await;
            return Ok(Redirect::to(&back).into_response());
        }
    };
    let h = f.hostname.trim().trim_end_matches('.').to_lowercase();
    if !caps.hostname {
        ctx.flash(&state, "error", "Le changement de nom d'hôte n'est pas disponible pour ce service.").await;
    } else if !valid_hostname(&h) {
        ctx.flash(&state, "error", "Nom d'hôte invalide (lettres, chiffres, tirets et points uniquement).").await;
    } else if h == svc.hostname {
        ctx.flash(&state, "info", "Le nom d'hôte est inchangé.").await;
    } else {
        match m.set_hostname(&svc, &h).await {
            Ok(()) => {
                sqlx::query("UPDATE services SET hostname=$2, updated_at=now() WHERE id=$1").bind(id).bind(&h).execute(&state.db).await?;
                provisioning::event(&state, id, Some(user.id), "hostname", &format!("Nom d'hôte : {} → {h}", svc.hostname)).await;
                ctx.flash(&state, "success", "Nom d'hôte mis à jour.").await;
            }
            Err(e) => ctx.flash(&state, "error", remote_err(id, &e, user.is_admin())).await,
        }
    }
    Ok(Redirect::to(&back).into_response())
}

#[derive(Deserialize)]
struct LabelForm {
    label: String,
}

async fn set_label(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Path(id): Path<i64>, Form(f): Form<LabelForm>) -> AppResult<Response> {
    let svc = load_service(&state, &user, id).await?;
    let label: String = f.label.trim().chars().take(100).collect();
    if svc.status == "terminated" {
        ctx.flash(&state, "error", "Ce service est résilié.").await;
    } else if label != svc.label {
        sqlx::query("UPDATE services SET label=$2, updated_at=now() WHERE id=$1").bind(id).bind(&label).execute(&state.db).await?;
        provisioning::event(&state, id, Some(user.id), "label", &format!("Libellé : « {label} »")).await;
        ctx.flash(&state, "success", "Libellé mis à jour.").await;
    }
    Ok(Redirect::to(&svc_url(id, "settings")).into_response())
}

#[derive(Deserialize)]
struct RdnsForm {
    ip_id: i64,
    #[serde(default)]
    rdns: String,
}

async fn set_rdns(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Path(id): Path<i64>, Form(f): Form<RdnsForm>) -> AppResult<Response> {
    let back = svc_url(id, "settings");
    let svc = load_service(&state, &user, id).await?;
    let caps = module_for(&state, &svc).await?.map(|(_, m)| m.capabilities()).unwrap_or_default();
    let rdns = f.rdns.trim().trim_end_matches('.').to_lowercase();
    if !is_actionable(&svc) {
        ctx.flash(&state, "error", "Ce service n'est pas actif : aucune action n'est possible.").await;
    } else if !caps.rdns {
        ctx.flash(&state, "error", "La gestion du reverse DNS n'est pas disponible pour ce service.").await;
    } else if !rdns.is_empty() && (!valid_hostname(&rdns) || !rdns.contains('.')) {
        ctx.flash(&state, "error", "Reverse DNS invalide : indiquez un nom de domaine complet (ex. srv.exemple.fr).").await;
    } else {
        let r = sqlx::query("UPDATE ip_addresses SET rdns=$3 WHERE id=$1 AND service_id=$2 RETURNING address")
            .bind(f.ip_id)
            .bind(id)
            .bind(&rdns)
            .fetch_optional(&state.db)
            .await?;
        match r {
            Some(row) => {
                let addr: String = sqlx::Row::get(&row, 0);
                let msg = if rdns.is_empty() { format!("rDNS de {addr} supprimé") } else { format!("rDNS de {addr} : {rdns}") };
                provisioning::event(&state, id, Some(user.id), "rdns", &msg).await;
                ctx.flash(&state, "success", "Reverse DNS enregistré. La propagation peut prendre quelques minutes.").await;
            }
            None => ctx.flash(&state, "error", "Adresse IP introuvable pour ce service.").await,
        }
    }
    Ok(Redirect::to(&back).into_response())
}

#[derive(Deserialize)]
struct CancelForm {
    #[serde(default)]
    reason: String,
    #[serde(default)]
    confirm: Option<String>,
}

async fn request_cancel(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Path(id): Path<i64>, Form(f): Form<CancelForm>) -> AppResult<Response> {
    let svc = load_service(&state, &user, id).await?;
    let reason: String = f.reason.trim().chars().take(1000).collect();
    if !matches!(svc.status.as_str(), "active" | "suspended" | "pending") {
        ctx.flash(&state, "error", "Ce service ne peut pas être annulé.").await;
    } else if svc.cancel_requested {
        ctx.flash(&state, "info", "Une demande d'annulation est déjà enregistrée.").await;
    } else if f.confirm.is_none() {
        ctx.flash(&state, "error", "Cochez la case de confirmation pour demander l'annulation.").await;
    } else if reason.len() < 3 {
        ctx.flash(&state, "error", "Merci d'indiquer la raison de l'annulation.").await;
    } else {
        sqlx::query("UPDATE services SET cancel_requested=TRUE, cancel_reason=$2, updated_at=now() WHERE id=$1")
            .bind(id)
            .bind(&reason)
            .execute(&state.db)
            .await?;
        let when = svc.next_due.map(|d| d.format("%d/%m/%Y").to_string()).unwrap_or_else(|| "la prochaine échéance".into());
        provisioning::event(&state, id, Some(user.id), "cancel.request", &format!("Annulation demandée à l'échéance ({when}) : {reason}")).await;
        ctx.log(&state, "service.cancel_request", json!({"service_id": id})).await;
        ctx.flash(&state, "success", format!("Demande d'annulation enregistrée : le service sera résilié à l'échéance ({when}).")).await;
    }
    Ok(Redirect::to(&svc_url(id, "settings")).into_response())
}

async fn revoke_cancel(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Path(id): Path<i64>) -> AppResult<Response> {
    let svc = load_service(&state, &user, id).await?;
    if svc.cancel_requested && matches!(svc.status.as_str(), "active" | "suspended" | "pending") {
        sqlx::query("UPDATE services SET cancel_requested=FALSE, cancel_reason='', updated_at=now() WHERE id=$1").bind(id).execute(&state.db).await?;
        provisioning::event(&state, id, Some(user.id), "cancel.revoke", "Demande d'annulation retirée").await;
        ctx.flash(&state, "success", "Demande d'annulation retirée.").await;
    }
    Ok(Redirect::to(&svc_url(id, "settings")).into_response())
}

// ---------------------------------------------------------------------------
// Sauvegardes (JSON)
// ---------------------------------------------------------------------------

async fn backups_list(State(state): State<AppState>, AuthUser(user, _ctx): AuthUser, Path(id): Path<i64>) -> JResult {
    let (svc, m, caps) = actionable_module(&state, &user, id).await?;
    if !caps.backups {
        return Err(JsonErr::bad("Les sauvegardes ne sont pas disponibles pour ce service."));
    }
    let list = m.backups_list(&svc).await.map_err(|e| JsonErr(StatusCode::BAD_GATEWAY, remote_err(id, &e, user.is_admin())))?;
    Ok(Json(json!({ "backups": list })))
}

#[derive(Deserialize)]
struct BackupBody {
    #[serde(default)]
    name: String,
}

async fn backup_create(State(state): State<AppState>, AuthUser(user, _ctx): AuthUser, Path(id): Path<i64>, Json(b): Json<BackupBody>) -> JResult {
    let (svc, m, caps) = actionable_module(&state, &user, id).await?;
    if !caps.backups {
        return Err(JsonErr::bad("Les sauvegardes ne sont pas disponibles pour ce service."));
    }
    let mut name: String = b.name.trim().chars().filter(|c| !c.is_control()).take(100).collect();
    if name.is_empty() {
        name = format!("Sauvegarde du {}", chrono::Local::now().format("%d/%m/%Y %H:%M"));
    }
    m.backup_create(&svc, &name).await.map_err(|e| JsonErr(StatusCode::BAD_GATEWAY, remote_err(id, &e, user.is_admin())))?;
    provisioning::event(&state, id, Some(user.id), "backup.create", &format!("Sauvegarde « {name} » lancée")).await;
    Ok(Json(json!({ "ok": true, "message": "Sauvegarde lancée." })))
}

async fn backup_restore(State(state): State<AppState>, AuthUser(user, _ctx): AuthUser, Path((id, bid)): Path<(i64, String)>) -> JResult {
    let (svc, m, caps) = actionable_module(&state, &user, id).await?;
    if !valid_backup_id(&bid) {
        return Err(JsonErr::bad("Identifiant de sauvegarde invalide."));
    }
    if !caps.backups {
        return Err(JsonErr::bad("Les sauvegardes ne sont pas disponibles pour ce service."));
    }
    m.backup_restore(&svc, &bid).await.map_err(|e| JsonErr(StatusCode::BAD_GATEWAY, remote_err(id, &e, user.is_admin())))?;
    provisioning::event(&state, id, Some(user.id), "backup.restore", &format!("Restauration de la sauvegarde {bid}")).await;
    Ok(Json(json!({ "ok": true, "message": "Restauration lancée." })))
}

async fn backup_delete(State(state): State<AppState>, AuthUser(user, _ctx): AuthUser, Path((id, bid)): Path<(i64, String)>) -> JResult {
    let (svc, m, caps) = actionable_module(&state, &user, id).await?;
    if !valid_backup_id(&bid) {
        return Err(JsonErr::bad("Identifiant de sauvegarde invalide."));
    }
    if !caps.backups {
        return Err(JsonErr::bad("Les sauvegardes ne sont pas disponibles pour ce service."));
    }
    m.backup_delete(&svc, &bid).await.map_err(|e| JsonErr(StatusCode::BAD_GATEWAY, remote_err(id, &e, user.is_admin())))?;
    provisioning::event(&state, id, Some(user.id), "backup.delete", &format!("Suppression de la sauvegarde {bid}")).await;
    Ok(Json(json!({ "ok": true, "message": "Sauvegarde supprimée." })))
}

// ---------------------------------------------------------------------------
// Fichiers
// ---------------------------------------------------------------------------

/// Normalise un chemin distant : commence par "/", sans "." ni "..", sans slash final.
fn norm_path(p: &str) -> String {
    let p = p.replace('\\', "/");
    let mut parts: Vec<&str> = vec![];
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    format!("/{}", parts.join("/"))
}

fn join_path(dir: &str, name: &str) -> String {
    let d = norm_path(dir);
    if d == "/" { format!("/{name}") } else { format!("{d}/{name}") }
}

fn parent_dir(path: &str) -> String {
    let p = norm_path(path);
    match p.rfind('/') {
        Some(0) | None => "/".into(),
        Some(i) => p[..i].to_string(),
    }
}

fn valid_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 255 && n != "." && n != ".." && !n.contains('/') && !n.contains('\\') && !n.chars().any(|c| c.is_control())
}

fn files_url(id: i64, dir: &str) -> String {
    format!("/client/services/{id}/files?dir={}", urlencoding::encode(&norm_path(dir)))
}

/// Contexte commun (en-tête de service) des pages fichiers.
async fn files_guard(state: &AppState, user: &User, id: i64) -> AppResult<(Service, Box<dyn Provisioner>)> {
    let svc = load_service(state, user, id).await?;
    if !is_actionable(&svc) {
        return Err(AppError::bad("Ce service n'est pas actif : le gestionnaire de fichiers est indisponible."));
    }
    let (_, m) = module_for(state, &svc).await?.ok_or_else(|| AppError::bad("Ce service n'est rattaché à aucun serveur."))?;
    if !m.capabilities().files {
        return Err(AppError::bad("Le gestionnaire de fichiers n'est pas disponible pour ce service."));
    }
    Ok((svc, m))
}

#[derive(Deserialize, Default)]
struct DirQuery {
    #[serde(default)]
    dir: String,
}

async fn files_page(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Path(id): Path<i64>, Query(q): Query<DirQuery>) -> AppResult<Response> {
    let (svc, m) = files_guard(&state, &user, id).await?;
    let dir = norm_path(&q.dir);
    let (mut entries, error) = match m.files_list(&svc, &dir).await {
        Ok(e) => (e, None),
        Err(e) => (vec![], Some(remote_err(id, &e, user.is_admin()))),
    };
    entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    let entries: Vec<Value> = entries
        .into_iter()
        .map(|e| {
            let path = join_path(&dir, &e.name);
            json!({
                "name": e.name, "is_dir": e.is_dir, "size": e.size, "modified": e.modified, "mime": e.mime,
                "path": path,
                "editable": !e.is_dir && e.size <= 4 * 1024 * 1024,
            })
        })
        .collect();
    let mut crumbs = vec![json!({"name": "racine", "path": "/"})];
    let mut acc = String::new();
    for seg in dir.split('/').filter(|s| !s.is_empty()) {
        acc.push('/');
        acc.push_str(seg);
        crumbs.push(json!({"name": seg, "path": acc.clone()}));
    }
    let mut c = tera::Context::new();
    c.insert("service", &svc);
    c.insert("name", &display_name(&svc));
    c.insert("sub_title", "Fichiers");
    c.insert("dir", &dir);
    c.insert("parent", &parent_dir(&dir));
    c.insert("crumbs", &crumbs);
    c.insert("entries", &entries);
    c.insert("error", &error);
    theme::render(&state, &ctx, "client/service/files.html", c).await
}

#[derive(Deserialize)]
struct PathQuery {
    path: String,
}

async fn file_edit(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Path(id): Path<i64>, Query(q): Query<PathQuery>) -> AppResult<Response> {
    let (svc, m) = files_guard(&state, &user, id).await?;
    let path = norm_path(&q.path);
    if path == "/" {
        return Err(AppError::bad("Chemin invalide."));
    }
    let dir = parent_dir(&path);
    let content = match m.file_read(&svc, &path).await {
        Ok(c) => c,
        Err(e) => {
            ctx.flash(&state, "error", remote_err(id, &e, user.is_admin())).await;
            return Ok(Redirect::to(&files_url(id, &dir)).into_response());
        }
    };
    let mut c = tera::Context::new();
    c.insert("service", &svc);
    c.insert("name", &display_name(&svc));
    c.insert("sub_title", "Fichiers");
    c.insert("path", &path);
    c.insert("dir", &dir);
    c.insert("name", path.rsplit('/').next().unwrap_or(""));
    c.insert("content", &content);
    theme::render(&state, &ctx, "client/service/file_edit.html", c).await
}

#[derive(Deserialize)]
struct SaveForm {
    path: String,
    #[serde(default)]
    content: String,
}

async fn file_save(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Path(id): Path<i64>, Form(f): Form<SaveForm>) -> AppResult<Response> {
    let (svc, m) = files_guard(&state, &user, id).await?;
    let path = norm_path(&f.path);
    if path == "/" {
        return Err(AppError::bad("Chemin invalide."));
    }
    // Les navigateurs envoient des CRLF dans les textarea : on conserve des fins de ligne Unix.
    let content = f.content.replace("\r\n", "\n");
    match m.file_write(&svc, &path, &content).await {
        Ok(()) => {
            provisioning::event(&state, id, Some(user.id), "files.write", &format!("Fichier modifié : {path}")).await;
            ctx.flash(&state, "success", "Fichier enregistré.").await;
        }
        Err(e) => ctx.flash(&state, "error", remote_err(id, &e, user.is_admin())).await,
    }
    Ok(Redirect::to(&format!("/client/services/{id}/files/edit?path={}", urlencoding::encode(&path))).into_response())
}

#[derive(Deserialize)]
struct NameForm {
    dir: String,
    name: String,
}

async fn file_new(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Path(id): Path<i64>, Form(f): Form<NameForm>) -> AppResult<Response> {
    let (svc, m) = files_guard(&state, &user, id).await?;
    let name = f.name.trim();
    if !valid_name(name) {
        ctx.flash(&state, "error", "Nom de fichier invalide.").await;
        return Ok(Redirect::to(&files_url(id, &f.dir)).into_response());
    }
    let path = join_path(&f.dir, name);
    match m.file_write(&svc, &path, "").await {
        Ok(()) => {
            provisioning::event(&state, id, Some(user.id), "files.create", &format!("Fichier créé : {path}")).await;
            Ok(Redirect::to(&format!("/client/services/{id}/files/edit?path={}", urlencoding::encode(&path))).into_response())
        }
        Err(e) => {
            ctx.flash(&state, "error", remote_err(id, &e, user.is_admin())).await;
            Ok(Redirect::to(&files_url(id, &f.dir)).into_response())
        }
    }
}

async fn file_mkdir(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Path(id): Path<i64>, Form(f): Form<NameForm>) -> AppResult<Response> {
    let (svc, m) = files_guard(&state, &user, id).await?;
    let name = f.name.trim();
    let dir = norm_path(&f.dir);
    if !valid_name(name) {
        ctx.flash(&state, "error", "Nom de dossier invalide.").await;
    } else {
        match m.file_mkdir(&svc, &dir, name).await {
            Ok(()) => {
                provisioning::event(&state, id, Some(user.id), "files.mkdir", &format!("Dossier créé : {}", join_path(&dir, name))).await;
                ctx.flash(&state, "success", "Dossier créé.").await;
            }
            Err(e) => ctx.flash(&state, "error", remote_err(id, &e, user.is_admin())).await,
        }
    }
    Ok(Redirect::to(&files_url(id, &dir)).into_response())
}

#[derive(Deserialize)]
struct RenameForm {
    dir: String,
    from: String,
    to: String,
}

async fn file_rename(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Path(id): Path<i64>, Form(f): Form<RenameForm>) -> AppResult<Response> {
    let (svc, m) = files_guard(&state, &user, id).await?;
    let dir = norm_path(&f.dir);
    let (from, to) = (f.from.trim(), f.to.trim());
    if !valid_name(from) || !valid_name(to) {
        ctx.flash(&state, "error", "Nom invalide.").await;
    } else if from != to {
        match m.file_rename(&svc, &dir, from, to).await {
            Ok(()) => {
                provisioning::event(&state, id, Some(user.id), "files.rename", &format!("{} renommé en {to}", join_path(&dir, from))).await;
                ctx.flash(&state, "success", "Élément renommé.").await;
            }
            Err(e) => ctx.flash(&state, "error", remote_err(id, &e, user.is_admin())).await,
        }
    }
    Ok(Redirect::to(&files_url(id, &dir)).into_response())
}

async fn file_delete(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Path(id): Path<i64>, Form(fields): Form<Vec<(String, String)>>) -> AppResult<Response> {
    let (svc, m) = files_guard(&state, &user, id).await?;
    let dir = norm_path(fields.iter().find(|(k, _)| k == "dir").map(|(_, v)| v.as_str()).unwrap_or("/"));
    let names: Vec<String> = fields
        .iter()
        .filter(|(k, v)| k == "names" && valid_name(v.trim()))
        .map(|(_, v)| v.trim().to_string())
        .collect();
    if names.is_empty() {
        ctx.flash(&state, "error", "Aucun élément sélectionné.").await;
    } else {
        match m.file_delete(&svc, &dir, &names).await {
            Ok(()) => {
                provisioning::event(&state, id, Some(user.id), "files.delete", &format!("Supprimé dans {dir} : {}", names.join(", "))).await;
                ctx.flash(&state, "success", format!("{} élément(s) supprimé(s).", names.len())).await;
            }
            Err(e) => ctx.flash(&state, "error", remote_err(id, &e, user.is_admin())).await,
        }
    }
    Ok(Redirect::to(&files_url(id, &dir)).into_response())
}

async fn file_download(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Path(id): Path<i64>, Query(q): Query<PathQuery>) -> AppResult<Response> {
    let (svc, m) = files_guard(&state, &user, id).await?;
    let path = norm_path(&q.path);
    match m.file_download_url(&svc, &path).await {
        Ok(url) if url.starts_with("https://") || url.starts_with("http://") => Ok(Redirect::to(&url).into_response()),
        Ok(_) => Err(AppError::bad("Lien de téléchargement invalide.")),
        Err(e) => {
            ctx.flash(&state, "error", remote_err(id, &e, user.is_admin())).await;
            Ok(Redirect::to(&files_url(id, &parent_dir(&path))).into_response())
        }
    }
}

#[derive(Deserialize)]
struct UploadBody {
    dir: String,
}

async fn file_upload_url(State(state): State<AppState>, AuthUser(user, _ctx): AuthUser, Path(id): Path<i64>, Json(b): Json<UploadBody>) -> JResult {
    let (svc, m, caps) = actionable_module(&state, &user, id).await?;
    if !caps.files {
        return Err(JsonErr::bad("Le gestionnaire de fichiers n'est pas disponible pour ce service."));
    }
    let dir = norm_path(&b.dir);
    let url = m.file_upload_url(&svc, &dir).await.map_err(|e| JsonErr(StatusCode::BAD_GATEWAY, remote_err(id, &e, user.is_admin())))?;
    provisioning::event(&state, id, Some(user.id), "files.upload", &format!("Envoi de fichiers dans {dir}")).await;
    Ok(Json(json!({ "url": url, "dir": dir })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert_eq!(norm_path(""), "/");
        assert_eq!(norm_path("a/b/"), "/a/b");
        assert_eq!(norm_path("/a/../../b/./c"), "/b/c");
        assert_eq!(join_path("/", "x"), "/x");
        assert_eq!(join_path("/a", "x"), "/a/x");
        assert_eq!(parent_dir("/a/b"), "/a");
        assert_eq!(parent_dir("/a"), "/");
        assert!(valid_name("server.properties"));
        assert!(!valid_name("../x"));
        assert!(valid_hostname("srv1.example.com"));
        assert!(!valid_hostname("-bad.example"));
        assert!(!valid_hostname("bad_name"));
    }

    #[test]
    fn sauvegardes_et_evenements() {
        assert!(valid_backup_id("0b6c3f2e-1d2a-4c4b-9a39-3b8f1f0e6a11"));
        assert!(valid_backup_id("local:backup/vzdump-qemu-101-2024_01_01-00_00_00.vma.zst"));
        assert!(!valid_backup_id(".."));
        assert!(!valid_backup_id("a/../b"));
        assert!(!valid_backup_id("x?y=1"));
        assert!(!valid_backup_id(""));
        assert_eq!(client_event_message("provision", "ok".into()), "ok");
        assert!(!client_event_message("provision.failed", "apipass=secret".into()).contains("secret"));
    }
}

//! Tickets côté client. (agent auth)
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::AuthUser;
use crate::error::{AppError, AppResult};
use crate::models::Ticket;
use crate::state::AppState;
use crate::theme;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/client/tickets", get(list))
        .route("/client/tickets/new", get(new_page).post(create))
        .route("/client/tickets/{id}", get(show))
        .route("/client/tickets/{id}/reply", post(reply))
        .route("/client/tickets/{id}/close", post(close))
        .route("/client/tickets/{id}/reopen", post(reopen))
}

// ---------------------------------------------------------------------------
// Référentiels partagés avec l'admin
// ---------------------------------------------------------------------------

pub const DEPARTMENTS: &[(&str, &str)] =
    &[("support", "Support"), ("billing", "Facturation"), ("sales", "Commercial"), ("technical", "Technique")];
pub const PRIORITIES: &[(&str, &str)] = &[("low", "Basse"), ("normal", "Normale"), ("high", "Haute"), ("urgent", "Urgente")];
pub const STATUSES: &[(&str, &str)] =
    &[("open", "Ouvert"), ("answered", "Répondu"), ("customer_reply", "Réponse client"), ("closed", "Fermé")];

pub const MAX_BODY: usize = 20_000;
pub const MAX_SUBJECT: usize = 200;

pub fn is_department(s: &str) -> bool {
    DEPARTMENTS.iter().any(|(k, _)| *k == s)
}
pub fn is_priority(s: &str) -> bool {
    PRIORITIES.iter().any(|(k, _)| *k == s)
}
pub fn is_status(s: &str) -> bool {
    STATUSES.iter().any(|(k, _)| *k == s)
}

fn pairs(list: &[(&str, &str)]) -> Value {
    Value::Array(list.iter().map(|(k, l)| json!({"key": k, "label": l})).collect())
}
fn map(list: &[(&str, &str)]) -> Value {
    Value::Object(list.iter().map(|(k, l)| (k.to_string(), json!(l))).collect())
}

/// Insère les listes et libellés (départements, priorités, statuts) dans le contexte Tera.
pub fn insert_meta(c: &mut tera::Context) {
    c.insert("departments", &pairs(DEPARTMENTS));
    c.insert("priorities", &pairs(PRIORITIES));
    c.insert("statuses", &pairs(STATUSES));
    c.insert("department_labels", &map(DEPARTMENTS));
    c.insert("priority_labels", &map(PRIORITIES));
}

/// Normalise le corps d'un message (fins de ligne, espaces) ; None si vide.
pub fn clean_body(s: &str) -> Option<String> {
    let s = s.replace("\r\n", "\n").replace('\r', "\n");
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_string())
}

/// Messages d'un ticket avec nom d'auteur.
pub async fn messages_json(state: &AppState, ticket_id: i64) -> AppResult<Value> {
    Ok(sqlx::query_scalar(
        "SELECT COALESCE(json_agg(t), '[]'::json) FROM (\
           SELECT m.id, m.is_staff, m.body, m.created_at, m.user_id, \
                  COALESCE(NULLIF(trim(u.first_name || ' ' || u.last_name), ''), u.email, 'Utilisateur supprimé') AS author \
           FROM ticket_messages m LEFT JOIN users u ON u.id = m.user_id \
           WHERE m.ticket_id = $1 ORDER BY m.created_at, m.id) t",
    )
    .bind(ticket_id)
    .fetch_one(&state.db)
    .await?)
}

async fn owned_ticket(state: &AppState, id: i64, user_id: i64) -> AppResult<Ticket> {
    sqlx::query_as::<_, Ticket>("SELECT * FROM tickets WHERE id=$1 AND user_id=$2")
        .bind(id)
        .bind(user_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)
}

fn redirect(to: &str) -> AppResult<Response> {
    Ok(Redirect::to(to).into_response())
}

// ---------------------------------------------------------------------------
// Liste
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct ListQuery {
    status: Option<String>,
}

async fn list(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Query(q): Query<ListQuery>) -> AppResult<Response> {
    let status = q.status.unwrap_or_default();
    let filter = if status == "all" || is_status(&status) { status.clone() } else { "active".to_string() };
    let tickets: Value = sqlx::query_scalar(
        "SELECT COALESCE(json_agg(t), '[]'::json) FROM (\
           SELECT t.id, t.subject, t.department, t.priority, t.status, t.created_at, t.updated_at, \
                  s.label AS service_label, s.hostname AS service_hostname \
           FROM tickets t LEFT JOIN services s ON s.id = t.service_id AND s.user_id = t.user_id \
           WHERE t.user_id = $1 AND ( $2 = 'all' OR ($2 = 'active' AND t.status <> 'closed') OR t.status = $2 ) \
           ORDER BY (t.status = 'closed'), t.updated_at DESC LIMIT 500) t",
    )
    .bind(user.id)
    .bind(&filter)
    .fetch_one(&state.db)
    .await?;
    let counts: Vec<(String, i64)> = sqlx::query_as("SELECT status, COUNT(*) FROM tickets WHERE user_id=$1 GROUP BY status")
        .bind(user.id)
        .fetch_all(&state.db)
        .await?;
    let mut count_map = serde_json::Map::new();
    let mut total = 0i64;
    let mut active = 0i64;
    for (s, n) in counts {
        total += n;
        if s != "closed" {
            active += n;
        }
        count_map.insert(s, json!(n));
    }
    count_map.insert("all".into(), json!(total));
    count_map.insert("active".into(), json!(active));
    let mut c = tera::Context::new();
    insert_meta(&mut c);
    c.insert("tickets", &tickets);
    c.insert("filter", &filter);
    c.insert("counts", &Value::Object(count_map));
    theme::render(&state, &ctx, "client/tickets.html", c).await
}

// ---------------------------------------------------------------------------
// Création
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct NewQuery {
    service_id: Option<i64>,
    department: Option<String>,
}

#[derive(Deserialize, Default, serde::Serialize)]
struct NewForm {
    #[serde(default)]
    subject: String,
    #[serde(default)]
    department: String,
    #[serde(default)]
    priority: String,
    #[serde(default)]
    service_id: String,
    #[serde(default)]
    body: String,
}

async fn render_new(state: &AppState, ctx: &crate::auth::Ctx, user_id: i64, form: &NewForm, errors: Vec<String>) -> AppResult<Response> {
    let services: Value = sqlx::query_scalar(
        "SELECT COALESCE(json_agg(t), '[]'::json) FROM (\
           SELECT s.id, s.id::text AS sid, s.label, s.hostname, s.status, COALESCE(p.name, 'Service') AS product_name \
           FROM services s LEFT JOIN products p ON p.id = s.product_id \
           WHERE s.user_id=$1 AND s.status NOT IN ('terminated','cancelled') ORDER BY s.id DESC) t",
    )
    .bind(user_id)
    .fetch_one(&state.db)
    .await?;
    let mut c = tera::Context::new();
    insert_meta(&mut c);
    c.insert("services", &services);
    c.insert("form", form);
    c.insert("errors", &errors);
    theme::render(state, ctx, "client/tickets_new.html", c).await
}

async fn new_page(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Query(q): Query<NewQuery>) -> AppResult<Response> {
    let form = NewForm {
        department: q.department.filter(|d| is_department(d)).unwrap_or_else(|| "support".into()),
        priority: "normal".into(),
        service_id: q.service_id.map(|i| i.to_string()).unwrap_or_default(),
        ..Default::default()
    };
    render_new(&state, &ctx, user.id, &form, vec![]).await
}

async fn create(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Form(mut f): Form<NewForm>) -> AppResult<Response> {
    f.subject = f.subject.trim().chars().take(MAX_SUBJECT).collect();
    let mut errors = vec![];
    if f.subject.chars().count() < 3 {
        errors.push("Le sujet est obligatoire (3 caractères minimum).".to_string());
    }
    if !is_department(&f.department) {
        errors.push("Département invalide.".to_string());
    }
    if !is_priority(&f.priority) {
        errors.push("Priorité invalide.".to_string());
    }
    let body = clean_body(&f.body);
    match &body {
        None => errors.push("Le message est obligatoire.".to_string()),
        Some(b) if b.chars().count() > MAX_BODY => errors.push(format!("Le message est trop long ({MAX_BODY} caractères maximum).")),
        _ => {}
    }
    let mut service_id: Option<i64> = None;
    if !f.service_id.trim().is_empty() {
        match f.service_id.trim().parse::<i64>() {
            Ok(sid) => {
                let owned: Option<i64> = sqlx::query_scalar("SELECT id FROM services WHERE id=$1 AND user_id=$2")
                    .bind(sid)
                    .bind(user.id)
                    .fetch_optional(&state.db)
                    .await?;
                if owned.is_some() {
                    service_id = Some(sid);
                } else {
                    errors.push("Service invalide.".to_string());
                }
            }
            Err(_) => errors.push("Service invalide.".to_string()),
        }
    }
    // Anti-abus : 10 tickets max par heure.
    let recent: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tickets WHERE user_id=$1 AND created_at > now() - interval '1 hour'")
        .bind(user.id)
        .fetch_one(&state.db)
        .await?;
    if recent >= 10 {
        errors.push("Vous avez ouvert trop de tickets récemment. Merci de patienter avant d'en créer un nouveau.".to_string());
    }
    if !errors.is_empty() {
        return render_new(&state, &ctx, user.id, &f, errors).await;
    }
    let body = body.unwrap_or_default();
    let mut tx = state.db.begin().await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO tickets (user_id, service_id, subject, department, priority, status) VALUES ($1,$2,$3,$4,$5,'open') RETURNING id",
    )
    .bind(user.id)
    .bind(service_id)
    .bind(&f.subject)
    .bind(&f.department)
    .bind(&f.priority)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO ticket_messages (ticket_id, user_id, is_staff, body) VALUES ($1,$2,FALSE,$3)")
        .bind(id)
        .bind(user.id)
        .bind(&body)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    ctx.log(&state, "ticket.created", json!({"ticket_id": id})).await;
    ctx.flash(&state, "success", format!("Ticket #{id} ouvert. Notre équipe vous répondra rapidement.")).await;
    redirect(&format!("/client/tickets/{id}"))
}

// ---------------------------------------------------------------------------
// Consultation / réponse
// ---------------------------------------------------------------------------

async fn show(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Path(id): Path<i64>) -> AppResult<Response> {
    let ticket = owned_ticket(&state, id, user.id).await?;
    let messages = messages_json(&state, id).await?;
    let service: Option<Value> = match ticket.service_id {
        Some(sid) => sqlx::query_scalar(
            "SELECT json_build_object('id', s.id, 'label', s.label, 'hostname', s.hostname, 'product_name', COALESCE(p.name,'Service')) \
             FROM services s LEFT JOIN products p ON p.id = s.product_id WHERE s.id=$1 AND s.user_id=$2",
        )
        .bind(sid)
        .bind(user.id)
        .fetch_optional(&state.db)
        .await?,
        None => None,
    };
    let mut c = tera::Context::new();
    insert_meta(&mut c);
    c.insert("ticket", &ticket);
    c.insert("messages", &messages);
    c.insert("service", &service);
    theme::render(&state, &ctx, "client/tickets_show.html", c).await
}

#[derive(Deserialize)]
struct ReplyForm {
    #[serde(default)]
    body: String,
}

async fn reply(
    State(state): State<AppState>,
    AuthUser(user, ctx): AuthUser,
    Path(id): Path<i64>,
    Form(f): Form<ReplyForm>,
) -> AppResult<Response> {
    let ticket = owned_ticket(&state, id, user.id).await?;
    let back = format!("/client/tickets/{}", ticket.id);
    let Some(body) = clean_body(&f.body) else {
        ctx.flash(&state, "error", "Le message ne peut pas être vide.").await;
        return redirect(&back);
    };
    if body.chars().count() > MAX_BODY {
        ctx.flash(&state, "error", format!("Le message est trop long ({MAX_BODY} caractères maximum).")).await;
        return redirect(&back);
    }
    let mut tx = state.db.begin().await?;
    sqlx::query("INSERT INTO ticket_messages (ticket_id, user_id, is_staff, body) VALUES ($1,$2,FALSE,$3)")
        .bind(ticket.id)
        .bind(user.id)
        .bind(&body)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE tickets SET status='customer_reply', updated_at=now() WHERE id=$1")
        .bind(ticket.id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    ctx.log(&state, "ticket.reply", json!({"ticket_id": ticket.id})).await;
    ctx.flash(&state, "success", "Réponse envoyée.").await;
    redirect(&back)
}

async fn close(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Path(id): Path<i64>) -> AppResult<Response> {
    let ticket = owned_ticket(&state, id, user.id).await?;
    if ticket.status != "closed" {
        sqlx::query("UPDATE tickets SET status='closed', updated_at=now() WHERE id=$1").bind(ticket.id).execute(&state.db).await?;
        ctx.log(&state, "ticket.closed", json!({"ticket_id": ticket.id})).await;
        ctx.flash(&state, "success", "Ticket fermé.").await;
    }
    redirect(&format!("/client/tickets/{}", ticket.id))
}

async fn reopen(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, Path(id): Path<i64>) -> AppResult<Response> {
    let ticket = owned_ticket(&state, id, user.id).await?;
    if ticket.status == "closed" {
        sqlx::query("UPDATE tickets SET status='open', updated_at=now() WHERE id=$1").bind(ticket.id).execute(&state.db).await?;
        ctx.log(&state, "ticket.reopened", json!({"ticket_id": ticket.id})).await;
        ctx.flash(&state, "success", "Ticket rouvert.").await;
    }
    redirect(&format!("/client/tickets/{}", ticket.id))
}

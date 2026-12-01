//! Admin — tickets + annonces. (agent auth)
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::AdminUser;
use crate::client::tickets::{clean_body, insert_meta, is_department, is_priority, is_status, messages_json, MAX_BODY};
use crate::error::{AppError, AppResult};
use crate::models::{Ticket, User};
use crate::site::auth_routes::{base_url, mail_vars};
use crate::state::AppState;
use crate::{mail, theme};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/tickets", get(list))
        .route("/tickets/{id}", get(show))
        .route("/tickets/{id}/reply", post(reply))
        .route("/tickets/{id}/update", post(update))
        .route("/tickets/{id}/delete", post(delete))
        .route("/announcements", get(ann_list))
        .route("/announcements/new", get(ann_new).post(ann_create))
        .route("/announcements/{id}", get(ann_edit).post(ann_save))
        .route("/announcements/{id}/delete", post(ann_delete))
}

fn redirect(to: &str) -> AppResult<Response> {
    Ok(Redirect::to(to).into_response())
}

fn like_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

const PER_PAGE: i64 = 30;

// ---------------------------------------------------------------------------
// Tickets
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct ListQuery {
    status: Option<String>,
    priority: Option<String>,
    department: Option<String>,
    q: Option<String>,
    page: Option<i64>,
}

async fn list(State(state): State<AppState>, AdminUser(_admin, ctx): AdminUser, Query(q): Query<ListQuery>) -> AppResult<Response> {
    let status = q.status.clone().unwrap_or_default();
    let status = if status == "all" || is_status(&status) { status } else { "active".to_string() };
    let priority = q.priority.clone().filter(|p| is_priority(p)).unwrap_or_default();
    let department = q.department.clone().filter(|d| is_department(d)).unwrap_or_default();
    let search = q.q.clone().unwrap_or_default().trim().chars().take(100).collect::<String>();
    let like = format!("%{}%", like_escape(&search));
    let page = q.page.unwrap_or(1).max(1);

    const WHERE: &str = "WHERE ($1 = 'all' OR ($1 = 'active' AND t.status <> 'closed') OR t.status = $1) \
        AND ($2 = '' OR t.priority = $2) AND ($3 = '' OR t.department = $3) \
        AND ($4 = '' OR t.subject ILIKE $5 OR u.email ILIKE $5 OR (u.first_name || ' ' || u.last_name) ILIKE $5 \
             OR u.company ILIKE $5 OR t.id::text = $4 OR ('#' || t.id::text) = $4)";

    let total: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM tickets t JOIN users u ON u.id = t.user_id {WHERE}"))
        .bind(&status)
        .bind(&priority)
        .bind(&department)
        .bind(&search)
        .bind(&like)
        .fetch_one(&state.db)
        .await?;
    let pages = ((total + PER_PAGE - 1) / PER_PAGE).max(1);
    let page = page.min(pages);
    let tickets: Value = sqlx::query_scalar(&format!(
        "SELECT COALESCE(json_agg(x), '[]'::json) FROM (\
           SELECT t.id, t.subject, t.department, t.priority, t.status, t.created_at, t.updated_at, t.user_id, \
                  u.email AS user_email, COALESCE(NULLIF(trim(u.first_name || ' ' || u.last_name), ''), u.email) AS user_name, \
                  u.company AS user_company, \
                  (SELECT COUNT(*) FROM ticket_messages m WHERE m.ticket_id = t.id) AS message_count \
           FROM tickets t JOIN users u ON u.id = t.user_id {WHERE} \
           ORDER BY CASE t.status WHEN 'customer_reply' THEN 0 WHEN 'open' THEN 1 WHEN 'answered' THEN 2 ELSE 3 END, \
                    CASE t.priority WHEN 'urgent' THEN 0 WHEN 'high' THEN 1 WHEN 'normal' THEN 2 ELSE 3 END, \
                    t.updated_at DESC \
           LIMIT {PER_PAGE} OFFSET $6) x"
    ))
    .bind(&status)
    .bind(&priority)
    .bind(&department)
    .bind(&search)
    .bind(&like)
    .bind((page - 1) * PER_PAGE)
    .fetch_one(&state.db)
    .await?;
    let counts: Vec<(String, i64)> =
        sqlx::query_as("SELECT status, COUNT(*) FROM tickets GROUP BY status").fetch_all(&state.db).await?;
    let mut count_map = serde_json::Map::new();
    let mut active = 0;
    let mut all = 0;
    for (s, n) in counts {
        all += n;
        if s != "closed" {
            active += n;
        }
        count_map.insert(s, json!(n));
    }
    count_map.insert("active".into(), json!(active));
    count_map.insert("all".into(), json!(all));

    // Query string conservée pour la pagination.
    let qs = serde_urlencoded::to_string([
        ("status", status.as_str()),
        ("priority", priority.as_str()),
        ("department", department.as_str()),
        ("q", search.as_str()),
    ])
    .unwrap_or_default();

    let mut c = tera::Context::new();
    insert_meta(&mut c);
    c.insert("tickets", &tickets);
    c.insert("counts", &Value::Object(count_map));
    c.insert("f", &json!({"status": status, "priority": priority, "department": department, "q": search}));
    c.insert("page", &page);
    c.insert("pages", &pages);
    c.insert("total", &total);
    c.insert("qs", &qs);
    theme::render(&state, &ctx, "admin/tickets.html", c).await
}

async fn load_ticket(state: &AppState, id: i64) -> AppResult<Ticket> {
    sqlx::query_as::<_, Ticket>("SELECT * FROM tickets WHERE id=$1").bind(id).fetch_optional(&state.db).await?.ok_or(AppError::NotFound)
}

async fn show(State(state): State<AppState>, AdminUser(_admin, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    let ticket = load_ticket(&state, id).await?;
    let client = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id=$1").bind(ticket.user_id).fetch_optional(&state.db).await?;
    let messages = messages_json(&state, id).await?;
    let service: Option<Value> = match ticket.service_id {
        Some(sid) => sqlx::query_scalar(
            "SELECT json_build_object('id', s.id, 'label', s.label, 'hostname', s.hostname, 'status', s.status, \
                    'product_name', COALESCE(p.name,'Service')) \
             FROM services s LEFT JOIN products p ON p.id = s.product_id WHERE s.id=$1",
        )
        .bind(sid)
        .fetch_optional(&state.db)
        .await?,
        None => None,
    };
    let other_tickets: Value = sqlx::query_scalar(
        "SELECT COALESCE(json_agg(x), '[]'::json) FROM (\
           SELECT id, subject, status, updated_at FROM tickets WHERE user_id=$1 AND id<>$2 ORDER BY updated_at DESC LIMIT 5) x",
    )
    .bind(ticket.user_id)
    .bind(ticket.id)
    .fetch_one(&state.db)
    .await?;
    let mut c = tera::Context::new();
    insert_meta(&mut c);
    c.insert("ticket", &ticket);
    c.insert("client", &client);
    c.insert("client_name", &client.as_ref().map(|u| u.full_name()));
    c.insert("messages", &messages);
    c.insert("service", &service);
    c.insert("other_tickets", &other_tickets);
    theme::render(&state, &ctx, "admin/tickets_show.html", c).await
}

#[derive(Deserialize)]
struct ReplyForm {
    #[serde(default)]
    body: String,
    #[serde(default)]
    status: String,
}

async fn reply(
    State(state): State<AppState>,
    AdminUser(admin, ctx): AdminUser,
    Path(id): Path<i64>,
    Form(f): Form<ReplyForm>,
) -> AppResult<Response> {
    let ticket = load_ticket(&state, id).await?;
    let back = format!("/admin/tickets/{}", ticket.id);
    let Some(body) = clean_body(&f.body) else {
        ctx.flash(&state, "error", "La réponse ne peut pas être vide.").await;
        return redirect(&back);
    };
    if body.chars().count() > MAX_BODY {
        ctx.flash(&state, "error", format!("Réponse trop longue ({MAX_BODY} caractères maximum).")).await;
        return redirect(&back);
    }
    let new_status = if f.status == "closed" { "closed" } else { "answered" };
    let mut tx = state.db.begin().await?;
    sqlx::query("INSERT INTO ticket_messages (ticket_id, user_id, is_staff, body) VALUES ($1,$2,TRUE,$3)")
        .bind(ticket.id)
        .bind(admin.id)
        .bind(&body)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE tickets SET status=$2, updated_at=now() WHERE id=$1").bind(ticket.id).bind(new_status).execute(&mut *tx).await?;
    tx.commit().await?;

    // Notification au client.
    if let Some(client) = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id=$1").bind(ticket.user_id).fetch_optional(&state.db).await? {
        let mut vars = mail_vars(&state, &client).await;
        let url = format!("{}/client/tickets/{}", base_url(&state).await, ticket.id);
        vars["ticket"] = json!({
            "id": ticket.id, "subject": ticket.subject, "status": new_status,
            "department": ticket.department, "priority": ticket.priority, "url": url,
        });
        vars["ticket_id"] = json!(ticket.id);
        vars["ticket_subject"] = json!(ticket.subject);
        vars["ticket_url"] = json!(url);
        vars["message"] = json!(body);
        vars["staff_name"] = json!(admin.full_name());
        mail::send_template(&state, &client.email, "ticket_reply", vars);
    }
    ctx.log(&state, "admin.ticket_reply", json!({"ticket_id": ticket.id})).await;
    ctx.flash(
        &state,
        "success",
        if new_status == "closed" { "Réponse envoyée et ticket fermé." } else { "Réponse envoyée au client." },
    )
    .await;
    redirect(&back)
}

#[derive(Deserialize)]
struct UpdateForm {
    #[serde(default)]
    status: String,
    #[serde(default)]
    priority: String,
    #[serde(default)]
    department: String,
}

async fn update(
    State(state): State<AppState>,
    AdminUser(_admin, ctx): AdminUser,
    Path(id): Path<i64>,
    Form(f): Form<UpdateForm>,
) -> AppResult<Response> {
    let ticket = load_ticket(&state, id).await?;
    let back = format!("/admin/tickets/{}", ticket.id);
    if !is_status(&f.status) || !is_priority(&f.priority) || !is_department(&f.department) {
        ctx.flash(&state, "error", "Valeurs invalides.").await;
        return redirect(&back);
    }
    sqlx::query("UPDATE tickets SET status=$2, priority=$3, department=$4, updated_at=now() WHERE id=$1")
        .bind(ticket.id)
        .bind(&f.status)
        .bind(&f.priority)
        .bind(&f.department)
        .execute(&state.db)
        .await?;
    ctx.log(
        &state,
        "admin.ticket_updated",
        json!({"ticket_id": ticket.id, "status": f.status, "priority": f.priority, "department": f.department}),
    )
    .await;
    ctx.flash(&state, "success", "Ticket mis à jour.").await;
    redirect(&back)
}

async fn delete(State(state): State<AppState>, AdminUser(_admin, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    let r = sqlx::query("DELETE FROM tickets WHERE id=$1").bind(id).execute(&state.db).await?;
    if r.rows_affected() == 0 {
        return Err(AppError::NotFound);
    }
    ctx.log(&state, "admin.ticket_deleted", json!({"ticket_id": id})).await;
    ctx.flash(&state, "success", format!("Ticket #{id} supprimé.")).await;
    redirect("/admin/tickets")
}

// ---------------------------------------------------------------------------
// Annonces
// ---------------------------------------------------------------------------

async fn ann_list(State(state): State<AppState>, AdminUser(_admin, ctx): AdminUser) -> AppResult<Response> {
    let items: Value = sqlx::query_scalar(
        "SELECT COALESCE(json_agg(x), '[]'::json) FROM (\
           SELECT id, title, published, created_at, length(body) AS body_len FROM announcements ORDER BY created_at DESC) x",
    )
    .fetch_one(&state.db)
    .await?;
    let mut c = tera::Context::new();
    c.insert("announcements", &items);
    theme::render(&state, &ctx, "admin/announcements.html", c).await
}

#[derive(Deserialize, serde::Serialize, Default)]
struct AnnForm {
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    published: Option<String>,
}

async fn render_ann_form(
    state: &AppState,
    ctx: &crate::auth::Ctx,
    id: Option<i64>,
    form: Value,
    errors: Vec<String>,
) -> AppResult<Response> {
    let mut c = tera::Context::new();
    c.insert("id", &id);
    c.insert("form", &form);
    c.insert("errors", &errors);
    theme::render(state, ctx, "admin/announcements_form.html", c).await
}

fn validate_ann(f: &AnnForm) -> (String, String, bool, Vec<String>) {
    let title: String = f.title.trim().chars().take(200).collect();
    let body = f.body.trim().to_string();
    let mut errors = vec![];
    if title.is_empty() {
        errors.push("Le titre est obligatoire.".to_string());
    }
    if body.is_empty() {
        errors.push("Le contenu est obligatoire.".to_string());
    }
    if body.len() > 200_000 {
        errors.push("Le contenu est trop long.".to_string());
    }
    (title, body, f.published.is_some(), errors)
}

async fn ann_new(State(state): State<AppState>, AdminUser(_admin, ctx): AdminUser) -> AppResult<Response> {
    render_ann_form(&state, &ctx, None, json!({"title": "", "body": "", "published": true}), vec![]).await
}

async fn ann_create(State(state): State<AppState>, AdminUser(_admin, ctx): AdminUser, Form(f): Form<AnnForm>) -> AppResult<Response> {
    let (title, body, published, errors) = validate_ann(&f);
    if !errors.is_empty() {
        return render_ann_form(&state, &ctx, None, json!({"title": f.title, "body": f.body, "published": published}), errors).await;
    }
    let id: i64 = sqlx::query_scalar("INSERT INTO announcements (title, body, published) VALUES ($1,$2,$3) RETURNING id")
        .bind(&title)
        .bind(&body)
        .bind(published)
        .fetch_one(&state.db)
        .await?;
    ctx.log(&state, "admin.announcement_created", json!({"id": id})).await;
    ctx.flash(&state, "success", "Annonce créée.").await;
    redirect("/admin/announcements")
}

async fn ann_edit(State(state): State<AppState>, AdminUser(_admin, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    let row: Option<(String, String, bool)> = sqlx::query_as("SELECT title, body, published FROM announcements WHERE id=$1")
        .bind(id)
        .fetch_optional(&state.db)
        .await?;
    let (title, body, published) = row.ok_or(AppError::NotFound)?;
    render_ann_form(&state, &ctx, Some(id), json!({"title": title, "body": body, "published": published}), vec![]).await
}

async fn ann_save(
    State(state): State<AppState>,
    AdminUser(_admin, ctx): AdminUser,
    Path(id): Path<i64>,
    Form(f): Form<AnnForm>,
) -> AppResult<Response> {
    let (title, body, published, errors) = validate_ann(&f);
    if !errors.is_empty() {
        return render_ann_form(&state, &ctx, Some(id), json!({"title": f.title, "body": f.body, "published": published}), errors)
            .await;
    }
    let r = sqlx::query("UPDATE announcements SET title=$2, body=$3, published=$4 WHERE id=$1")
        .bind(id)
        .bind(&title)
        .bind(&body)
        .bind(published)
        .execute(&state.db)
        .await?;
    if r.rows_affected() == 0 {
        return Err(AppError::NotFound);
    }
    ctx.log(&state, "admin.announcement_updated", json!({"id": id})).await;
    ctx.flash(&state, "success", "Annonce enregistrée.").await;
    redirect("/admin/announcements")
}

async fn ann_delete(State(state): State<AppState>, AdminUser(_admin, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    let r = sqlx::query("DELETE FROM announcements WHERE id=$1").bind(id).execute(&state.db).await?;
    if r.rows_affected() > 0 {
        ctx.log(&state, "admin.announcement_deleted", json!({"id": id})).await;
        ctx.flash(&state, "success", "Annonce supprimée.").await;
    } else {
        ctx.flash(&state, "error", "Annonce introuvable.").await;
    }
    redirect("/admin/announcements")
}

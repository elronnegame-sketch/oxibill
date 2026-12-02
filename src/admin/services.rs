//! Admin — services (liste, fiche, actions de cycle de vie, édition) et commandes
//! (liste, détail, accepter / annuler / fraude). (agent admin)
use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use chrono::NaiveDate;
use serde_json::json;

use super::catalog::CYCLES;
use super::dashboard::{json_fetch, json_qb, page_of, pager, row_by, rows, rows_by, Fm, PER_PAGE};
use crate::auth::AdminUser;
use crate::error::{AppError, AppResult};
use crate::models::Service;
use crate::provisioning;
use crate::state::AppState;
use crate::theme;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/services", get(list))
        .route("/services/{id}", get(show).post(update))
        .route("/services/{id}/provision", post(provision_now))
        .route("/services/{id}/suspend", post(suspend))
        .route("/services/{id}/unsuspend", post(unsuspend))
        .route("/services/{id}/terminate", post(terminate))
        .route("/services/{id}/reinstall", post(reinstall))
        .route("/services/{id}/change-package", post(change_package))
        .route("/services/{id}/status", post(set_status))
        .route("/orders", get(orders_list))
        .route("/orders/{id}", get(order_show))
        .route("/orders/{id}/accept", post(order_accept))
        .route("/orders/{id}/cancel", post(order_cancel))
        .route("/orders/{id}/fraud", post(order_fraud))
}

const STATUSES: &[(&str, &str)] = &[
    ("pending", "En attente"),
    ("provisioning", "Installation"),
    ("active", "Actif"),
    ("suspended", "Suspendu"),
    ("failed", "Échec"),
    ("cancelled", "Annulé"),
    ("terminated", "Résilié"),
];

fn back(id: i64) -> Response {
    Redirect::to(&format!("/admin/services/{id}")).into_response()
}

async fn load_service(state: &AppState, id: i64) -> AppResult<Service> {
    sqlx::query_as::<_, Service>("SELECT * FROM services WHERE id=$1")
        .bind(id)
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)
}

// =====================================================================
// Services
// =====================================================================

async fn list(
    State(state): State<AppState>,
    AdminUser(_a, ctx): AdminUser,
    Query(q): Query<HashMap<String, String>>,
) -> AppResult<Response> {
    let page = page_of(&q);
    let status = q.get("status").cloned().unwrap_or_default();
    let server = q.get("server").and_then(|v| v.parse::<i64>().ok());
    let product = q.get("product").and_then(|v| v.parse::<i64>().ok());
    let user = q.get("user").and_then(|v| v.parse::<i64>().ok());
    let search = q.get("q").map(|s| s.trim().to_string()).unwrap_or_default();

    let filters = |qb: &mut sqlx::QueryBuilder<'_, sqlx::Postgres>| {
        qb.push(" WHERE TRUE");
        if STATUSES.iter().any(|(k, _)| *k == status) {
            qb.push(" AND s.status = ").push_bind(status.clone());
        } else if status == "live" {
            qb.push(" AND s.status IN ('active','suspended','provisioning','pending')");
        }
        if let Some(v) = server {
            qb.push(" AND s.server_id = ").push_bind(v);
        }
        if let Some(v) = product {
            qb.push(" AND s.product_id = ").push_bind(v);
        }
        if let Some(v) = user {
            qb.push(" AND s.user_id = ").push_bind(v);
        }
        if !search.is_empty() {
            let like = format!("%{}%", search.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"));
            qb.push(" AND (s.label ILIKE ").push_bind(like.clone());
            qb.push(" OR s.hostname ILIKE ").push_bind(like.clone());
            qb.push(" OR s.external_id ILIKE ").push_bind(like.clone());
            qb.push(" OR u.email ILIKE ").push_bind(like.clone());
            qb.push(" OR EXISTS (SELECT 1 FROM ip_addresses ia WHERE ia.service_id = s.id AND ia.address ILIKE ").push_bind(like);
            qb.push(")");
            if let Ok(id) = search.trim_start_matches('#').parse::<i64>() {
                qb.push(" OR s.id = ").push_bind(id);
            }
            qb.push(")");
        }
    };
    let from = " FROM services s JOIN users u ON u.id = s.user_id LEFT JOIN products p ON p.id = s.product_id \
                 LEFT JOIN servers sv ON sv.id = s.server_id";
    let mut cq = sqlx::QueryBuilder::new(format!("SELECT COUNT(*){from}"));
    filters(&mut cq);
    let total: i64 = cq.build_query_scalar().fetch_one(&state.db).await?;

    let mut qb = json_qb();
    qb.push(format!(
        "SELECT s.id, s.status, COALESCE(NULLIF(s.label, ''), p.name, 'Service #' || s.id) AS label, s.hostname, s.price, \
                s.billing_cycle, s.next_due, s.external_id, s.cancel_requested, s.created_at, \
                u.id AS user_id, u.email, COALESCE(NULLIF(TRIM(u.first_name || ' ' || u.last_name), ''), u.email) AS user_name, \
                p.name AS product, sv.name AS server, \
                (SELECT address FROM ip_addresses ia WHERE ia.service_id = s.id ORDER BY is_primary DESC, id LIMIT 1) AS ip{from}"
    ));
    filters(&mut qb);
    qb.push(" ORDER BY s.id DESC LIMIT ").push_bind(PER_PAGE).push(" OFFSET ").push_bind((page - 1) * PER_PAGE);
    let services = json_fetch(qb, &state.db).await?;

    let servers = rows(&state.db, "SELECT id, name FROM servers ORDER BY name").await?;
    let products = rows(&state.db, "SELECT id, name FROM products ORDER BY name").await?;
    let user_label: Option<String> = match user {
        Some(uid) => sqlx::query_scalar("SELECT email FROM users WHERE id=$1").bind(uid).fetch_optional(&state.db).await?,
        None => None,
    };
    let mut c = tera::Context::new();
    c.insert("services", &services);
    c.insert("statuses", &STATUSES);
    c.insert("servers", &servers);
    c.insert("products", &products);
    c.insert("f", &json!({"status": status, "server": server, "product": product, "user": user, "q": search, "user_label": user_label}));
    c.insert("pager", &pager("/admin/services", &q, page, total));
    theme::render(&state, &ctx, "admin/services.html", c).await
}

async fn show(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    let svc = load_service(&state, id).await?;
    let db = &state.db;
    let info = row_by(
        db,
        "SELECT u.id AS user_id, u.email, COALESCE(NULLIF(TRIM(u.first_name || ' ' || u.last_name), ''), u.email) AS user_name, \
                u.company, p.id AS product_id, p.name AS product, p.module, sv.id AS server_id, sv.name AS server, sv.kind AS server_kind, \
                t.name AS template \
         FROM services s JOIN users u ON u.id = s.user_id LEFT JOIN products p ON p.id = s.product_id \
         LEFT JOIN servers sv ON sv.id = s.server_id LEFT JOIN os_templates t ON t.id = s.template_id WHERE s.id = $1",
        id,
    )
    .await?;
    let ips = crate::ippool::for_service(db, id).await.unwrap_or_default();
    let events = rows_by(
        db,
        "SELECT e.action, e.message, e.created_at, u.email FROM service_events e LEFT JOIN users u ON u.id = e.user_id \
         WHERE e.service_id = $1 ORDER BY e.id DESC LIMIT 100",
        id,
    )
    .await?;
    let invoices = rows_by(
        db,
        "SELECT DISTINCT i.id, i.number, i.status, i.total, i.due_date, i.created_at FROM invoices i \
         JOIN invoice_items ii ON ii.invoice_id = i.id WHERE ii.service_id = $1 ORDER BY i.id DESC",
        id,
    )
    .await?;
    let servers = rows(db, "SELECT id, name, kind, active FROM servers ORDER BY name").await?;
    // L'admin peut aussi réinstaller avec un template masqué (provisioning::reinstall_as, allow_hidden).
    let templates = match svc.server_id {
        Some(sid) => rows_by(db, "SELECT id, name, family, visible FROM os_templates WHERE server_id=$1 ORDER BY visible DESC, sort, name", sid).await?,
        None => json!([]),
    };
    let password = provisioning::decrypt_password(&state, &svc);
    // Identifiants en clair affichables (sans le mot de passe chiffré).
    let mut creds = svc.credentials.as_object().cloned().unwrap_or_default();
    creds.remove("password_enc");
    creds.remove("password");
    let display_label = if svc.label.is_empty() {
        info.get("product").and_then(|v| v.as_str()).map(String::from).unwrap_or_else(|| format!("Service #{id}"))
    } else {
        svc.label.clone()
    };
    let mut c = tera::Context::new();
    c.insert("s", &svc);
    c.insert("title", &display_label);
    c.insert("info", &info);
    c.insert("ips", &ips);
    c.insert("events", &events);
    c.insert("invoices", &invoices);
    c.insert("servers", &servers);
    c.insert("templates", &templates);
    c.insert("password", &password);
    c.insert("creds", &creds);
    c.insert("statuses", &STATUSES);
    c.insert("cycles", &CYCLES);
    theme::render(&state, &ctx, "admin/services_show.html", c).await
}

async fn update(
    State(state): State<AppState>,
    AdminUser(admin, ctx): AdminUser,
    Path(id): Path<i64>,
    Form(f): Form<Vec<(String, String)>>,
) -> AppResult<Response> {
    let f = Fm(f);
    let old = load_service(&state, id).await?;
    let Some(price) = f.dec("price").filter(|d| *d >= rust_decimal::Decimal::ZERO) else {
        ctx.flash(&state, "error", "Prix invalide.").await;
        return Ok(back(id));
    };
    let cycle = f.s("billing_cycle");
    if !CYCLES.iter().any(|(k, _)| *k == cycle) {
        ctx.flash(&state, "error", "Cycle de facturation invalide.").await;
        return Ok(back(id));
    }
    let next_due = match f.s("next_due").as_str() {
        "" => None,
        v => match NaiveDate::parse_from_str(v, "%Y-%m-%d") {
            Ok(d) => Some(d),
            Err(_) => {
                ctx.flash(&state, "error", "Date d'échéance invalide.").await;
                return Ok(back(id));
            }
        },
    };
    let server_id = f.i64o("server_id");
    if let Some(sid) = server_id {
        let ok: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM servers WHERE id=$1)").bind(sid).fetch_one(&state.db).await?;
        if !ok {
            ctx.flash(&state, "error", "Serveur introuvable.").await;
            return Ok(back(id));
        }
    }
    let opt = |k: &str| {
        let v = f.s(k);
        if v.is_empty() { None } else { Some(v) }
    };
    sqlx::query(
        "UPDATE services SET price=$2, billing_cycle=$3, next_due=$4, \
                billing_day = CASE WHEN $4::date IS DISTINCT FROM next_due THEN EXTRACT(DAY FROM $4::date)::smallint ELSE billing_day END, label=$5, hostname=$6, external_id=$7, external_ref=$8, \
                server_id=$9, updated_at=now() WHERE id=$1",
    )
    .bind(id)
    .bind(price)
    .bind(&cycle)
    .bind(next_due)
    .bind(f.s("label"))
    .bind(f.s("hostname"))
    .bind(opt("external_id"))
    .bind(opt("external_ref"))
    .bind(server_id)
    .execute(&state.db)
    .await?;
    let mut changes = vec![];
    if old.price != price {
        changes.push(format!("prix {} → {}", old.price, price));
    }
    if old.billing_cycle != cycle {
        changes.push(format!("cycle {} → {}", old.billing_cycle, cycle));
    }
    if old.next_due != next_due {
        changes.push(format!(
            "échéance {} → {}",
            old.next_due.map(|d| d.to_string()).unwrap_or_else(|| "—".into()),
            next_due.map(|d| d.to_string()).unwrap_or_else(|| "—".into())
        ));
    }
    if old.server_id != server_id {
        changes.push("serveur modifié".into());
    }
    if old.external_id != opt("external_id") {
        changes.push("identifiant distant modifié".into());
    }
    let msg = if changes.is_empty() { "Informations modifiées".to_string() } else { changes.join(", ") };
    provisioning::event(&state, id, Some(admin.id), "admin.edit", &msg).await;
    ctx.log(&state, "admin.service.update", json!({"service_id": id, "changes": msg})).await;
    ctx.flash(&state, "success", "Service mis à jour.").await;
    Ok(back(id))
}

async fn provision_now(State(state): State<AppState>, AdminUser(admin, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    let svc = load_service(&state, id).await?;
    if matches!(svc.status.as_str(), "active" | "suspended" | "provisioning" | "terminated") {
        ctx.flash(&state, "error", format!("Impossible de provisionner un service au statut « {} ».", svc.status)).await;
        return Ok(back(id));
    }
    provisioning::event(&state, id, Some(admin.id), "admin.provision", "Provisioning lancé manuellement").await;
    ctx.log(&state, "admin.service.provision", json!({"service_id": id})).await;
    provisioning::spawn_provision(state.clone(), id);
    ctx.flash(&state, "info", "Provisioning lancé en arrière-plan. Rechargez la page dans quelques instants.").await;
    Ok(back(id))
}

/// Message d'erreur d'un module, identifiants du serveur du service masqués.
async fn err_msg(state: &AppState, id: i64, e: &anyhow::Error) -> String {
    let msg = format!("{e:#}");
    let server = sqlx::query_as::<_, crate::models::Server>("SELECT sv.* FROM servers sv JOIN services s ON s.server_id = sv.id WHERE s.id=$1")
        .bind(id)
        .fetch_optional(&state.db)
        .await
        .ok()
        .flatten();
    match server {
        Some(sv) => super::servers::redact(&msg, &sv),
        None => msg,
    }
}

/// Exécute une action de provisioning et transforme le résultat en flash.
async fn run(state: &AppState, ctx: &crate::auth::Ctx, id: i64, action: &str, ok: &str, r: anyhow::Result<()>) {
    match r {
        Ok(()) => {
            ctx.log(state, &format!("admin.service.{action}"), json!({"service_id": id})).await;
            ctx.flash(state, "success", ok).await;
        }
        Err(e) => {
            let msg = err_msg(state, id, &e).await;
            ctx.log(state, &format!("admin.service.{action}"), json!({"service_id": id, "error": msg})).await;
            ctx.flash(state, "error", format!("Échec : {msg}")).await;
        }
    }
}

/// Refuse une action si le service n'est pas dans l'un des statuts attendus.
async fn require_status(state: &AppState, ctx: &crate::auth::Ctx, svc: &Service, allowed: &[&str], what: &str) -> bool {
    if allowed.contains(&svc.status.as_str()) {
        return true;
    }
    let label = STATUSES.iter().find(|(k, _)| *k == svc.status).map(|(_, l)| *l).unwrap_or(svc.status.as_str());
    ctx.flash(state, "error", format!("{what} impossible : le service est au statut « {label} ».")).await;
    false
}

async fn suspend(
    State(state): State<AppState>,
    AdminUser(_a, ctx): AdminUser,
    Path(id): Path<i64>,
    Form(f): Form<Vec<(String, String)>>,
) -> AppResult<Response> {
    let f = Fm(f);
    let svc = load_service(&state, id).await?;
    // Un service jamais créé (en attente, en échec) ne doit pas devenir « suspendu » puis « actif ».
    if !require_status(&state, &ctx, &svc, &["active", "suspended"], "Suspension").await {
        return Ok(back(id));
    }
    let reason = if f.s("reason").is_empty() { "Suspendu par l'administration".to_string() } else { f.s("reason") };
    let r = provisioning::suspend(&state, id, &reason).await;
    run(&state, &ctx, id, "suspend", "Service suspendu.", r).await;
    Ok(back(id))
}

async fn unsuspend(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    let svc = load_service(&state, id).await?;
    if !require_status(&state, &ctx, &svc, &["suspended"], "Réactivation").await {
        return Ok(back(id));
    }
    let r = provisioning::unsuspend(&state, id).await;
    run(&state, &ctx, id, "unsuspend", "Service réactivé.", r).await;
    Ok(back(id))
}

async fn terminate(
    State(state): State<AppState>,
    AdminUser(_a, ctx): AdminUser,
    Path(id): Path<i64>,
    Form(f): Form<Vec<(String, String)>>,
) -> AppResult<Response> {
    let f = Fm(f);
    load_service(&state, id).await?;
    if f.s("confirm") != "RESILIER" {
        ctx.flash(&state, "error", "Saisissez RESILIER pour confirmer la résiliation.").await;
        return Ok(back(id));
    }
    let r = provisioning::terminate(&state, id).await;
    run(&state, &ctx, id, "terminate", "Service résilié : supprimé du panel et IP libérées.", r).await;
    Ok(back(id))
}

async fn reinstall(
    State(state): State<AppState>,
    AdminUser(admin, ctx): AdminUser,
    Path(id): Path<i64>,
    Form(f): Form<Vec<(String, String)>>,
) -> AppResult<Response> {
    let f = Fm(f);
    load_service(&state, id).await?;
    match provisioning::reinstall_as(&state, id, f.i64o("template_id"), Some(admin.id), true).await {
        Ok(_pw) => {
            ctx.log(&state, "admin.service.reinstall", json!({"service_id": id, "template_id": f.i64o("template_id")})).await;
            ctx.flash(&state, "success", "Réinstallation lancée. Un nouveau mot de passe a été généré (visible dans les identifiants).").await;
        }
        Err(e) => {
            let msg = err_msg(&state, id, &e).await;
            ctx.log(&state, "admin.service.reinstall", json!({"service_id": id, "error": msg})).await;
            ctx.flash(&state, "error", format!("Échec de la réinstallation : {msg}")).await
        }
    }
    Ok(back(id))
}

async fn change_package(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    let svc = load_service(&state, id).await?;
    if !require_status(&state, &ctx, &svc, &["active", "suspended"], "Application de l'offre").await {
        return Ok(back(id));
    }
    let r = provisioning::change_package(&state, id).await;
    run(&state, &ctx, id, "change_package", "Ressources de l'offre appliquées au service.", r).await;
    Ok(back(id))
}

async fn set_status(
    State(state): State<AppState>,
    AdminUser(admin, ctx): AdminUser,
    Path(id): Path<i64>,
    Form(f): Form<Vec<(String, String)>>,
) -> AppResult<Response> {
    let f = Fm(f);
    let svc = load_service(&state, id).await?;
    let status = f.s("status");
    if !STATUSES.iter().any(|(k, _)| *k == status) {
        return Err(AppError::bad("Statut inconnu"));
    }
    sqlx::query("UPDATE services SET status=$2, last_error=CASE WHEN $2='failed' THEN last_error ELSE '' END, updated_at=now() WHERE id=$1")
        .bind(id)
        .bind(&status)
        .execute(&state.db)
        .await?;
    let msg = format!("Statut modifié manuellement : {} → {} (aucune action sur le panel)", svc.status, status);
    provisioning::event(&state, id, Some(admin.id), "admin.status", &msg).await;
    ctx.log(&state, "admin.service.status", json!({"service_id": id, "from": svc.status, "to": status})).await;
    ctx.flash(&state, "success", "Statut modifié (base de données uniquement).").await;
    Ok(back(id))
}

// =====================================================================
// Commandes
// =====================================================================

async fn orders_list(
    State(state): State<AppState>,
    AdminUser(_a, ctx): AdminUser,
    Query(q): Query<HashMap<String, String>>,
) -> AppResult<Response> {
    let page = page_of(&q);
    let status = q.get("status").cloned().unwrap_or_default();
    let valid = matches!(status.as_str(), "pending" | "active" | "cancelled" | "fraud");
    let mut cq = sqlx::QueryBuilder::new("SELECT COUNT(*) FROM orders o WHERE TRUE");
    if valid {
        cq.push(" AND o.status = ").push_bind(status.clone());
    }
    let total: i64 = cq.build_query_scalar().fetch_one(&state.db).await?;
    let mut qb = json_qb();
    qb.push(
        "SELECT o.id, o.status, o.total, o.ip, o.created_at, u.id AS user_id, u.email, \
                COALESCE(NULLIF(TRIM(u.first_name || ' ' || u.last_name), ''), u.email) AS user_name, \
                (SELECT COUNT(*) FROM services s WHERE s.order_id = o.id) AS services, \
                (SELECT string_agg(DISTINCT p.name, ', ') FROM services s JOIN products p ON p.id = s.product_id WHERE s.order_id = o.id) AS products, \
                (SELECT i.status FROM invoices i JOIN invoice_items ii ON ii.invoice_id = i.id JOIN services s ON s.id = ii.service_id \
                  WHERE s.order_id = o.id ORDER BY i.id LIMIT 1) AS invoice_status \
         FROM orders o JOIN users u ON u.id = o.user_id WHERE TRUE",
    );
    if valid {
        qb.push(" AND o.status = ").push_bind(status.clone());
    }
    qb.push(" ORDER BY o.id DESC LIMIT ").push_bind(PER_PAGE).push(" OFFSET ").push_bind((page - 1) * PER_PAGE);
    let orders = json_fetch(qb, &state.db).await?;
    let mut c = tera::Context::new();
    c.insert("orders", &orders);
    c.insert("status", &status);
    c.insert("pager", &pager("/admin/orders", &q, page, total));
    theme::render(&state, &ctx, "admin/orders.html", c).await
}

async fn order_show(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    let db = &state.db;
    let order = row_by(
        db,
        "SELECT o.*, u.email, COALESCE(NULLIF(TRIM(u.first_name || ' ' || u.last_name), ''), u.email) AS user_name, u.company, \
                u.locked AS user_locked, u.created_at AS user_created_at, c.code AS coupon, \
                (SELECT COUNT(*) FROM orders o2 WHERE o2.user_id = o.user_id) AS user_orders \
         FROM orders o JOIN users u ON u.id = o.user_id LEFT JOIN coupons c ON c.id = o.coupon_id WHERE o.id = $1",
        id,
    )
    .await?;
    let services = rows_by(
        db,
        "SELECT s.id, s.status, COALESCE(NULLIF(s.label, ''), p.name, 'Service #' || s.id) AS label, s.hostname, s.price, \
                s.billing_cycle, s.options, sv.name AS server, t.name AS template, \
                EXISTS (SELECT 1 FROM invoice_items ii JOIN invoices i ON i.id = ii.invoice_id WHERE ii.service_id = s.id AND i.status = 'paid') AS paid \
         FROM services s LEFT JOIN products p ON p.id = s.product_id LEFT JOIN servers sv ON sv.id = s.server_id \
         LEFT JOIN os_templates t ON t.id = s.template_id WHERE s.order_id = $1 ORDER BY s.id",
        id,
    )
    .await?;
    let invoices = rows_by(
        db,
        "SELECT DISTINCT i.id, i.number, i.status, i.total, i.due_date, i.paid_at FROM invoices i \
         JOIN invoice_items ii ON ii.invoice_id = i.id JOIN services s ON s.id = ii.service_id WHERE s.order_id = $1 ORDER BY i.id",
        id,
    )
    .await?;
    let mut c = tera::Context::new();
    c.insert("o", &order);
    c.insert("services", &services);
    c.insert("invoices", &invoices);
    theme::render(&state, &ctx, "admin/orders_show.html", c).await
}

async fn order_status(state: &AppState, id: i64) -> AppResult<String> {
    sqlx::query_scalar("SELECT status FROM orders WHERE id=$1").bind(id).fetch_optional(&state.db).await?.ok_or(AppError::NotFound)
}

async fn order_accept(
    State(state): State<AppState>,
    AdminUser(admin, ctx): AdminUser,
    Path(id): Path<i64>,
    Form(f): Form<Vec<(String, String)>>,
) -> AppResult<Response> {
    let f = Fm(f);
    let status = order_status(&state, id).await?;
    if status == "cancelled" || status == "fraud" {
        ctx.flash(&state, "error", "Cette commande est annulée : elle ne peut plus être acceptée.").await;
        return Ok(Redirect::to(&format!("/admin/orders/{id}")).into_response());
    }
    let force = f.b("force");
    let pending: Vec<(i64, bool)> = sqlx::query_as(
        "SELECT s.id, EXISTS (SELECT 1 FROM invoice_items ii JOIN invoices i ON i.id = ii.invoice_id \
                              WHERE ii.service_id = s.id AND i.status = 'paid') \
         FROM services s WHERE s.order_id = $1 AND s.status IN ('pending', 'failed') ORDER BY s.id",
    )
    .bind(id)
    .fetch_all(&state.db)
    .await?;
    let mut launched = 0;
    let mut skipped = 0;
    for (sid, paid) in pending {
        if paid || force {
            provisioning::event(&state, sid, Some(admin.id), "admin.order_accept", if paid { "Commande acceptée" } else { "Commande acceptée (forcée, facture non payée)" })
                .await;
            provisioning::spawn_provision(state.clone(), sid);
            launched += 1;
        } else {
            skipped += 1;
        }
    }
    sqlx::query("UPDATE orders SET status='active' WHERE id=$1").bind(id).execute(&state.db).await?;
    ctx.log(&state, "admin.order.accept", json!({"order_id": id, "force": force, "launched": launched, "skipped": skipped})).await;
    let mut msg = format!("Commande acceptée : {launched} service(s) en cours de provisioning.");
    if skipped > 0 {
        msg.push_str(&format!(" {skipped} service(s) attendent le paiement de leur facture (utilisez « Forcer » pour les provisionner)."));
    }
    ctx.flash(&state, if skipped > 0 { "warning" } else { "success" }, msg).await;
    Ok(Redirect::to(&format!("/admin/orders/{id}")).into_response())
}

/// Annule une commande : services en attente annulés, factures impayées annulées.
async fn close_order(state: &AppState, id: i64, new_status: &str) -> AppResult<(u64, u64)> {
    let mut tx = state.db.begin().await?;
    sqlx::query("UPDATE orders SET status=$2 WHERE id=$1").bind(id).bind(new_status).execute(&mut *tx).await?;
    let svc = sqlx::query("UPDATE services SET status='cancelled', updated_at=now() WHERE order_id=$1 AND status IN ('pending','failed')")
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    let inv = sqlx::query(
        "UPDATE invoices SET status='cancelled' WHERE status IN ('unpaid','draft') AND id IN \
           (SELECT ii.invoice_id FROM invoice_items ii JOIN services s ON s.id = ii.service_id WHERE s.order_id = $1)",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok((svc, inv))
}

async fn order_cancel(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    order_status(&state, id).await?;
    let (svc, inv) = close_order(&state, id, "cancelled").await?;
    ctx.log(&state, "admin.order.cancel", json!({"order_id": id})).await;
    ctx.flash(&state, "success", format!("Commande annulée ({svc} service(s) et {inv} facture(s) annulés). Les services déjà actifs ne sont pas touchés."))
        .await;
    Ok(Redirect::to(&format!("/admin/orders/{id}")).into_response())
}

async fn order_fraud(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    order_status(&state, id).await?;
    let (svc, inv) = close_order(&state, id, "fraud").await?;
    ctx.log(&state, "admin.order.fraud", json!({"order_id": id})).await;
    ctx.flash(&state, "warning", format!("Commande marquée comme frauduleuse ({svc} service(s), {inv} facture(s) annulés). Pensez à verrouiller le compte si nécessaire."))
        .await;
    Ok(Redirect::to(&format!("/admin/orders/{id}")).into_response())
}


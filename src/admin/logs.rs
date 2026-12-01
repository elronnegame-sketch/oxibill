//! Admin — journal d'activité (`activity_log`) paginé, filtres utilisateur / action. (agent admin)
use std::collections::HashMap;

use axum::extract::{Query, State};
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use serde_json::json;

use super::dashboard::{json_fetch, json_qb, page_of, pager, rows, PER_PAGE};
use crate::auth::AdminUser;
use crate::error::AppResult;
use crate::state::AppState;
use crate::theme;

pub fn router() -> Router<AppState> {
    Router::new().route("/logs", get(list))
}

async fn list(
    State(state): State<AppState>,
    AdminUser(_a, ctx): AdminUser,
    Query(q): Query<HashMap<String, String>>,
) -> AppResult<Response> {
    let page = page_of(&q);
    let user = q.get("user").map(|s| s.trim().to_string()).unwrap_or_default();
    let action = q.get("action").map(|s| s.trim().to_string()).unwrap_or_default();
    let ip = q.get("ip").map(|s| s.trim().to_string()).unwrap_or_default();
    let esc = |s: &str| s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");

    let filters = |qb: &mut sqlx::QueryBuilder<'_, sqlx::Postgres>| {
        qb.push(" WHERE TRUE");
        if !user.is_empty() {
            if let Ok(id) = user.trim_start_matches('#').parse::<i64>() {
                qb.push(" AND l.user_id = ").push_bind(id);
            } else if user == "system" || user == "système" {
                qb.push(" AND l.user_id IS NULL");
            } else {
                qb.push(" AND u.email ILIKE ").push_bind(format!("%{}%", esc(&user)));
            }
        }
        if !action.is_empty() {
            qb.push(" AND l.action ILIKE ").push_bind(format!("{}%", esc(&action)));
        }
        if !ip.is_empty() {
            qb.push(" AND l.ip = ").push_bind(ip.clone());
        }
    };
    let from = " FROM activity_log l LEFT JOIN users u ON u.id = l.user_id";
    let mut cq = sqlx::QueryBuilder::new(format!("SELECT COUNT(*){from}"));
    filters(&mut cq);
    let total: i64 = cq.build_query_scalar().fetch_one(&state.db).await?;

    let mut qb = json_qb();
    qb.push(format!("SELECT l.id, l.user_id, l.action, l.details, l.ip, l.created_at, u.email{from}"));
    filters(&mut qb);
    qb.push(" ORDER BY l.id DESC LIMIT ").push_bind(PER_PAGE).push(" OFFSET ").push_bind((page - 1) * PER_PAGE);
    let logs = json_fetch(qb, &state.db).await?;
    let actions = rows(
        &state.db,
        "SELECT DISTINCT action FROM (SELECT action FROM activity_log ORDER BY id DESC LIMIT 5000) a ORDER BY action LIMIT 300",
    )
    .await?;

    let mut c = tera::Context::new();
    c.insert("logs", &logs);
    c.insert("actions", &actions);
    c.insert("f", &json!({"user": user, "action": action, "ip": ip}));
    c.insert("pager", &pager("/admin/logs", &q, page, total));
    theme::render(&state, &ctx, "admin/logs.html", c).await
}

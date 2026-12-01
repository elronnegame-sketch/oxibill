//! Admin — pools d'IP. (agent provisioning)
//!
//! Routes (montées sous `/admin`) :
//! - `GET  /ip-pools`                         liste + occupation
//! - `GET  /ip-pools/new`, `POST /ip-pools`   création (option « remplir automatiquement »)
//! - `GET  /ip-pools/{id}`                    adresses (100/page, filtres statut / recherche)
//! - `GET  /ip-pools/{id}/edit`, `POST /ip-pools/{id}`  édition
//! - `POST /ip-pools/{id}/delete`             suppression (refusée si des IP sont attribuées)
//! - `POST /ip-pools/{id}/populate|range|purge`
//! - `GET  /ip-pools/{id}/export.csv`
//! - `POST /ip-pools/{id}/addresses/{ip_id}`  action sur une adresse (champ `action`)
use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use serde::Serialize;
use serde_json::{json, Value};

use crate::auth::AdminUser;
use crate::error::{AppError, AppResult};
use crate::ippool;
use crate::models::IpPool;
use crate::state::AppState;
use crate::theme;

const PER_PAGE: i64 = 100;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/ip-pools", get(list).post(create))
        .route("/ip-pools/new", get(new_form))
        .route("/ip-pools/{id}", get(show).post(update))
        .route("/ip-pools/{id}/edit", get(edit_form))
        .route("/ip-pools/{id}/delete", post(delete))
        .route("/ip-pools/{id}/populate", post(populate))
        .route("/ip-pools/{id}/range", post(add_range))
        .route("/ip-pools/{id}/purge", post(purge))
        .route("/ip-pools/{id}/export.csv", get(export_csv))
        .route("/ip-pools/{id}/addresses/{ip_id}", post(address_action))
}

type F = HashMap<String, String>;

fn f(form: &F, k: &str) -> String {
    form.get(k).map(|s| s.trim().to_string()).unwrap_or_default()
}

fn checked(form: &F, k: &str) -> bool {
    matches!(form.get(k).map(String::as_str), Some("1" | "on" | "true" | "yes"))
}

fn to_pool(id: i64) -> Response {
    Redirect::to(&format!("/admin/ip-pools/{id}")).into_response()
}

async fn load_pool(state: &AppState, id: i64) -> AppResult<IpPool> {
    sqlx::query_as::<_, IpPool>("SELECT * FROM ip_pools WHERE id=$1")
        .bind(id)
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)
}

#[derive(Serialize)]
struct Stats {
    free: i64,
    assigned: i64,
    reserved: i64,
    total: i64,
    /// pourcentage occupé (attribuées + réservées)
    used_pct: i64,
    assigned_pct: f64,
    reserved_pct: f64,
}

impl Stats {
    fn new(free: i64, assigned: i64, reserved: i64) -> Self {
        let total = free + assigned + reserved;
        let pct = |n: i64| if total == 0 { 0.0 } else { (n as f64 * 1000.0 / total as f64).round() / 10.0 };
        Stats {
            free,
            assigned,
            reserved,
            total,
            used_pct: if total == 0 { 0 } else { ((assigned + reserved) * 100 + total - 1) / total },
            assigned_pct: pct(assigned),
            reserved_pct: pct(reserved),
        }
    }
}

async fn servers(state: &AppState) -> AppResult<Vec<Value>> {
    let rows: Vec<(i64, String, String, bool)> =
        sqlx::query_as("SELECT id, name, kind, active FROM servers ORDER BY name, id").fetch_all(&state.db).await?;
    Ok(rows.into_iter().map(|(id, name, kind, active)| json!({"id": id, "name": name, "kind": kind, "active": active})).collect())
}

// ---------------------------------------------------------------- liste

async fn list(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser) -> AppResult<Response> {
    let pools: Vec<IpPool> = sqlx::query_as("SELECT * FROM ip_pools ORDER BY family, name, id").fetch_all(&state.db).await?;
    let counts: Vec<(i64, i64, i64, i64)> = sqlx::query_as(
        "SELECT pool_id, COUNT(*) FILTER (WHERE status='free'), COUNT(*) FILTER (WHERE status='assigned'), \
         COUNT(*) FILTER (WHERE status='reserved') FROM ip_addresses GROUP BY pool_id",
    )
    .fetch_all(&state.db)
    .await?;
    let counts: HashMap<i64, (i64, i64, i64)> = counts.into_iter().map(|(p, a, b, c)| (p, (a, b, c))).collect();
    let srv: HashMap<i64, String> = servers(&state)
        .await?
        .into_iter()
        .filter_map(|s| Some((s["id"].as_i64()?, s["name"].as_str()?.to_string())))
        .collect();
    let products: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT p.id, COUNT(pr.id) FROM ip_pools p JOIN products pr ON pr.ip_pool_id=p.id OR pr.ip_pool6_id=p.id GROUP BY p.id",
    )
    .fetch_all(&state.db)
    .await?;
    let products: HashMap<i64, i64> = products.into_iter().collect();

    let mut totals = (0i64, 0i64, 0i64);
    let rows: Vec<Value> = pools
        .iter()
        .map(|p| {
            let (fr, asg, res) = counts.get(&p.id).copied().unwrap_or_default();
            totals = (totals.0 + fr, totals.1 + asg, totals.2 + res);
            json!({
                "pool": p,
                "stats": Stats::new(fr, asg, res),
                "server_name": p.server_id.and_then(|s| srv.get(&s).cloned()),
                "products": products.get(&p.id).copied().unwrap_or(0),
            })
        })
        .collect();
    let mut c = tera::Context::new();
    c.insert("pools", &rows);
    c.insert("totals", &Stats::new(totals.0, totals.1, totals.2));
    theme::render(&state, &ctx, "admin/ippools.html", c).await
}

// ---------------------------------------------------------------- formulaire

struct PoolInput {
    name: String,
    family: i32,
    cidr: String,
    gateway: String,
    dns: String,
    vlan: Option<i32>,
    bridge: String,
    mac_prefix: String,
    server_id: Option<i64>,
    notes: String,
}

/// Valide le formulaire ; `exclude` = id du pool édité (pour le contrôle de chevauchement).
async fn validate_form(state: &AppState, form: &F, exclude: Option<i64>) -> Result<PoolInput, String> {
    let name = f(form, "name");
    if name.is_empty() || name.chars().count() > 100 {
        return Err("Le nom est obligatoire (100 caractères maximum).".into());
    }
    let family: i32 = match f(form, "family").as_str() {
        "6" => 6,
        _ => 4,
    };
    let (net, gw) = ippool::validate_pool(family, &f(form, "cidr"), &f(form, "gateway")).map_err(|e| format!("{e:#}"))?;
    let dns = ippool::validate_dns(&f(form, "dns")).map_err(|e| format!("{e:#}"))?;
    let vlan = match f(form, "vlan").as_str() {
        "" => None,
        v => match v.parse::<i32>() {
            Ok(n) if (1..=4094).contains(&n) => Some(n),
            _ => return Err("Le VLAN doit être un nombre entre 1 et 4094.".into()),
        },
    };
    let bridge = f(form, "bridge");
    if bridge.len() > 15 || !bridge.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) {
        return Err("Nom de bridge invalide (15 caractères max : lettres, chiffres, . _ -).".into());
    }
    let mac_prefix = ippool::validate_mac_prefix(&f(form, "mac_prefix")).map_err(|e| format!("{e:#}"))?;
    let server_id = match f(form, "server_id").as_str() {
        "" | "0" => None,
        s => {
            let id: i64 = s.parse().map_err(|_| "Serveur invalide.".to_string())?;
            let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM servers WHERE id=$1)")
                .bind(id)
                .fetch_one(&state.db)
                .await
                .map_err(|e| e.to_string())?;
            if !exists {
                return Err("Serveur introuvable.".into());
            }
            Some(id)
        }
    };
    // Chevauchement avec un autre pool : une même IP ne doit jamais pouvoir être attribuée deux fois.
    let others: Vec<(i64, String, String)> = sqlx::query_as("SELECT id, name, cidr FROM ip_pools WHERE id <> $1")
        .bind(exclude.unwrap_or(0))
        .fetch_all(&state.db)
        .await
        .map_err(|e| e.to_string())?;
    for (_, oname, ocidr) in others {
        if let Ok(onet) = ippool::parse_cidr(&ocidr) {
            if ippool::overlaps(&net, &onet) {
                return Err(format!("Le réseau {net} chevauche celui du pool « {oname} » ({onet})."));
            }
        }
    }
    Ok(PoolInput {
        name,
        family,
        cidr: net.to_string(),
        gateway: gw.map(|g| g.to_string()).unwrap_or_default(),
        dns,
        vlan,
        bridge: if bridge.is_empty() { "vmbr0".into() } else { bridge },
        mac_prefix,
        server_id,
        notes: f(form, "notes").chars().take(2000).collect(),
    })
}

async fn render_form(state: &AppState, ctx: &crate::auth::Ctx, pool: Value, error: Option<String>) -> AppResult<Response> {
    let mut c = tera::Context::new();
    c.insert("p", &pool);
    c.insert("servers", &servers(state).await?);
    c.insert("error", &error);
    c.insert("v6_default", &ippool::DEFAULT_V6_MAX);
    theme::render(state, ctx, "admin/ippools_form.html", c).await
}

fn form_echo(form: &F, id: Option<i64>) -> Value {
    json!({
        "id": id,
        "name": f(form, "name"), "family": f(form, "family").parse::<i32>().unwrap_or(4),
        "cidr": f(form, "cidr"), "gateway": f(form, "gateway"), "dns": f(form, "dns"),
        "vlan": f(form, "vlan"), "bridge": f(form, "bridge"), "mac_prefix": f(form, "mac_prefix"),
        "server_id": f(form, "server_id").parse::<i64>().ok(), "notes": f(form, "notes"),
        "autofill": checked(form, "autofill"), "v6_max": f(form, "v6_max"),
    })
}

async fn new_form(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser) -> AppResult<Response> {
    render_form(
        &state,
        &ctx,
        json!({
            "id": null, "name": "", "family": 4, "cidr": "", "gateway": "", "dns": "1.1.1.1,8.8.8.8", "vlan": "",
            "bridge": "vmbr0", "mac_prefix": "", "server_id": null, "notes": "", "autofill": true,
            "v6_max": ippool::DEFAULT_V6_MAX,
        }),
        None,
    )
    .await
}

fn v6_max(form: &F) -> usize {
    f(form, "v6_max").parse::<usize>().ok().filter(|n| *n > 0).unwrap_or(ippool::DEFAULT_V6_MAX).min(ippool::MAX_BATCH)
}

async fn create(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Form(form): Form<F>) -> AppResult<Response> {
    let input = match validate_form(&state, &form, None).await {
        Ok(i) => i,
        Err(e) => return render_form(&state, &ctx, form_echo(&form, None), Some(e)).await,
    };
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO ip_pools (name, server_id, family, cidr, gateway, dns, vlan, bridge, mac_prefix, notes) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) RETURNING id",
    )
    .bind(&input.name)
    .bind(input.server_id)
    .bind(input.family)
    .bind(&input.cidr)
    .bind(&input.gateway)
    .bind(&input.dns)
    .bind(input.vlan)
    .bind(&input.bridge)
    .bind(&input.mac_prefix)
    .bind(&input.notes)
    .fetch_one(&state.db)
    .await?;
    ctx.log(&state, "admin.ippool.create", json!({"pool_id": id, "cidr": input.cidr})).await;
    if checked(&form, "autofill") {
        match ippool::populate(&state.db, id, v6_max(&form)).await {
            Ok(n) => ctx.flash(&state, "success", format!("Pool créé, {n} adresse(s) ajoutée(s).")).await,
            Err(e) => ctx.flash(&state, "warning", format!("Pool créé, mais le remplissage a échoué : {e:#}")).await,
        }
    } else {
        ctx.flash(&state, "success", "Pool créé.").await;
    }
    Ok(to_pool(id))
}

async fn edit_form(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    let pool = load_pool(&state, id).await?;
    let mut v = serde_json::to_value(&pool).map_err(anyhow::Error::from)?;
    v["vlan"] = pool.vlan.map(|n| json!(n.to_string())).unwrap_or(json!(""));
    v["autofill"] = json!(false);
    v["v6_max"] = json!(ippool::DEFAULT_V6_MAX);
    render_form(&state, &ctx, v, None).await
}

async fn update(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>, Form(form): Form<F>) -> AppResult<Response> {
    let pool = load_pool(&state, id).await?;
    let input = match validate_form(&state, &form, Some(id)).await {
        Ok(i) => i,
        Err(e) => return render_form(&state, &ctx, form_echo(&form, Some(id)), Some(e)).await,
    };
    // Changement de réseau : toutes les adresses existantes doivent rester dans le nouveau CIDR.
    if input.cidr != pool.cidr || input.family != pool.family {
        let net = ippool::parse_cidr(&input.cidr).map_err(AppError::Other)?;
        let addrs: Vec<String> = sqlx::query_scalar("SELECT address FROM ip_addresses WHERE pool_id=$1")
            .bind(id)
            .fetch_all(&state.db)
            .await?;
        let outside = addrs
            .iter()
            .filter(|a| a.parse::<std::net::IpAddr>().map(|ip| !net.contains(&ip)).unwrap_or(true))
            .count();
        if outside > 0 {
            let msg = format!(
                "{outside} adresse(s) existante(s) sont hors du nouveau réseau {net}. Supprimez les adresses libres (« Purger ») \
                 et libérez les adresses attribuées avant de changer le réseau."
            );
            return render_form(&state, &ctx, form_echo(&form, Some(id)), Some(msg)).await;
        }
    }
    sqlx::query(
        "UPDATE ip_pools SET name=$2, server_id=$3, family=$4, cidr=$5, gateway=$6, dns=$7, vlan=$8, bridge=$9, \
         mac_prefix=$10, notes=$11 WHERE id=$1",
    )
    .bind(id)
    .bind(&input.name)
    .bind(input.server_id)
    .bind(input.family)
    .bind(&input.cidr)
    .bind(&input.gateway)
    .bind(&input.dns)
    .bind(input.vlan)
    .bind(&input.bridge)
    .bind(&input.mac_prefix)
    .bind(&input.notes)
    .execute(&state.db)
    .await?;
    // La passerelle ne doit pas rester dans les adresses libres.
    if !input.gateway.is_empty() {
        sqlx::query("DELETE FROM ip_addresses WHERE pool_id=$1 AND address=$2 AND status='free'")
            .bind(id)
            .bind(&input.gateway)
            .execute(&state.db)
            .await?;
    }
    ctx.log(&state, "admin.ippool.update", json!({"pool_id": id})).await;
    if checked(&form, "autofill") {
        match ippool::populate(&state.db, id, v6_max(&form)).await {
            Ok(n) => ctx.flash(&state, "success", format!("Pool enregistré, {n} adresse(s) ajoutée(s).")).await,
            Err(e) => ctx.flash(&state, "warning", format!("Pool enregistré, mais le remplissage a échoué : {e:#}")).await,
        }
    } else {
        ctx.flash(&state, "success", "Pool enregistré.").await;
    }
    Ok(to_pool(id))
}

async fn delete(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    let pool = load_pool(&state, id).await?;
    let (_, assigned, _) = ippool::pool_stats(&state.db, id).await?;
    if assigned > 0 {
        ctx.flash(&state, "error", format!("Impossible de supprimer « {} » : {assigned} adresse(s) attribuée(s).", pool.name)).await;
        return Ok(to_pool(id));
    }
    sqlx::query("DELETE FROM ip_pools WHERE id=$1").bind(id).execute(&state.db).await?;
    ctx.log(&state, "admin.ippool.delete", json!({"pool_id": id, "name": pool.name, "cidr": pool.cidr})).await;
    ctx.flash(&state, "success", format!("Pool « {} » supprimé.", pool.name)).await;
    Ok(Redirect::to("/admin/ip-pools").into_response())
}

// ---------------------------------------------------------------- fiche d'un pool

#[derive(Serialize, sqlx::FromRow)]
struct AddrRow {
    id: i64,
    address: String,
    status: String,
    service_id: Option<i64>,
    is_primary: bool,
    mac: String,
    rdns: String,
    note: String,
    service_label: Option<String>,
    service_status: Option<String>,
    user_id: Option<i64>,
    user_email: Option<String>,
}

fn push_filters<'a>(qb: &mut sqlx::QueryBuilder<'a, sqlx::Postgres>, pool_id: i64, status: &str, search: &str) {
    qb.push(" WHERE a.pool_id = ").push_bind(pool_id);
    if matches!(status, "free" | "assigned" | "reserved") {
        qb.push(" AND a.status = ").push_bind(status.to_string());
    }
    if !search.is_empty() {
        let like = format!("%{}%", search.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"));
        qb.push(" AND (a.address ILIKE ").push_bind(like.clone());
        qb.push(" OR a.rdns ILIKE ").push_bind(like.clone());
        qb.push(" OR a.mac ILIKE ").push_bind(like.clone());
        qb.push(" OR a.note ILIKE ").push_bind(like.clone());
        qb.push(" OR u.email ILIKE ").push_bind(like);
        if let Ok(id) = search.trim_start_matches('#').parse::<i64>() {
            qb.push(" OR a.service_id = ").push_bind(id);
        }
        qb.push(")");
    }
}

fn pager(base: &str, params: &[(&str, &str)], page: i64, total: i64) -> Value {
    let pages = ((total + PER_PAGE - 1) / PER_PAGE).max(1);
    let qs = serde_urlencoded::to_string(params.iter().filter(|(_, v)| !v.is_empty()).collect::<Vec<_>>()).unwrap_or_default();
    let url = |p: i64| if qs.is_empty() { format!("{base}?page={p}") } else { format!("{base}?{qs}&page={p}") };
    let mut links = vec![];
    let mut last = 0;
    for p in 1..=pages {
        if p == 1 || p == pages || (p - page).abs() <= 2 {
            if last != 0 && p - last > 1 {
                links.push(json!({"gap": true}));
            }
            links.push(json!({"n": p, "url": url(p), "current": p == page}));
            last = p;
        }
    }
    json!({
        "page": page, "pages": pages, "total": total,
        "prev": (page > 1).then(|| url(page - 1)),
        "next": (page < pages).then(|| url(page + 1)),
        "links": links,
    })
}

async fn show(
    State(state): State<AppState>,
    AdminUser(_a, ctx): AdminUser,
    Path(id): Path<i64>,
    Query(q): Query<HashMap<String, String>>,
) -> AppResult<Response> {
    let pool = load_pool(&state, id).await?;
    let status = q.get("status").cloned().unwrap_or_default();
    let search = q.get("q").map(|s| s.trim().to_string()).unwrap_or_default();
    let page = q.get("page").and_then(|p| p.parse::<i64>().ok()).unwrap_or(1).max(1);

    let mut cq = sqlx::QueryBuilder::new(
        "SELECT COUNT(*) FROM ip_addresses a LEFT JOIN services s ON s.id=a.service_id LEFT JOIN users u ON u.id=s.user_id",
    );
    push_filters(&mut cq, id, &status, &search);
    let total: i64 = cq.build_query_scalar().fetch_one(&state.db).await?;

    let mut qb = sqlx::QueryBuilder::new(
        "SELECT a.id, a.address, a.status, a.service_id, a.is_primary, a.mac, a.rdns, a.note, \
                s.label AS service_label, s.status AS service_status, u.id AS user_id, u.email AS user_email \
         FROM ip_addresses a LEFT JOIN services s ON s.id=a.service_id LEFT JOIN users u ON u.id=s.user_id",
    );
    push_filters(&mut qb, id, &status, &search);
    qb.push(" ORDER BY a.address::inet LIMIT ").push_bind(PER_PAGE).push(" OFFSET ").push_bind((page - 1) * PER_PAGE);
    let addresses: Vec<AddrRow> = qb.build_query_as().fetch_all(&state.db).await?;

    let (fr, asg, res) = ippool::pool_stats(&state.db, id).await?;
    let server = match pool.server_id {
        Some(sid) => sqlx::query_as::<_, (i64, String, String)>("SELECT id, name, kind FROM servers WHERE id=$1")
            .bind(sid)
            .fetch_optional(&state.db)
            .await?
            .map(|(id, name, kind)| json!({"id": id, "name": name, "kind": kind})),
        None => None,
    };
    let products: Vec<(i64, String)> =
        sqlx::query_as("SELECT id, name FROM products WHERE ip_pool_id=$1 OR ip_pool6_id=$1 ORDER BY name")
            .bind(id)
            .fetch_all(&state.db)
            .await?;
    let capacity = ippool::parse_cidr(&pool.cidr)
        .map(|n| ippool::pool_hosts(&n, ippool::parse_ip(&pool.gateway).ok(), ippool::MAX_BATCH).len())
        .unwrap_or(0);

    let page_str = page.to_string();
    let ret_params: Vec<(&str, &str)> = vec![("status", status.as_str()), ("q", search.as_str()), ("page", page_str.as_str())];
    let ret = serde_urlencoded::to_string(ret_params.iter().filter(|(_, v)| !v.is_empty()).collect::<Vec<_>>()).unwrap_or_default();

    let mut c = tera::Context::new();
    c.insert("pool", &pool);
    c.insert("stats", &Stats::new(fr, asg, res));
    c.insert("server", &server);
    c.insert("products", &products.iter().map(|(i, n)| json!({"id": i, "name": n})).collect::<Vec<_>>());
    c.insert("addresses", &addresses);
    c.insert("status", &status);
    c.insert("q", &search);
    c.insert("ret", &ret);
    c.insert("capacity", &capacity);
    c.insert("v6_default", &ippool::DEFAULT_V6_MAX);
    c.insert("pager", &pager(&format!("/admin/ip-pools/{id}"), &[("status", &status), ("q", &search)], page, total));
    theme::render(&state, &ctx, "admin/ippools_show.html", c).await
}

// ---------------------------------------------------------------- remplissage / plages

async fn populate(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>, Form(form): Form<F>) -> AppResult<Response> {
    load_pool(&state, id).await?;
    match ippool::populate(&state.db, id, v6_max(&form)).await {
        Ok(0) => ctx.flash(&state, "info", "Aucune nouvelle adresse : le pool est déjà rempli.").await,
        Ok(n) => {
            ctx.log(&state, "admin.ippool.populate", json!({"pool_id": id, "added": n})).await;
            ctx.flash(&state, "success", format!("{n} adresse(s) ajoutée(s).")).await
        }
        Err(e) => ctx.flash(&state, "error", format!("Remplissage impossible : {e:#}")).await,
    }
    Ok(to_pool(id))
}

async fn add_range(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>, Form(form): Form<F>) -> AppResult<Response> {
    load_pool(&state, id).await?;
    match ippool::add_range(&state.db, id, &f(&form, "start"), &f(&form, "end")).await {
        Ok(0) => ctx.flash(&state, "info", "Aucune nouvelle adresse (déjà présentes dans le pool).").await,
        Ok(n) => {
            ctx.log(&state, "admin.ippool.range", json!({"pool_id": id, "start": f(&form, "start"), "end": f(&form, "end"), "added": n})).await;
            ctx.flash(&state, "success", format!("{n} adresse(s) ajoutée(s).")).await
        }
        Err(e) => ctx.flash(&state, "error", format!("{e:#}")).await,
    }
    Ok(to_pool(id))
}

async fn purge(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    load_pool(&state, id).await?;
    let n = ippool::purge_free(&state.db, id).await?;
    ctx.log(&state, "admin.ippool.purge", json!({"pool_id": id, "deleted": n})).await;
    ctx.flash(&state, "success", format!("{n} adresse(s) libre(s) supprimée(s).")).await;
    Ok(to_pool(id))
}

fn csv_field(s: &str) -> String {
    // Protège aussi contre l'injection de formules dans les tableurs.
    let s = if s.starts_with(['=', '+', '-', '@']) { format!("'{s}") } else { s.to_string() };
    if s.contains([',', '"', '\n', '\r', ';']) { format!("\"{}\"", s.replace('"', "\"\"")) } else { s }
}

async fn export_csv(State(state): State<AppState>, AdminUser(_a, _ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    let pool = load_pool(&state, id).await?;
    let rows: Vec<AddrRow> = sqlx::query_as(
        "SELECT a.id, a.address, a.status, a.service_id, a.is_primary, a.mac, a.rdns, a.note, \
                s.label AS service_label, s.status AS service_status, u.id AS user_id, u.email AS user_email \
         FROM ip_addresses a LEFT JOIN services s ON s.id=a.service_id LEFT JOIN users u ON u.id=s.user_id \
         WHERE a.pool_id=$1 ORDER BY a.address::inet",
    )
    .bind(id)
    .fetch_all(&state.db)
    .await?;
    let mut out = String::from("adresse,statut,service_id,client,primaire,mac,rdns,note\r\n");
    for r in rows {
        let line = [
            csv_field(&r.address),
            csv_field(&r.status),
            r.service_id.map(|s| s.to_string()).unwrap_or_default(),
            csv_field(r.user_email.as_deref().unwrap_or("")),
            if r.is_primary { "oui".into() } else { "non".into() },
            csv_field(&r.mac),
            csv_field(&r.rdns),
            csv_field(&r.note),
        ];
        out.push_str(&line.join(","));
        out.push_str("\r\n");
    }
    let fname: String = pool
        .name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    Ok((
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()),
            (header::CONTENT_DISPOSITION, format!("attachment; filename=\"pool-{id}-{fname}.csv\"")),
        ],
        out,
    )
        .into_response())
}

// ---------------------------------------------------------------- actions sur une adresse

async fn address_action(
    State(state): State<AppState>,
    AdminUser(_a, ctx): AdminUser,
    Path((id, ip_id)): Path<(i64, i64)>,
    Form(form): Form<F>,
) -> AppResult<Response> {
    let ip = ippool::get_address(&state.db, ip_id).await.map_err(|_| AppError::NotFound)?;
    if ip.pool_id != id {
        return Err(AppError::NotFound);
    }
    let action = f(&form, "action");
    let result: anyhow::Result<String> = match action.as_str() {
        "reserve" => {
            let note = f(&form, "note");
            ippool::reserve(&state.db, ip_id, (!note.is_empty()).then_some(note.as_str()))
                .await
                .map(|_| format!("{} réservée.", ip.address))
        }
        "unreserve" => ippool::unreserve(&state.db, ip_id).await.map(|_| format!("{} remise en libre.", ip.address)),
        "release" => {
            let r = ippool::release(&state.db, ip_id).await.map(|_| format!("{} libérée.", ip.address));
            if let (Ok(_), Some(sid)) = (&r, ip.service_id) {
                crate::provisioning::event(&state, sid, ctx.user_id(), "ip.release", &format!("IP {} libérée par l'administration", ip.address)).await;
            }
            r
        }
        "assign" => match f(&form, "service_id").trim_start_matches('#').parse::<i64>() {
            Ok(sid) => {
                let r = ippool::assign(&state.db, ip_id, sid).await.map(|_| format!("{} attribuée au service #{sid}.", ip.address));
                if r.is_ok() {
                    crate::provisioning::event(&state, sid, ctx.user_id(), "ip.assign", &format!("IP {} attribuée par l'administration", ip.address)).await;
                }
                r
            }
            Err(_) => Err(anyhow::anyhow!("Identifiant de service invalide")),
        },
        "primary" => ippool::set_primary(&state.db, ip_id).await.map(|_| format!("{} est désormais l'adresse primaire.", ip.address)),
        "update" => ippool::update_details(&state.db, ip_id, &f(&form, "rdns"), &f(&form, "mac"), &f(&form, "note"))
            .await
            .map(|_| format!("{} mise à jour.", ip.address)),
        "delete" => ippool::remove(&state.db, ip_id).await.map(|_| format!("{} supprimée du pool.", ip.address)),
        _ => Err(anyhow::anyhow!("Action inconnue")),
    };
    match result {
        Ok(msg) => {
            ctx.log(&state, "admin.ippool.address", json!({"pool_id": id, "ip_id": ip_id, "address": ip.address, "action": action})).await;
            ctx.flash(&state, "success", msg).await
        }
        Err(e) => ctx.flash(&state, "error", format!("{e:#}")).await,
    }
    // Retour sur la même page / mêmes filtres (paramètres re-sérialisés : pas de redirection ouverte).
    let ret = f(&form, "ret");
    let params: Vec<(String, String)> = serde_urlencoded::from_str(ret.trim_start_matches('?')).unwrap_or_default();
    let params: Vec<(String, String)> = params.into_iter().filter(|(k, _)| matches!(k.as_str(), "status" | "q" | "page")).collect();
    let qs = serde_urlencoded::to_string(&params).unwrap_or_default();
    let to = if qs.is_empty() { format!("/admin/ip-pools/{id}") } else { format!("/admin/ip-pools/{id}?{qs}") };
    Ok(Redirect::to(&to).into_response())
}

//! Admin — serveurs & panels (Proxmox, Virtualizor, Pterodactyl, FeatherPanel) :
//! CRUD, test de connexion, synchronisation et gestion des templates d'OS / eggs. (agent admin)
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;

use super::dashboard::{rows, rows_by, Fm};
use crate::auth::AdminUser;
use crate::error::{AppError, AppResult};
use crate::models::{cfg_bool, cfg_str, Server};
use crate::modules::{self, Field, KINDS};
use crate::state::AppState;
use crate::theme;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/servers", get(list).post(create))
        .route("/servers/new", get(new_form))
        .route("/servers/{id}", get(edit_form).post(update))
        .route("/servers/{id}/edit", get(edit_alias))
        .route("/servers/{id}/test", post(test))
        .route("/servers/{id}/sync-templates", post(sync_templates))
        .route("/servers/{id}/templates", post(save_templates))
        .route("/servers/{id}/templates/{tid}/delete", post(delete_template))
        .route("/servers/{id}/delete", post(delete))
}

/// Libellés des identifiants de connexion selon le type (None = champ inutilisé).
#[derive(Serialize)]
struct CredLabels {
    username: Option<&'static str>,
    username_help: &'static str,
    secret: Option<&'static str>,
    secret_help: &'static str,
    secret2: Option<&'static str>,
    secret2_help: &'static str,
    port: i32,
    hostname_help: &'static str,
}

fn cred_labels(kind: &str) -> CredLabels {
    match kind {
        "proxmox" => CredLabels {
            username: Some("ID du jeton (user@pam!nom)"),
            username_help: "Datacenter → Permissions → API Tokens. Ex : oxibill@pve!billing",
            secret: Some("Secret du jeton"),
            secret_help: "UUID affiché une seule fois à la création du jeton.",
            secret2: None,
            secret2_help: "",
            port: 8006,
            hostname_help: "Nom d'hôte ou IP du nœud / cluster Proxmox (sans https://).",
        },
        "virtualizor" => CredLabels {
            username: Some("Clé API"),
            username_help: "Panel admin Virtualizor → Configuration → API Credentials.",
            secret: Some("Mot de passe API"),
            secret_help: "",
            secret2: None,
            secret2_help: "",
            port: 4085,
            hostname_help: "Adresse du master Virtualizor (port admin 4085 par défaut).",
        },
        "pterodactyl" => CredLabels {
            username: None,
            username_help: "",
            secret: Some("Clé Application (ptla_)"),
            secret_help: "Panel → Administration → Application API, avec lecture/écriture sur Servers, Users, Nodes, Allocations, Nests, Eggs, Locations.",
            secret2: Some("Clé Client admin (ptlc_)"),
            secret2_help: "Compte → API Credentials d'un administrateur : nécessaire pour la console, les fichiers, l'alimentation et les sauvegardes.",
            port: 443,
            hostname_help: "Domaine du panel, ex : panel.example.com",
        },
        "featherpanel" => CredLabels {
            username: None,
            username_help: "",
            secret: Some("Clé API admin"),
            secret_help: "FeatherPanel → Administration → API Keys.",
            secret2: Some("Clé API client (optionnelle)"),
            secret2_help: "Utilisée pour la console et le gestionnaire de fichiers si l'API admin ne suffit pas.",
            port: 443,
            hostname_help: "Domaine du panel, ex : panel.example.com",
        },
        _ => CredLabels {
            username: Some("Identifiant"),
            username_help: "",
            secret: Some("Secret"),
            secret_help: "",
            secret2: Some("Secret secondaire"),
            secret2_help: "",
            port: 443,
            hostname_help: "",
        },
    }
}

fn kind_label(kind: &str) -> &'static str {
    KINDS.iter().find(|(k, _)| *k == kind).map(|(_, l)| *l).unwrap_or("Inconnu")
}

/// Données des formulaires par type : libellés + champs dynamiques `server_fields()` avec leur
/// valeur actuelle (`config` ne s'applique qu'au type `current_kind`).
fn kinds_context(current_kind: &str, config: &Value) -> Value {
    let kinds: Vec<Value> = KINDS
        .iter()
        .map(|(k, l)| {
            let (sf, _) = modules::fields_for_kind(k);
            let empty = json!({});
            let cfg = if *k == current_kind { config } else { &empty };
            json!({"key": k, "label": l, "fields": field_items(&sf, cfg), "creds": cred_labels(k)})
        })
        .collect();
    Value::Array(kinds)
}

/// Liste `{field, value, is_set}` pour le macro `admin/partials/fields.html`.
/// Valeur absente de la config = valeur par défaut du module ; les secrets ne sont jamais renvoyés.
pub fn field_items(fields: &[Field], config: &Value) -> Vec<Value> {
    fields
        .iter()
        .map(|f| {
            let has = config.get(f.key).is_some();
            let (value, is_set) = match f.kind {
                "password" => (String::new(), cfg_str(config, f.key).is_some()),
                "checkbox" if has => (if cfg_bool(config, f.key) { "1".into() } else { String::new() }, false),
                _ if has => (cfg_str(config, f.key).unwrap_or_default(), false),
                _ => (f.default.to_string(), false),
            };
            json!({"field": f, "value": value, "is_set": is_set})
        })
        .collect()
}

/// Lit les champs dynamiques soumis (`{prefix}{key}`) et les fusionne dans `config` :
/// chaînes (vides = supprimées), cases à cocher en booléens, mots de passe vides = inchangés.
pub fn read_dynamic_fields(f: &Fm, prefix: &str, fields: &[Field], old: &Value) -> Result<Value, String> {
    let mut out = old.as_object().cloned().unwrap_or_default();
    for fd in fields {
        let name = format!("{prefix}{}", fd.key);
        match fd.kind {
            "checkbox" => {
                out.insert(fd.key.into(), Value::Bool(f.b(&name)));
            }
            "password" => {
                let v = f.s(&name);
                if !v.is_empty() {
                    out.insert(fd.key.into(), Value::String(v));
                }
            }
            kind => {
                let v = if kind == "textarea" { f.raw(&name).trim().to_string() } else { f.s(&name) };
                if v.is_empty() {
                    if fd.required {
                        return Err(format!("Le champ « {} » est obligatoire.", fd.label));
                    }
                    out.remove(fd.key);
                } else {
                    if kind == "number" && v.replace(',', ".").parse::<f64>().is_err() {
                        return Err(format!("Le champ « {} » doit être un nombre.", fd.label));
                    }
                    if kind == "select" && !fd.choices.is_empty() && !fd.choices.iter().any(|(c, _)| *c == v) {
                        return Err(format!("Valeur invalide pour « {} ».", fd.label));
                    }
                    out.insert(fd.key.into(), Value::String(if kind == "number" { v.replace(',', ".") } else { v }));
                }
            }
        }
    }
    Ok(Value::Object(out))
}

/// Masque les identifiants d'un serveur dans un message d'erreur (certains modules incluent
/// l'URL complète de la requête, clés d'API comprises, dans leurs erreurs).
pub fn redact(msg: &str, s: &Server) -> String {
    let mut out = msg.to_string();
    let mut secrets: Vec<&str> = vec![s.secret.as_str(), s.secret2.as_str()];
    if s.kind == "virtualizor" {
        secrets.push(s.username.as_str()); // clé API Virtualizor
    }
    for sec in secrets {
        if sec.chars().count() < 4 {
            continue;
        }
        let enc = urlencoding::encode(sec).into_owned();
        out = out.replace(&enc, "••••").replace(sec, "••••");
    }
    out
}

async fn load_server(state: &AppState, id: i64) -> AppResult<Server> {
    sqlx::query_as::<_, Server>("SELECT * FROM servers WHERE id=$1")
        .bind(id)
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)
}

fn to_edit(id: i64) -> Response {
    Redirect::to(&format!("/admin/servers/{id}")).into_response()
}

// ---------------------------------------------------------------- liste

async fn list(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser) -> AppResult<Response> {
    let servers = rows(
        &state.db,
        "SELECT s.id, s.name, s.kind, s.hostname, s.port, s.active, s.verify_tls, s.max_services, s.created_at, \
                (SELECT COUNT(*) FROM services x WHERE x.server_id = s.id AND x.status IN ('active','suspended','provisioning','pending')) AS services, \
                (SELECT COUNT(*) FROM services x WHERE x.server_id = s.id AND x.status = 'failed') AS failed, \
                (SELECT COUNT(*) FROM os_templates t WHERE t.server_id = s.id) AS templates, \
                (SELECT COUNT(*) FROM products p WHERE p.server_id = s.id) AS products \
         FROM servers s ORDER BY s.active DESC, s.name",
    )
    .await?;
    let mut c = tera::Context::new();
    c.insert("servers", &servers);
    c.insert("kind_labels", &KINDS.iter().map(|(k, l)| (k.to_string(), l.to_string())).collect::<HashMap<_, _>>());
    c.insert("kinds", &KINDS);
    theme::render(&state, &ctx, "admin/servers.html", c).await
}

// ---------------------------------------------------------------- formulaire

async fn new_form(
    State(state): State<AppState>,
    AdminUser(_a, ctx): AdminUser,
    Query(q): Query<HashMap<String, String>>,
) -> AppResult<Response> {
    let kind = q.get("kind").filter(|k| KINDS.iter().any(|(kk, _)| kk == k)).cloned().unwrap_or_else(|| "proxmox".into());
    let mut c = tera::Context::new();
    c.insert("s", &json!({"kind": kind, "port": cred_labels(&kind).port, "verify_tls": true, "active": true, "name": "", "hostname": "", "username": ""}));
    c.insert("is_new", &true);
    c.insert("kinds", &kinds_context(&kind, &json!({})));
    c.insert("has_secret", &false);
    c.insert("has_secret2", &false);
    theme::render(&state, &ctx, "admin/servers_form.html", c).await
}

async fn edit_form(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    let s = load_server(&state, id).await?;
    let templates = rows_by(
        &state.db,
        "SELECT t.id, t.name, t.external_ref, t.family, t.visible, t.sort, t.config, \
                (SELECT COUNT(*) FROM services x WHERE x.template_id = t.id) AS used \
         FROM os_templates t WHERE t.server_id=$1 ORDER BY t.sort, t.name",
        id,
    )
    .await?;
    let stats = rows_by(
        &state.db,
        "SELECT status, COUNT(*) AS n FROM services WHERE server_id=$1 GROUP BY status ORDER BY status",
        id,
    )
    .await?;
    let products = rows_by(&state.db, "SELECT id, name, visible FROM products WHERE server_id=$1 ORDER BY sort, name", id).await?;
    let mut c = tera::Context::new();
    c.insert("s", &s);
    c.insert("is_new", &false);
    c.insert("kinds", &kinds_context(&s.kind, &s.config));
    c.insert("kind_label", kind_label(&s.kind));
    c.insert("has_secret", &!s.secret.is_empty());
    c.insert("has_secret2", &!s.secret2.is_empty());
    c.insert("templates", &templates);
    c.insert("service_stats", &stats);
    c.insert("products", &products);
    c.insert("families", &[("linux", "Linux"), ("windows", "Windows"), ("game", "Jeu"), ("other", "Autre")]);
    c.insert("base_url", &s.base_url());
    theme::render(&state, &ctx, "admin/servers_form.html", c).await
}

/// Champs fixes d'un serveur, validés.
struct ServerInput {
    name: String,
    kind: String,
    hostname: String,
    port: i32,
    username: String,
    secret: String,
    secret2: String,
    verify_tls: bool,
    max_services: Option<i32>,
    active: bool,
}

fn read_input(f: &Fm) -> Result<ServerInput, String> {
    let kind = f.s("kind");
    if !KINDS.iter().any(|(k, _)| *k == kind) {
        return Err("Type de serveur inconnu.".into());
    }
    let name = f.s("name");
    if name.is_empty() {
        return Err("Le nom est obligatoire.".into());
    }
    let hostname = f.s("hostname").trim_end_matches('/').to_string();
    if hostname.is_empty() || hostname.contains(char::is_whitespace) {
        return Err("Nom d'hôte invalide.".into());
    }
    let port = f.i32o("port").unwrap_or(cred_labels(&kind).port);
    if !(1..=65535).contains(&port) {
        return Err("Port invalide (1 à 65535).".into());
    }
    let max_services = match f.s("max_services").as_str() {
        "" => None,
        v => match v.parse::<i32>() {
            Ok(n) if n >= 0 => Some(n),
            _ => return Err("Nombre maximal de services invalide.".into()),
        },
    };
    Ok(ServerInput {
        name,
        hostname,
        port,
        username: f.s("username"),
        secret: f.s("secret"),
        secret2: f.s("secret2"),
        verify_tls: f.b("verify_tls"),
        max_services,
        active: f.b("active"),
        kind,
    })
}

async fn create(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Form(f): Form<Vec<(String, String)>>) -> AppResult<Response> {
    let f = Fm(f);
    let input = match read_input(&f) {
        Ok(i) => i,
        Err(e) => {
            ctx.flash(&state, "error", e).await;
            return Ok(Redirect::to(&format!("/admin/servers/new?kind={}", urlencoding::encode(&f.s("kind")))).into_response());
        }
    };
    let (sf, _) = modules::fields_for_kind(&input.kind);
    let config = match read_dynamic_fields(&f, &format!("cfg__{}__", input.kind), &sf, &json!({})) {
        Ok(c) => c,
        Err(e) => {
            ctx.flash(&state, "error", e).await;
            return Ok(Redirect::to(&format!("/admin/servers/new?kind={}", input.kind)).into_response());
        }
    };
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO servers (name, kind, hostname, port, username, secret, secret2, verify_tls, config, max_services, active) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11) RETURNING id",
    )
    .bind(&input.name)
    .bind(&input.kind)
    .bind(&input.hostname)
    .bind(input.port)
    .bind(&input.username)
    .bind(&input.secret)
    .bind(&input.secret2)
    .bind(input.verify_tls)
    .bind(&config)
    .bind(input.max_services)
    .bind(input.active)
    .fetch_one(&state.db)
    .await?;
    ctx.log(&state, "admin.server.create", json!({"server_id": id, "name": input.name, "kind": input.kind})).await;
    ctx.flash(&state, "success", "Serveur ajouté. Testez la connexion puis synchronisez les templates.").await;
    Ok(to_edit(id))
}

async fn update(
    State(state): State<AppState>,
    AdminUser(_a, ctx): AdminUser,
    Path(id): Path<i64>,
    Form(f): Form<Vec<(String, String)>>,
) -> AppResult<Response> {
    let f = Fm(f);
    let old = load_server(&state, id).await?;
    let input = match read_input(&f) {
        Ok(i) => i,
        Err(e) => {
            ctx.flash(&state, "error", e).await;
            return Ok(to_edit(id));
        }
    };
    let (sf, _) = modules::fields_for_kind(&input.kind);
    let base = if input.kind == old.kind { old.config.clone() } else { json!({}) };
    let config = match read_dynamic_fields(&f, &format!("cfg__{}__", input.kind), &sf, &base) {
        Ok(c) => c,
        Err(e) => {
            ctx.flash(&state, "error", e).await;
            return Ok(to_edit(id));
        }
    };
    // Secrets : champ vide = inchangé ; case « effacer » pour vider le secondaire.
    let secret = if input.secret.is_empty() { old.secret.clone() } else { input.secret.clone() };
    let secret2 = if f.b("clear_secret2") {
        String::new()
    } else if input.secret2.is_empty() {
        old.secret2.clone()
    } else {
        input.secret2.clone()
    };
    sqlx::query(
        "UPDATE servers SET name=$2, kind=$3, hostname=$4, port=$5, username=$6, secret=$7, secret2=$8, verify_tls=$9, \
                config=$10, max_services=$11, active=$12 WHERE id=$1",
    )
    .bind(id)
    .bind(&input.name)
    .bind(&input.kind)
    .bind(&input.hostname)
    .bind(input.port)
    .bind(&input.username)
    .bind(&secret)
    .bind(&secret2)
    .bind(input.verify_tls)
    .bind(&config)
    .bind(input.max_services)
    .bind(input.active)
    .execute(&state.db)
    .await?;
    ctx.log(
        &state,
        "admin.server.update",
        json!({"server_id": id, "name": input.name, "secret_changed": !input.secret.is_empty(), "secret2_changed": !input.secret2.is_empty()}),
    )
    .await;
    ctx.flash(&state, "success", "Serveur enregistré.").await;
    Ok(to_edit(id))
}

/// Alias `/servers/{id}/edit` -> `/servers/{id}`.
async fn edit_alias(_admin: AdminUser, Path(id): Path<i64>) -> Response {
    Redirect::permanent(&format!("/admin/servers/{id}")).into_response()
}

// ---------------------------------------------------------------- actions

async fn test(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    let s = load_server(&state, id).await?;
    let result = match modules::for_server(&s) {
        Ok(m) => tokio::time::timeout(std::time::Duration::from_secs(45), m.test_connection())
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("délai dépassé (45 s)"))),
        Err(e) => Err(e),
    };
    match result {
        Ok(msg) => {
            ctx.log(&state, "admin.server.test", json!({"server_id": id, "ok": true})).await;
            ctx.flash(&state, "success", format!("Connexion réussie : {}", redact(&msg, &s))).await
        }
        Err(e) => {
            let e = redact(&format!("{e:#}"), &s);
            ctx.log(&state, "admin.server.test", json!({"server_id": id, "ok": false, "error": e})).await;
            ctx.flash(&state, "error", format!("Échec de la connexion : {e}")).await
        }
    }
    Ok(to_edit(id))
}

async fn sync_templates(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    let s = load_server(&state, id).await?;
    let list = match modules::for_server(&s) {
        Ok(m) => tokio::time::timeout(std::time::Duration::from_secs(90), m.list_templates())
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("délai dépassé (90 s)"))),
        Err(e) => Err(e),
    };
    let list = match list {
        Ok(l) => l,
        Err(e) => {
            ctx.flash(&state, "error", format!("Synchronisation impossible : {}", redact(&format!("{e:#}"), &s))).await;
            return Ok(to_edit(id));
        }
    };
    let mut tx = state.db.begin().await?;
    let (mut added, mut updated) = (0u32, 0u32);
    let mut next_sort: i32 =
        sqlx::query_scalar("SELECT COALESCE(MAX(sort), 0) + 1 FROM os_templates WHERE server_id=$1").bind(id).fetch_one(&mut *tx).await?;
    for t in &list {
        // Le nom, la visibilité et l'ordre choisis par l'admin sont conservés ; seule la config distante est mise à jour.
        let r = sqlx::query("UPDATE os_templates SET config=$3 WHERE server_id=$1 AND external_ref=$2")
            .bind(id)
            .bind(&t.external_ref)
            .bind(&t.config)
            .execute(&mut *tx)
            .await?;
        if r.rows_affected() > 0 {
            updated += 1;
        } else {
            sqlx::query("INSERT INTO os_templates (server_id, name, external_ref, family, config, visible, sort) VALUES ($1,$2,$3,$4,$5,TRUE,$6)")
                .bind(id)
                .bind(&t.name)
                .bind(&t.external_ref)
                .bind(if t.family.is_empty() { "linux" } else { t.family.as_str() })
                .bind(&t.config)
                .bind(next_sort)
                .execute(&mut *tx)
                .await?;
            next_sort += 1;
            added += 1;
        }
    }
    let refs: Vec<String> = list.iter().map(|t| t.external_ref.clone()).collect();
    let missing: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM os_templates WHERE server_id=$1 AND NOT (external_ref = ANY($2))")
        .bind(id)
        .bind(&refs)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    ctx.log(&state, "admin.server.sync_templates", json!({"server_id": id, "added": added, "updated": updated})).await;
    let mut msg = format!("{} template(s) trouvé(s) : {added} ajouté(s), {updated} mis à jour.", list.len());
    if missing > 0 {
        msg.push_str(&format!(" {missing} template(s) local(aux) n'existe(nt) plus sur le panel."));
    }
    ctx.flash(&state, "success", msg).await;
    Ok(Redirect::to(&format!("/admin/servers/{id}#templates")).into_response())
}

async fn save_templates(
    State(state): State<AppState>,
    AdminUser(_a, ctx): AdminUser,
    Path(id): Path<i64>,
    Form(f): Form<Vec<(String, String)>>,
) -> AppResult<Response> {
    let f = Fm(f);
    load_server(&state, id).await?;
    let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM os_templates WHERE server_id=$1").bind(id).fetch_all(&state.db).await?;
    let mut tx = state.db.begin().await?;
    for tid in ids {
        if f.get(&format!("name_{tid}")).is_none() {
            continue;
        }
        let name = f.s(&format!("name_{tid}"));
        let family = match f.s(&format!("family_{tid}")).as_str() {
            fam @ ("linux" | "windows" | "game" | "other") => fam.to_string(),
            _ => "other".into(),
        };
        sqlx::query("UPDATE os_templates SET name=COALESCE(NULLIF($3,''), name), family=$4, visible=$5, sort=$6 WHERE id=$1 AND server_id=$2")
            .bind(tid)
            .bind(id)
            .bind(&name)
            .bind(&family)
            .bind(f.b(&format!("visible_{tid}")))
            .bind(f.i32_or(&format!("sort_{tid}"), 0))
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    ctx.flash(&state, "success", "Templates enregistrés.").await;
    Ok(Redirect::to(&format!("/admin/servers/{id}#templates")).into_response())
}

async fn delete_template(
    State(state): State<AppState>,
    AdminUser(_a, ctx): AdminUser,
    Path((id, tid)): Path<(i64, i64)>,
) -> AppResult<Response> {
    let r = sqlx::query("DELETE FROM os_templates WHERE id=$1 AND server_id=$2").bind(tid).bind(id).execute(&state.db).await?;
    if r.rows_affected() == 0 {
        return Err(AppError::NotFound);
    }
    ctx.flash(&state, "success", "Template supprimé.").await;
    Ok(Redirect::to(&format!("/admin/servers/{id}#templates")).into_response())
}

async fn delete(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    let s = load_server(&state, id).await?;
    let live: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM services WHERE server_id=$1 AND status IN ('active','suspended','provisioning','pending','failed')",
    )
    .bind(id)
    .fetch_one(&state.db)
    .await?;
    if live > 0 {
        ctx.flash(&state, "error", format!("Impossible : {live} service(s) sont encore rattachés à ce serveur. Migrez-les ou résiliez-les d'abord."))
            .await;
        return Ok(to_edit(id));
    }
    sqlx::query("DELETE FROM servers WHERE id=$1").bind(id).execute(&state.db).await?;
    ctx.log(&state, "admin.server.delete", json!({"server_id": id, "name": s.name})).await;
    ctx.flash(&state, "success", format!("Serveur « {} » supprimé.", s.name)).await;
    Ok(Redirect::to("/admin/servers").into_response())
}

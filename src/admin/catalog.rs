//! Admin — catalogue : catégories et produits (prix par cycle, module + champs dynamiques,
//! pools d'IP, options configurables, duplication). (agent admin)
use std::collections::{HashMap, HashSet};

use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use rust_decimal::Decimal;
use serde_json::{json, Value};
use sqlx::PgPool;

use super::dashboard::{parse_dec, rows, rows_by, slugify, Fm};
use super::servers::{field_items, read_dynamic_fields};
use crate::auth::AdminUser;
use crate::error::{AppError, AppResult};
use crate::models::{Category, Product, ProductOption, ProductPrice};
use crate::modules::{self, KINDS};
use crate::state::AppState;
use crate::theme;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/categories", get(cat_list).post(cat_create))
        .route("/categories/new", get(cat_new))
        .route("/categories/{id}", get(cat_edit).post(cat_update))
        .route("/categories/{id}/delete", post(cat_delete))
        .route("/products", get(prod_list).post(prod_create))
        .route("/products/new", get(prod_new))
        .route("/products/{id}", get(prod_edit).post(prod_update))
        .route("/products/{id}/edit", get(prod_edit_alias))
        .route("/categories/{id}/edit", get(cat_edit_alias))
        .route("/products/{id}/duplicate", post(prod_duplicate))
        .route("/products/{id}/delete", post(prod_delete))
}

pub const CYCLES: &[(&str, &str)] = &[
    ("monthly", "Mensuel"),
    ("quarterly", "Trimestriel"),
    ("semiannually", "Semestriel"),
    ("annually", "Annuel"),
    ("biennially", "Biennal"),
    ("onetime", "Paiement unique"),
];

const OPTION_KINDS: &[(&str, &str)] =
    &[("select", "Liste de choix"), ("number", "Nombre (prix unitaire)"), ("checkbox", "Case à cocher"), ("text", "Texte libre")];

/// Slug unique dans `table` (categories | products), en suffixant -2, -3…
async fn unique_slug(db: &PgPool, table: &str, base: &str, except: i64) -> AppResult<String> {
    let table = if table == "categories" { "categories" } else { "products" };
    let base = slugify(base);
    let mut candidate = base.clone();
    let mut n = 2;
    loop {
        let taken: bool = sqlx::query_scalar(&format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE slug=$1 AND id<>$2)"))
            .bind(&candidate)
            .bind(except)
            .fetch_one(db)
            .await?;
        if !taken {
            return Ok(candidate);
        }
        candidate = format!("{base}-{n}");
        n += 1;
    }
}

// =====================================================================
// Catégories
// =====================================================================

async fn cat_list(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser) -> AppResult<Response> {
    let cats = rows(
        &state.db,
        "SELECT c.*, (SELECT COUNT(*) FROM products p WHERE p.category_id = c.id) AS products \
         FROM categories c ORDER BY c.sort, c.name",
    )
    .await?;
    let orphans: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM products WHERE category_id IS NULL").fetch_one(&state.db).await?;
    let mut c = tera::Context::new();
    c.insert("categories", &cats);
    c.insert("orphans", &orphans);
    theme::render(&state, &ctx, "admin/categories.html", c).await
}

async fn cat_new(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser) -> AppResult<Response> {
    let next: i32 = sqlx::query_scalar("SELECT COALESCE(MAX(sort), -1) + 1 FROM categories").fetch_one(&state.db).await?;
    let mut c = tera::Context::new();
    c.insert("cat", &json!({"name": "", "slug": "", "description": "", "icon": "", "sort": next, "visible": true}));
    c.insert("is_new", &true);
    theme::render(&state, &ctx, "admin/categories_form.html", c).await
}

async fn cat_edit(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    let cat = sqlx::query_as::<_, Category>("SELECT * FROM categories WHERE id=$1")
        .bind(id)
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)?;
    let products = rows_by(&state.db, "SELECT id, name, visible FROM products WHERE category_id=$1 ORDER BY sort, name", id).await?;
    let mut c = tera::Context::new();
    c.insert("cat", &cat);
    c.insert("products", &products);
    c.insert("is_new", &false);
    theme::render(&state, &ctx, "admin/categories_form.html", c).await
}

async fn cat_save(state: &AppState, f: &Fm, id: Option<i64>) -> Result<i64, String> {
    let name = f.s("name");
    if name.is_empty() {
        return Err("Le nom est obligatoire.".into());
    }
    let slug_src = if f.s("slug").is_empty() { name.clone() } else { f.s("slug") };
    let slug = unique_slug(&state.db, "categories", &slug_src, id.unwrap_or(0)).await.map_err(|e| e.to_string())?;
    let q = match id {
        None => sqlx::query_scalar::<_, i64>(
            "INSERT INTO categories (name, slug, description, icon, sort, visible) VALUES ($1,$2,$3,$4,$5,$6) RETURNING id",
        ),
        Some(_) => sqlx::query_scalar::<_, i64>(
            "UPDATE categories SET name=$1, slug=$2, description=$3, icon=$4, sort=$5, visible=$6 WHERE id=$7 RETURNING id",
        ),
    };
    let q = q
        .bind(&name)
        .bind(&slug)
        .bind(f.raw("description").trim().to_string())
        .bind(f.s("icon"))
        .bind(f.i32_or("sort", 0))
        .bind(f.b("visible"));
    let q = match id {
        Some(cid) => q.bind(cid),
        None => q,
    };
    q.fetch_one(&state.db)
        .await
        .map_err(|e| {
            tracing::error!("catégorie: {e}");
            "Erreur lors de l'enregistrement de la catégorie.".to_string()
        })
}

async fn cat_create(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Form(f): Form<Vec<(String, String)>>) -> AppResult<Response> {
    let f = Fm(f);
    match cat_save(&state, &f, None).await {
        Ok(id) => {
            ctx.log(&state, "admin.category.create", json!({"category_id": id, "name": f.s("name")})).await;
            ctx.flash(&state, "success", "Catégorie créée.").await;
            Ok(Redirect::to("/admin/categories").into_response())
        }
        Err(e) => {
            ctx.flash(&state, "error", e).await;
            Ok(Redirect::to("/admin/categories/new").into_response())
        }
    }
}

async fn cat_update(
    State(state): State<AppState>,
    AdminUser(_a, ctx): AdminUser,
    Path(id): Path<i64>,
    Form(f): Form<Vec<(String, String)>>,
) -> AppResult<Response> {
    let f = Fm(f);
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM categories WHERE id=$1)").bind(id).fetch_one(&state.db).await?;
    if !exists {
        return Err(AppError::NotFound);
    }
    match cat_save(&state, &f, Some(id)).await {
        Ok(_) => {
            ctx.flash(&state, "success", "Catégorie enregistrée.").await;
            Ok(Redirect::to("/admin/categories").into_response())
        }
        Err(e) => {
            ctx.flash(&state, "error", e).await;
            Ok(Redirect::to(&format!("/admin/categories/{id}")).into_response())
        }
    }
}

async fn cat_delete(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    let name: Option<String> = sqlx::query_scalar("DELETE FROM categories WHERE id=$1 RETURNING name").bind(id).fetch_optional(&state.db).await?;
    let Some(name) = name else { return Err(AppError::NotFound) };
    ctx.log(&state, "admin.category.delete", json!({"category_id": id, "name": name})).await;
    ctx.flash(&state, "success", format!("Catégorie « {name} » supprimée (ses produits sont désormais sans catégorie).")).await;
    Ok(Redirect::to("/admin/categories").into_response())
}

// =====================================================================
// Produits
// =====================================================================

async fn prod_list(
    State(state): State<AppState>,
    AdminUser(_a, ctx): AdminUser,
    Query(q): Query<HashMap<String, String>>,
) -> AppResult<Response> {
    let cat_filter = q.get("category").cloned().unwrap_or_default();
    let mut qb = super::dashboard::json_qb();
    qb.push(
        "SELECT p.id, p.name, p.slug, p.visible, p.module, p.stock, p.sort, p.setup_fee, \
                c.name AS category, sv.name AS server, pr.cycle AS price_cycle, pr.price AS price, \
                (SELECT COUNT(*) FROM product_prices x WHERE x.product_id = p.id) AS cycles, \
                (SELECT COUNT(*) FROM product_options o WHERE o.product_id = p.id) AS options, \
                (SELECT COUNT(*) FROM services s WHERE s.product_id = p.id AND s.status IN ('active','suspended','provisioning','pending')) AS services \
         FROM products p \
         LEFT JOIN categories c ON c.id = p.category_id \
         LEFT JOIN servers sv ON sv.id = p.server_id \
         LEFT JOIN LATERAL (SELECT cycle, price FROM product_prices WHERE product_id = p.id \
              ORDER BY CASE cycle WHEN 'monthly' THEN 1 WHEN 'quarterly' THEN 2 WHEN 'semiannually' THEN 3 \
                                  WHEN 'annually' THEN 4 WHEN 'biennially' THEN 5 ELSE 6 END LIMIT 1) pr ON TRUE \
         WHERE TRUE",
    );
    if cat_filter == "none" {
        qb.push(" AND p.category_id IS NULL");
    } else if let Ok(cid) = cat_filter.parse::<i64>() {
        qb.push(" AND p.category_id = ").push_bind(cid);
    }
    qb.push(" ORDER BY c.sort NULLS LAST, c.name NULLS LAST, p.sort, p.name");
    let products = super::dashboard::json_fetch(qb, &state.db).await?;
    let categories = rows(&state.db, "SELECT id, name FROM categories ORDER BY sort, name").await?;
    let mut c = tera::Context::new();
    c.insert("products", &products);
    c.insert("categories", &categories);
    c.insert("category", &cat_filter);
    c.insert("kinds", &KINDS);
    theme::render(&state, &ctx, "admin/products.html", c).await
}

/// Contexte commun du formulaire produit.
async fn form_context(state: &AppState, product: &Value, module: &str, config: &Value) -> AppResult<tera::Context> {
    let db = &state.db;
    let categories = rows(db, "SELECT id, name FROM categories ORDER BY sort, name").await?;
    let servers = rows(db, "SELECT id, name, kind, active FROM servers ORDER BY name").await?;
    let pools = rows(db, "SELECT id, name, family, cidr, server_id FROM ip_pools ORDER BY family, name").await?;
    let modules_ctx: Vec<Value> = KINDS
        .iter()
        .map(|(k, l)| {
            let (_, pf) = modules::fields_for_kind(k);
            let empty = json!({});
            let cfg = if *k == module { config } else { &empty };
            json!({"key": k, "label": l, "fields": field_items(&pf, cfg)})
        })
        .collect();
    let mut c = tera::Context::new();
    c.insert("p", product);
    c.insert("categories", &categories);
    c.insert("servers", &servers);
    c.insert("pools", &pools);
    c.insert("modules", &modules_ctx);
    c.insert("cycles", &CYCLES);
    c.insert("option_kinds", &OPTION_KINDS);
    Ok(c)
}

async fn prod_new(
    State(state): State<AppState>,
    AdminUser(_a, ctx): AdminUser,
    Query(q): Query<HashMap<String, String>>,
) -> AppResult<Response> {
    let next: i32 = sqlx::query_scalar("SELECT COALESCE(MAX(sort), -1) + 1 FROM products").fetch_one(&state.db).await?;
    let category_id = q.get("category").and_then(|c| c.parse::<i64>().ok());
    let product = json!({
        "name": "", "slug": "", "description": "", "features_text": "", "category_id": category_id, "module": "none",
        "server_id": null, "ip_pool_id": null, "ip_pool6_id": null, "ipv4_count": 1, "ipv6_count": 0, "stock": null,
        "setup_fee": "0.00", "allow_template_choice": true, "visible": true, "sort": next,
    });
    let mut c = form_context(&state, &product, "none", &json!({})).await?;
    c.insert("is_new", &true);
    c.insert("prices", &json!({}));
    c.insert("options", &json!([]));
    c.insert("services_count", &0);
    theme::render(&state, &ctx, "admin/products_form.html", c).await
}

async fn prod_edit(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    let p = sqlx::query_as::<_, Product>("SELECT * FROM products WHERE id=$1")
        .bind(id)
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)?;
    let prices: Vec<ProductPrice> =
        sqlx::query_as("SELECT * FROM product_prices WHERE product_id=$1").bind(id).fetch_all(&state.db).await?;
    let options: Vec<ProductOption> =
        sqlx::query_as("SELECT * FROM product_options WHERE product_id=$1 ORDER BY sort, id").bind(id).fetch_all(&state.db).await?;
    let services_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM services WHERE product_id=$1 AND status IN ('active','suspended','provisioning','pending')",
    )
    .bind(id)
    .fetch_one(&state.db)
    .await?;
    let features_text = p
        .features
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join("\n"))
        .unwrap_or_default();
    let mut pv = serde_json::to_value(&p).map_err(anyhow::Error::from)?;
    pv["features_text"] = Value::String(features_text);
    let mut c = form_context(&state, &pv, &p.module, &p.module_config).await?;
    let price_map: serde_json::Map<String, Value> =
        prices.iter().map(|pr| (pr.cycle.clone(), Value::String(format!("{:.2}", pr.price)))).collect();
    let options_v: Vec<Value> = options
        .iter()
        .map(|o| {
            json!({
                "id": o.id, "name": o.name, "key": o.key, "kind": o.kind,
                "choices": if o.choices.is_array() { o.choices.clone() } else { json!([]) },
                "unit_price": format!("{:.2}", o.unit_price), "min_value": o.min_value, "max_value": o.max_value,
                "required": o.required,
            })
        })
        .collect();
    c.insert("is_new", &false);
    c.insert("prices", &price_map);
    c.insert("options", &options_v);
    c.insert("services_count", &services_count);
    theme::render(&state, &ctx, "admin/products_form.html", c).await
}

/// Option configurable validée.
struct OptionIn {
    id: Option<i64>,
    name: String,
    key: String,
    kind: String,
    choices: Value,
    unit_price: Decimal,
    min_value: Option<i32>,
    max_value: Option<i32>,
    required: bool,
}

fn read_options(f: &Fm) -> Result<Vec<OptionIn>, String> {
    let ids = f.all("opt_id");
    let names = f.all("opt_name");
    let keys = f.all("opt_key");
    let kinds = f.all("opt_kind");
    let prices = f.all("opt_unit_price");
    let mins = f.all("opt_min");
    let maxs = f.all("opt_max");
    let reqs = f.all("opt_required");
    let choices = f.all("opt_choices");
    let n = names.len();
    if [ids.len(), keys.len(), kinds.len(), prices.len(), mins.len(), maxs.len(), reqs.len(), choices.len()].iter().any(|l| *l != n) {
        return Err("Formulaire des options incomplet : rechargez la page.".into());
    }
    let mut out = vec![];
    let mut seen = HashSet::new();
    for i in 0..n {
        let name = names[i].clone();
        let mut key = keys[i].to_lowercase();
        if name.is_empty() && key.is_empty() {
            continue;
        }
        if name.is_empty() {
            return Err(format!("Option « {key} » : le nom est obligatoire."));
        }
        if key.is_empty() {
            key = slugify(&name).replace('-', "_");
        }
        if !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(format!("Option « {name} » : la clé ne peut contenir que lettres, chiffres et _."));
        }
        if !seen.insert(key.clone()) {
            return Err(format!("La clé d'option « {key} » est utilisée deux fois."));
        }
        let kind = kinds[i].clone();
        if !OPTION_KINDS.iter().any(|(k, _)| *k == kind) {
            return Err(format!("Option « {name} » : type invalide."));
        }
        let unit_price = match prices[i].as_str() {
            "" => Decimal::ZERO,
            v => parse_dec(v).ok_or_else(|| format!("Option « {name} » : prix unitaire invalide."))?,
        };
        let parse_bound = |v: &str| -> Result<Option<i32>, String> {
            if v.is_empty() { Ok(None) } else { v.parse::<i32>().map(Some).map_err(|_| format!("Option « {name} » : min/max invalide.")) }
        };
        let (min_value, max_value) = (parse_bound(&mins[i])?, parse_bound(&maxs[i])?);
        if let (Some(a), Some(b)) = (min_value, max_value) {
            if a > b {
                return Err(format!("Option « {name} » : le minimum dépasse le maximum."));
            }
        }
        // Choix : [{label, value, price}] — prix normalisé en chaîne décimale.
        let raw: Value = serde_json::from_str(if choices[i].is_empty() { "[]" } else { &choices[i] })
            .map_err(|_| format!("Option « {name} » : choix illisibles."))?;
        let mut list = vec![];
        let mut values_seen = HashSet::new();
        for ch in raw.as_array().cloned().unwrap_or_default() {
            let label = ch.get("label").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            let value = ch.get("value").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            let price_s = match ch.get("price") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Number(n)) => n.to_string(),
                _ => String::new(),
            };
            if label.is_empty() && value.is_empty() {
                continue;
            }
            let value = if value.is_empty() { label.clone() } else { value };
            let label = if label.is_empty() { value.clone() } else { label };
            if !values_seen.insert(value.clone()) {
                return Err(format!("Option « {name} » : la valeur « {value} » apparaît deux fois."));
            }
            let price = if price_s.trim().is_empty() {
                Decimal::ZERO
            } else {
                parse_dec(&price_s).ok_or_else(|| format!("Option « {name} » : prix invalide pour « {label} »."))?
            };
            list.push(json!({"label": label, "value": value, "price": format!("{:.2}", price)}));
        }
        if kind == "select" && list.is_empty() {
            return Err(format!("Option « {name} » : une liste de choix doit contenir au moins un choix."));
        }
        out.push(OptionIn {
            id: ids[i].parse().ok(),
            name,
            key,
            kind,
            choices: Value::Array(list),
            unit_price,
            min_value,
            max_value,
            required: reqs[i] == "1",
        });
    }
    Ok(out)
}

/// Enregistre (création si `id` = None) un produit complet. Retourne l'id et d'éventuels avertissements.
async fn prod_save(state: &AppState, f: &Fm, id: Option<i64>) -> Result<(i64, Vec<String>), String> {
    let db = &state.db;
    let err = |e: sqlx::Error| {
        tracing::error!("produit: {e}");
        "Erreur lors de l'enregistrement du produit.".to_string()
    };
    let mut warnings = vec![];
    let name = f.s("name");
    if name.is_empty() {
        return Err("Le nom du produit est obligatoire.".into());
    }
    let slug_src = if f.s("slug").is_empty() { name.clone() } else { f.s("slug") };
    let slug = unique_slug(db, "products", &slug_src, id.unwrap_or(0)).await.map_err(|e| e.to_string())?;
    let category_id = f.i64o("category_id");
    let features: Vec<Value> =
        f.raw("features").lines().map(str::trim).filter(|l| !l.is_empty()).map(|l| Value::String(l.to_string())).collect();
    let stock = match f.s("stock").as_str() {
        "" => None,
        v => Some(v.parse::<i32>().ok().filter(|n| *n >= 0).ok_or("Stock invalide (entier positif ou vide).")?),
    };
    let setup_fee = match f.s("setup_fee").as_str() {
        "" => Decimal::ZERO,
        v => parse_dec(v).filter(|d| *d >= Decimal::ZERO).ok_or("Frais d'installation invalides.")?,
    };
    // Prix par cycle
    let mut prices = vec![];
    for (cycle, label) in CYCLES {
        let v = f.s(&format!("price_{cycle}"));
        if v.is_empty() {
            continue;
        }
        let d = parse_dec(&v).filter(|d| *d >= Decimal::ZERO).ok_or_else(|| format!("Prix {label} invalide."))?;
        prices.push((*cycle, d));
    }
    if prices.is_empty() {
        warnings.push("Aucun prix défini : le produit ne pourra pas être commandé.".to_string());
    }
    // Module
    let module = f.s("module");
    let module = if KINDS.iter().any(|(k, _)| *k == module) { module } else { "none".to_string() };
    let server_id = f.i64o("server_id");
    if let Some(sid) = server_id {
        let kind: Option<String> = sqlx::query_scalar("SELECT kind FROM servers WHERE id=$1").bind(sid).fetch_optional(db).await.map_err(err)?;
        match kind {
            Some(k) if k == module => {}
            Some(_) => return Err("Le serveur choisi ne correspond pas au module du produit.".into()),
            None => return Err("Serveur introuvable.".into()),
        }
    } else if module != "none" {
        warnings.push("Aucun serveur sélectionné : le provisioning choisira un serveur actif du même type.".to_string());
    }
    let old_cfg: Value = match id {
        Some(pid) => sqlx::query_as::<_, (String, Value)>("SELECT module, module_config FROM products WHERE id=$1")
            .bind(pid)
            .fetch_optional(db)
            .await
            .map_err(err)?
            .map(|(m, c)| if m == module { c } else { json!({}) })
            .unwrap_or_else(|| json!({})),
        None => json!({}),
    };
    let module_config = if module == "none" {
        old_cfg
    } else {
        let (_, pf) = modules::fields_for_kind(&module);
        read_dynamic_fields(f, &format!("mc__{module}__"), &pf, &old_cfg)?
    };
    // Réseau
    let pool_family = |pid: Option<i64>| async move {
        match pid {
            None => Ok(None),
            Some(p) => sqlx::query_scalar::<_, i32>("SELECT family FROM ip_pools WHERE id=$1").bind(p).fetch_optional(db).await.map(Some),
        }
    };
    let ip_pool_id = f.i64o("ip_pool_id");
    let ip_pool6_id = f.i64o("ip_pool6_id");
    if let Some(fam) = pool_family(ip_pool_id).await.map_err(err)? {
        if fam != Some(4) {
            return Err("Le pool IPv4 sélectionné est invalide.".into());
        }
    }
    if let Some(fam) = pool_family(ip_pool6_id).await.map_err(err)? {
        if fam != Some(6) {
            return Err("Le pool IPv6 sélectionné est invalide.".into());
        }
    }
    let ipv4_count = f.i32_or("ipv4_count", 0).clamp(0, 256);
    let ipv6_count = f.i32_or("ipv6_count", 0).clamp(0, 256);
    let options = read_options(f)?;

    let mut tx = db.begin().await.map_err(err)?;
    let sql_fields = "category_id, slug, name, description, features, module, server_id, module_config, ip_pool_id, ip_pool6_id, \
                      ipv4_count, ipv6_count, stock, setup_fee, allow_template_choice, visible, sort";
    let insert_sql =
        format!("INSERT INTO products ({sql_fields}) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17) RETURNING id");
    let q = match id {
        None => sqlx::query_scalar::<_, i64>(&insert_sql),
        Some(_) => sqlx::query_scalar::<_, i64>(
            "UPDATE products SET category_id=$1, slug=$2, name=$3, description=$4, features=$5, module=$6, server_id=$7, \
               module_config=$8, ip_pool_id=$9, ip_pool6_id=$10, ipv4_count=$11, ipv6_count=$12, stock=$13, setup_fee=$14, \
               allow_template_choice=$15, visible=$16, sort=$17 WHERE id=$18 RETURNING id",
        ),
    };
    let q = q
        .bind(category_id)
        .bind(&slug)
        .bind(&name)
        .bind(f.raw("description").trim().to_string())
        .bind(Value::Array(features))
        .bind(&module)
        .bind(server_id)
        .bind(&module_config)
        .bind(ip_pool_id)
        .bind(ip_pool6_id)
        .bind(ipv4_count)
        .bind(ipv6_count)
        .bind(stock)
        .bind(setup_fee)
        .bind(f.b("allow_template_choice"))
        .bind(f.b("visible"))
        .bind(f.i32_or("sort", 0));
    let q = match id {
        Some(pid) => q.bind(pid),
        None => q,
    };
    let pid = q.fetch_one(&mut *tx).await.map_err(err)?;

    let cycles: Vec<String> = prices.iter().map(|(c, _)| c.to_string()).collect();
    sqlx::query("DELETE FROM product_prices WHERE product_id=$1 AND NOT (cycle = ANY($2))")
        .bind(pid)
        .bind(&cycles)
        .execute(&mut *tx)
        .await
        .map_err(err)?;
    for (cycle, price) in &prices {
        sqlx::query(
            "INSERT INTO product_prices (product_id, cycle, price) VALUES ($1,$2,$3) \
             ON CONFLICT (product_id, cycle) DO UPDATE SET price = EXCLUDED.price",
        )
        .bind(pid)
        .bind(cycle)
        .bind(price)
        .execute(&mut *tx)
        .await
        .map_err(err)?;
    }

    let keep: Vec<i64> = options.iter().filter_map(|o| o.id).collect();
    sqlx::query("DELETE FROM product_options WHERE product_id=$1 AND NOT (id = ANY($2))")
        .bind(pid)
        .bind(&keep)
        .execute(&mut *tx)
        .await
        .map_err(err)?;
    for (i, o) in options.iter().enumerate() {
        let updated = match o.id {
            Some(oid) => sqlx::query(
                "UPDATE product_options SET name=$3, key=$4, kind=$5, choices=$6, unit_price=$7, min_value=$8, max_value=$9, \
                        required=$10, sort=$11 WHERE id=$1 AND product_id=$2",
            )
            .bind(oid)
            .bind(pid)
            .bind(&o.name)
            .bind(&o.key)
            .bind(&o.kind)
            .bind(&o.choices)
            .bind(o.unit_price)
            .bind(o.min_value)
            .bind(o.max_value)
            .bind(o.required)
            .bind(i as i32)
            .execute(&mut *tx)
            .await
            .map_err(err)?
            .rows_affected()
                > 0,
            None => false,
        };
        if !updated {
            sqlx::query(
                "INSERT INTO product_options (product_id, name, key, kind, choices, unit_price, min_value, max_value, required, sort) \
                 VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)",
            )
            .bind(pid)
            .bind(&o.name)
            .bind(&o.key)
            .bind(&o.kind)
            .bind(&o.choices)
            .bind(o.unit_price)
            .bind(o.min_value)
            .bind(o.max_value)
            .bind(o.required)
            .bind(i as i32)
            .execute(&mut *tx)
            .await
            .map_err(err)?;
        }
    }
    tx.commit().await.map_err(err)?;
    Ok((pid, warnings))
}

async fn prod_create(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Form(f): Form<Vec<(String, String)>>) -> AppResult<Response> {
    let f = Fm(f);
    match prod_save(&state, &f, None).await {
        Ok((id, warnings)) => {
            ctx.log(&state, "admin.product.create", json!({"product_id": id, "name": f.s("name")})).await;
            ctx.flash(&state, "success", "Produit créé.").await;
            for w in warnings {
                ctx.flash(&state, "warning", w).await;
            }
            Ok(Redirect::to(&format!("/admin/products/{id}")).into_response())
        }
        Err(e) => {
            ctx.flash(&state, "error", e).await;
            Ok(Redirect::to("/admin/products/new").into_response())
        }
    }
}

async fn prod_update(
    State(state): State<AppState>,
    AdminUser(_a, ctx): AdminUser,
    Path(id): Path<i64>,
    Form(f): Form<Vec<(String, String)>>,
) -> AppResult<Response> {
    let f = Fm(f);
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM products WHERE id=$1)").bind(id).fetch_one(&state.db).await?;
    if !exists {
        return Err(AppError::NotFound);
    }
    let tab = f.s("_tab");
    let anchor = if tab.chars().all(|c| c.is_ascii_alphanumeric()) && !tab.is_empty() { format!("#{tab}") } else { String::new() };
    match prod_save(&state, &f, Some(id)).await {
        Ok((_, warnings)) => {
            ctx.log(&state, "admin.product.update", json!({"product_id": id, "name": f.s("name")})).await;
            ctx.flash(&state, "success", "Produit enregistré.").await;
            for w in warnings {
                ctx.flash(&state, "warning", w).await;
            }
        }
        Err(e) => ctx.flash(&state, "error", e).await,
    }
    Ok(Redirect::to(&format!("/admin/products/{id}{anchor}")).into_response())
}

/// Alias `/products/{id}/edit` -> `/products/{id}` (liens d'autres sections).
async fn prod_edit_alias(_admin: AdminUser, Path(id): Path<i64>) -> Response {
    Redirect::permanent(&format!("/admin/products/{id}")).into_response()
}

async fn cat_edit_alias(_admin: AdminUser, Path(id): Path<i64>) -> Response {
    Redirect::permanent(&format!("/admin/categories/{id}")).into_response()
}

async fn prod_duplicate(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    let (name, slug): (String, String) = sqlx::query_as("SELECT name, slug FROM products WHERE id=$1")
        .bind(id)
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)?;
    let new_slug = unique_slug(&state.db, "products", &format!("{slug}-copie"), 0).await?;
    let mut tx = state.db.begin().await?;
    let new_id: i64 = sqlx::query_scalar(
        "INSERT INTO products (category_id, slug, name, description, features, module, server_id, module_config, ip_pool_id, \
                               ip_pool6_id, ipv4_count, ipv6_count, stock, setup_fee, allow_template_choice, visible, sort) \
         SELECT category_id, $2, name || ' (copie)', description, features, module, server_id, module_config, ip_pool_id, \
                ip_pool6_id, ipv4_count, ipv6_count, stock, setup_fee, allow_template_choice, FALSE, sort + 1 \
         FROM products WHERE id=$1 RETURNING id",
    )
    .bind(id)
    .bind(&new_slug)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO product_prices (product_id, cycle, price) SELECT $2, cycle, price FROM product_prices WHERE product_id=$1")
        .bind(id)
        .bind(new_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO product_options (product_id, name, key, kind, choices, unit_price, min_value, max_value, required, sort) \
         SELECT $2, name, key, kind, choices, unit_price, min_value, max_value, required, sort FROM product_options WHERE product_id=$1",
    )
    .bind(id)
    .bind(new_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    ctx.log(&state, "admin.product.duplicate", json!({"from": id, "product_id": new_id})).await;
    ctx.flash(&state, "success", format!("« {name} » dupliqué. La copie est masquée tant que vous ne l'avez pas rendue visible.")).await;
    Ok(Redirect::to(&format!("/admin/products/{new_id}")).into_response())
}

async fn prod_delete(State(state): State<AppState>, AdminUser(_a, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    let name: String = sqlx::query_scalar("SELECT name FROM products WHERE id=$1")
        .bind(id)
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)?;
    let live: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM services WHERE product_id=$1 AND status IN ('active','suspended','provisioning','pending')",
    )
    .bind(id)
    .fetch_one(&state.db)
    .await?;
    if live > 0 {
        ctx.flash(
            &state,
            "error",
            format!("Impossible de supprimer « {name} » : {live} service(s) actif(s) l'utilisent. Masquez-le plutôt pour arrêter les ventes."),
        )
        .await;
        return Ok(Redirect::to(&format!("/admin/products/{id}")).into_response());
    }
    sqlx::query("DELETE FROM products WHERE id=$1").bind(id).execute(&state.db).await?;
    ctx.log(&state, "admin.product.delete", json!({"product_id": id, "name": name})).await;
    ctx.flash(&state, "success", format!("Produit « {name} » supprimé.")).await;
    Ok(Redirect::to("/admin/products").into_response())
}

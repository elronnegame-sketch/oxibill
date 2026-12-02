//! Site public : accueil, boutique, panier, checkout, pages CMS, annonces. (agent site)
pub mod auth_routes;

use std::collections::{BTreeMap, HashMap};

use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::auth::Ctx;
use crate::billing;
use crate::cart::{Cart, CartItem};
use crate::error::{html_escape, AppError, AppResult};
use crate::models::{cycle_label, cycle_months, Category, OsTemplate, Product, ProductOption, ProductPrice};
use crate::state::AppState;
use crate::theme;

/// Nombre maximum de lignes dans un panier.
const MAX_CART_ITEMS: usize = 20;
/// Ordre d'affichage des cycles de facturation.
const CYCLE_ORDER: [&str; 6] = ["monthly", "quarterly", "semiannually", "annually", "biennially", "onetime"];

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(home))
        .route("/store", get(store))
        .route("/store/{slug}", get(category_page))
        .route("/product/{slug}", get(product_page))
        .route("/cart", get(cart_page))
        .route("/cart/add", post(cart_add))
        .route("/cart/remove", post(cart_remove))
        .route("/cart/clear", post(cart_clear))
        .route("/cart/coupon", post(cart_coupon))
        .route("/checkout", post(checkout))
        .route("/page/{slug}", get(cms_page))
        .route("/announcements", get(announcements))
        .route("/announcements/{id}", get(announcement))
}

// ---------------------------------------------------------------------------
// Modèles propres au site
// ---------------------------------------------------------------------------

/// Page CMS (table `pages`).
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct Page {
    pub id: i64,
    pub slug: String,
    pub title: String,
    pub body: String,
    pub published: bool,
    pub show_in_nav: bool,
    pub sort: i32,
}

/// Annonce (table `announcements`).
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct Announcement {
    pub id: i64,
    pub title: String,
    pub body: String,
    pub published: bool,
    pub created_at: DateTime<Utc>,
}

/// Contenu d'annonce : HTML s'il contient des balises, sinon texte échappé avec retours à la ligne.
fn announcement_html(body: &str) -> String {
    if body.contains('<') && body.contains('>') {
        body.to_string()
    } else {
        body.split("\n\n")
            .filter(|p| !p.trim().is_empty())
            .map(|p| format!("<p>{}</p>", html_escape(p.trim()).replace('\n', "<br>")))
            .collect()
    }
}

/// Extrait texte (sans balises) pour les aperçus.
fn excerpt(body: &str, max: usize) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for ch in body.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    let text = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() > max {
        format!("{}…", text.chars().take(max).collect::<String>().trim_end())
    } else {
        text
    }
}

fn announcement_value(a: &Announcement) -> Value {
    json!({
        "id": a.id,
        "title": a.title,
        "body_html": announcement_html(&a.body),
        "excerpt": excerpt(&a.body, 180),
        "created_at": a.created_at,
    })
}

// ---------------------------------------------------------------------------
// Prix et cartes produits
// ---------------------------------------------------------------------------

fn cycle_rank(c: &str) -> usize {
    CYCLE_ORDER.iter().position(|x| *x == c).unwrap_or(99)
}

/// Prix ramené au mois (paiement unique : prix tel quel).
fn per_month(p: &ProductPrice) -> Decimal {
    match cycle_months(&p.cycle) {
        0 => p.price,
        m => (p.price / Decimal::from(m)).round_dp(2),
    }
}

/// Prix « à partir de » : le cycle le moins cher ramené au mois (les cycles récurrents d'abord).
fn starting_price(prices: &[ProductPrice]) -> Option<Value> {
    let recurring: Vec<&ProductPrice> = prices.iter().filter(|p| cycle_months(&p.cycle) > 0).collect();
    let pool: Vec<&ProductPrice> = if recurring.is_empty() { prices.iter().collect() } else { recurring };
    let best = pool.into_iter().min_by(|a, b| per_month(a).cmp(&per_month(b)))?;
    let onetime = cycle_months(&best.cycle) == 0;
    Some(json!({
        "amount": per_month(best),
        "cycle": best.cycle,
        "onetime": onetime,
        "suffix": if onetime { "paiement unique" } else { "/mois" },
    }))
}

/// Normalise `products.features` en liste de chaînes.
fn features_list(v: &Value) -> Vec<String> {
    match v {
        Value::Array(a) => a
            .iter()
            .filter_map(|f| match f {
                Value::String(s) => Some(s.clone()),
                Value::Object(o) => o
                    .get("label")
                    .or_else(|| o.get("text"))
                    .or_else(|| o.get("name"))
                    .and_then(|x| x.as_str())
                    .map(String::from),
                Value::Null => None,
                other => Some(other.to_string()),
            })
            .filter(|s| !s.trim().is_empty())
            .collect(),
        Value::String(s) => s.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect(),
        _ => vec![],
    }
}

async fn prices_for(state: &AppState, ids: &[i64]) -> AppResult<HashMap<i64, Vec<ProductPrice>>> {
    let mut map: HashMap<i64, Vec<ProductPrice>> = HashMap::new();
    if ids.is_empty() {
        return Ok(map);
    }
    let rows = sqlx::query_as::<_, ProductPrice>("SELECT * FROM product_prices WHERE product_id = ANY($1)")
        .bind(ids)
        .fetch_all(&state.db)
        .await?;
    for r in rows {
        map.entry(r.product_id).or_default().push(r);
    }
    for v in map.values_mut() {
        v.sort_by_key(|p| cycle_rank(&p.cycle));
    }
    Ok(map)
}

/// Construit les cartes produits (données affichées par `partials/product_card.html`).
async fn product_cards(state: &AppState, products: Vec<Product>) -> AppResult<Vec<Value>> {
    let ids: Vec<i64> = products.iter().map(|p| p.id).collect();
    let prices = prices_for(state, &ids).await?;
    Ok(products
        .into_iter()
        .map(|p| {
            let pr = prices.get(&p.id).cloned().unwrap_or_default();
            json!({
                "id": p.id,
                "slug": p.slug,
                "name": p.name,
                "description": excerpt(&p.description, 160),
                "features": features_list(&p.features),
                "from": starting_price(&pr),
                "orderable": !pr.is_empty() && p.stock.map(|s| s > 0).unwrap_or(true),
                "out_of_stock": p.stock.map(|s| s <= 0).unwrap_or(false),
                "stock": p.stock,
                "setup_fee": p.setup_fee,
                "has_setup": p.setup_fee > Decimal::ZERO,
            })
        })
        .collect())
}

async fn visible_categories(state: &AppState) -> AppResult<Vec<Category>> {
    Ok(sqlx::query_as::<_, Category>("SELECT * FROM categories WHERE visible ORDER BY sort, name")
        .fetch_all(&state.db)
        .await?)
}

async fn visible_products(state: &AppState, category_id: i64) -> AppResult<Vec<Product>> {
    Ok(sqlx::query_as::<_, Product>("SELECT * FROM products WHERE visible AND category_id=$1 ORDER BY sort, name")
        .bind(category_id)
        .fetch_all(&state.db)
        .await?)
}

/// Catégories visibles avec leurs produits (limités à `limit` par catégorie si fourni).
async fn categories_with_products(state: &AppState, limit: Option<usize>) -> AppResult<Vec<Value>> {
    let mut out = vec![];
    for c in visible_categories(state).await? {
        let products = visible_products(state, c.id).await?;
        let total = products.len();
        let shown: Vec<Product> = match limit {
            Some(n) => products.into_iter().take(n).collect(),
            None => products,
        };
        let cards = product_cards(state, shown).await?;
        out.push(json!({ "category": c, "products": cards, "total": total }));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Pages publiques
// ---------------------------------------------------------------------------

async fn home(State(state): State<AppState>, ctx: Ctx) -> AppResult<Response> {
    let categories = categories_with_products(&state, Some(3)).await?;
    let anns = sqlx::query_as::<_, Announcement>(
        "SELECT id, title, body, published, created_at FROM announcements WHERE published ORDER BY created_at DESC LIMIT 3",
    )
    .fetch_all(&state.db)
    .await?;
    let mut c = tera::Context::new();
    c.insert("categories", &categories);
    c.insert("announcements", &anns.iter().map(announcement_value).collect::<Vec<_>>());
    theme::render(&state, &ctx, "site/home.html", c).await
}

async fn store(State(state): State<AppState>, ctx: Ctx) -> AppResult<Response> {
    let categories = categories_with_products(&state, None).await?;
    let mut c = tera::Context::new();
    c.insert("categories", &categories);
    theme::render(&state, &ctx, "site/store.html", c).await
}

async fn category_page(State(state): State<AppState>, ctx: Ctx, Path(slug): Path<String>) -> AppResult<Response> {
    let cat = sqlx::query_as::<_, Category>("SELECT * FROM categories WHERE slug=$1 AND visible")
        .bind(&slug)
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)?;
    let products = product_cards(&state, visible_products(&state, cat.id).await?).await?;
    let mut c = tera::Context::new();
    c.insert("category", &cat);
    c.insert("products", &products);
    c.insert("categories", &visible_categories(&state).await?);
    theme::render(&state, &ctx, "site/category.html", c).await
}

#[derive(Deserialize)]
struct EditQuery {
    edit: Option<usize>,
}

/// Choix normalisés d'une option `select` : [{label, value, price}].
fn option_choices(o: &ProductOption) -> Vec<Value> {
    o.choices
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|c| {
                    let value = match c.get("value")? {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    let label = c.get("label").and_then(|l| l.as_str()).map(String::from).unwrap_or_else(|| value.clone());
                    let price = c.get("price").map(json_decimal).unwrap_or_default();
                    Some(json!({ "label": label, "value": value, "price": price, "has_price": price > Decimal::ZERO }))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn json_decimal(v: &Value) -> Decimal {
    match v {
        Value::String(s) => s.trim().replace(',', ".").parse().unwrap_or_default(),
        Value::Number(n) => n.to_string().parse().unwrap_or_default(),
        _ => Decimal::ZERO,
    }
}

async fn load_product(state: &AppState, slug: &str) -> AppResult<Product> {
    sqlx::query_as::<_, Product>("SELECT * FROM products WHERE slug=$1 AND visible")
        .bind(slug)
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)
}

async fn product_prices(state: &AppState, product_id: i64) -> AppResult<Vec<ProductPrice>> {
    let mut v = sqlx::query_as::<_, ProductPrice>("SELECT * FROM product_prices WHERE product_id=$1")
        .bind(product_id)
        .fetch_all(&state.db)
        .await?;
    v.sort_by_key(|p| cycle_rank(&p.cycle));
    Ok(v)
}

async fn product_options(state: &AppState, product_id: i64) -> AppResult<Vec<ProductOption>> {
    Ok(sqlx::query_as::<_, ProductOption>("SELECT * FROM product_options WHERE product_id=$1 ORDER BY sort, id")
        .bind(product_id)
        .fetch_all(&state.db)
        .await?)
}

/// Templates d'OS / eggs proposés pour un produit (vide si le choix n'est pas autorisé).
async fn product_templates(state: &AppState, p: &Product) -> AppResult<Vec<OsTemplate>> {
    match (p.allow_template_choice, p.server_id) {
        (true, Some(sid)) => Ok(sqlx::query_as::<_, OsTemplate>(
            "SELECT * FROM os_templates WHERE server_id=$1 AND visible ORDER BY sort, name",
        )
        .bind(sid)
        .fetch_all(&state.db)
        .await?),
        _ => Ok(vec![]),
    }
}

/// Sérialise en JSON utilisable dans une balise <script type="application/json">.
fn script_json(v: &Value) -> String {
    // `<`, `>` et `&` encodés en \uXXXX : ni `</script>` ni `<!--` ne peuvent sortir de la balise.
    serde_json::to_string(v)
        .unwrap_or_else(|_| "{}".into())
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
}

async fn product_page(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(slug): Path<String>,
    Query(q): Query<EditQuery>,
) -> AppResult<Response> {
    let p = load_product(&state, &slug).await?;
    let prices = product_prices(&state, p.id).await?;
    let options = product_options(&state, p.id).await?;
    let templates = product_templates(&state, &p).await?;
    let category = match p.category_id {
        Some(id) => sqlx::query_as::<_, Category>("SELECT * FROM categories WHERE id=$1").bind(id).fetch_optional(&state.db).await?,
        None => None,
    };

    // Édition d'une ligne existante du panier
    let cart = Cart::load(&ctx);
    let editing = q.edit.and_then(|i| cart.items.get(i).filter(|it| it.product_id == p.id).map(|it| (i, it.clone())));

    let monthly = prices.iter().find(|x| x.cycle == "monthly").map(|x| x.price);
    let price_rows: Vec<Value> = prices
        .iter()
        .map(|x| {
            let m = cycle_months(&x.cycle);
            let saving = match (monthly, m) {
                (Some(mp), m) if m > 1 && mp > Decimal::ZERO => {
                    let full = mp * Decimal::from(m);
                    if full > x.price { ((full - x.price) / full * Decimal::from(100)).round_dp(0) } else { Decimal::ZERO }
                }
                _ => Decimal::ZERO,
            };
            json!({ "cycle": x.cycle, "label": cycle_label(&x.cycle), "price": x.price,
                    "per_month": per_month(x), "months": m, "saving": saving.normalize(),
                    "has_saving": saving > Decimal::ZERO })
        })
        .collect();
    let selected_cycle = editing
        .as_ref()
        .map(|(_, it)| it.cycle.clone())
        .filter(|c| prices.iter().any(|x| &x.cycle == c))
        .or_else(|| prices.first().map(|x| x.cycle.clone()))
        .unwrap_or_default();
    let opt_rows: Vec<Value> = options
        .iter()
        .map(|o| {
            let current = editing
                .as_ref()
                .and_then(|(_, it)| it.options.get(&o.key).cloned())
                .unwrap_or_else(|| match o.kind.as_str() {
                    "number" => o.min_value.map(|m| m.to_string()).unwrap_or_default(),
                    "select" if o.required => option_choices(o).first().and_then(|c| c["value"].as_str().map(String::from)).unwrap_or_default(),
                    _ => String::new(),
                });
            json!({ "id": o.id, "name": o.name, "key": o.key, "kind": o.kind, "choices": option_choices(o),
                    "unit_price": o.unit_price, "has_price": o.unit_price > Decimal::ZERO,
                    "min_value": o.min_value, "max_value": o.max_value, "required": o.required, "current": current })
        })
        .collect();
    let selected_template = editing
        .as_ref()
        .and_then(|(_, it)| it.template_id)
        .filter(|id| templates.iter().any(|t| t.id == *id))
        .or_else(|| templates.first().map(|t| t.id));
    let data = json!({
        "prices": prices.iter().map(|x| (x.cycle.clone(), json!({"price": x.price, "months": cycle_months(&x.cycle), "label": cycle_label(&x.cycle)}))).collect::<serde_json::Map<_, _>>(),
        "setup_fee": p.setup_fee,
        "options": opt_rows,
    });

    let mut c = tera::Context::new();
    c.insert("product", &p);
    c.insert("features", &features_list(&p.features));
    c.insert("category", &category);
    c.insert("prices", &price_rows);
    c.insert("options", &opt_rows);
    c.insert("templates", &templates);
    c.insert("selected_cycle", &selected_cycle);
    c.insert("selected_template", &selected_template);
    c.insert("has_setup", &(p.setup_fee > Decimal::ZERO));
    c.insert("out_of_stock", &p.stock.map(|s| s <= 0).unwrap_or(false));
    c.insert("edit_index", &editing.as_ref().map(|(i, _)| *i));
    c.insert("edit_item", &editing.as_ref().map(|(_, it)| it.clone()));
    c.insert("product_json", &script_json(&data));
    theme::render(&state, &ctx, "site/product.html", c).await
}

// ---------------------------------------------------------------------------
// Panier
// ---------------------------------------------------------------------------

fn form_map(fields: Vec<(String, String)>) -> HashMap<String, String> {
    fields.into_iter().collect()
}

/// Valide un nom d'hôte (RFC 1123), renvoie la version normalisée en minuscules.
fn valid_hostname(h: &str) -> Option<String> {
    let h = h.trim().trim_end_matches('.').to_ascii_lowercase();
    if h.is_empty() || h.len() > 253 {
        return None;
    }
    let ok = h.split('.').all(|l| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    });
    ok.then_some(h)
}

/// Valide une ligne de panier contre le catalogue. Renvoie la ligne normalisée ou un message d'erreur.
async fn build_item(state: &AppState, p: &Product, f: &HashMap<String, String>) -> AppResult<Result<CartItem, String>> {
    if p.stock.map(|s| s <= 0).unwrap_or(false) {
        return Ok(Err("Ce produit est en rupture de stock.".into()));
    }
    // Cycle
    let prices = product_prices(state, p.id).await?;
    if prices.is_empty() {
        return Ok(Err("Ce produit n'est pas encore disponible à la commande.".into()));
    }
    let cycle = f.get("cycle").map(|s| s.trim().to_string()).unwrap_or_default();
    if !prices.iter().any(|x| x.cycle == cycle) {
        return Ok(Err("Veuillez choisir un cycle de facturation valide.".into()));
    }
    // Template d'OS / egg
    let templates = product_templates(state, p).await?;
    let template_id = if templates.is_empty() {
        None
    } else {
        let raw = f.get("template_id").map(|s| s.trim()).unwrap_or("");
        match raw.parse::<i64>().ok().filter(|id| templates.iter().any(|t| t.id == *id)) {
            Some(id) => Some(id),
            None => return Ok(Err("Veuillez choisir un système / modèle valide.".into())),
        }
    };
    // Nom d'hôte
    let raw_host = f.get("hostname").map(|s| s.trim()).unwrap_or("");
    let hostname = if raw_host.is_empty() {
        String::new()
    } else {
        match valid_hostname(raw_host) {
            Some(h) => h,
            None => return Ok(Err("Nom d'hôte invalide (lettres, chiffres, tirets et points uniquement).".into())),
        }
    };
    // Options configurables
    let mut options = BTreeMap::new();
    for o in product_options(state, p.id).await? {
        let raw = f.get(&format!("opt_{}", o.key)).map(|s| s.trim().to_string()).unwrap_or_default();
        match o.kind.as_str() {
            "checkbox" => {
                let on = matches!(raw.as_str(), "1" | "on" | "true" | "yes");
                if o.required && !on {
                    return Ok(Err(format!("L'option « {} » doit être cochée.", o.name)));
                }
                if on {
                    options.insert(o.key.clone(), "1".to_string());
                }
            }
            "number" => {
                if raw.is_empty() {
                    if o.required {
                        return Ok(Err(format!("L'option « {} » est obligatoire.", o.name)));
                    }
                    continue;
                }
                let Ok(n) = raw.parse::<i64>() else {
                    return Ok(Err(format!("L'option « {} » doit être un nombre entier.", o.name)));
                };
                if o.min_value.map(|m| n < m as i64).unwrap_or(n < 0) || o.max_value.map(|m| n > m as i64).unwrap_or(false) {
                    let range = match (o.min_value, o.max_value) {
                        (Some(a), Some(b)) => format!("entre {a} et {b}"),
                        (Some(a), None) => format!("supérieur ou égal à {a}"),
                        (None, Some(b)) => format!("entre 0 et {b}"),
                        _ => "positif".into(),
                    };
                    return Ok(Err(format!("L'option « {} » doit être {range}.", o.name)));
                }
                options.insert(o.key.clone(), n.to_string());
            }
            "text" => {
                if raw.is_empty() {
                    if o.required {
                        return Ok(Err(format!("L'option « {} » est obligatoire.", o.name)));
                    }
                    continue;
                }
                if raw.chars().count() > 200 || raw.chars().any(|c| c.is_control()) {
                    return Ok(Err(format!("L'option « {} » est invalide (200 caractères max).", o.name)));
                }
                options.insert(o.key.clone(), raw);
            }
            _ => {
                // select
                if raw.is_empty() {
                    if o.required {
                        return Ok(Err(format!("Veuillez choisir une valeur pour « {} ».", o.name)));
                    }
                    continue;
                }
                if !option_choices(&o).iter().any(|c| c["value"].as_str() == Some(raw.as_str())) {
                    return Ok(Err(format!("Valeur invalide pour « {} ».", o.name)));
                }
                options.insert(o.key.clone(), raw);
            }
        }
    }
    Ok(Ok(CartItem { product_id: p.id, cycle, template_id, hostname, options }))
}

async fn cart_add(State(state): State<AppState>, ctx: Ctx, Form(fields): Form<Vec<(String, String)>>) -> AppResult<Response> {
    let f = form_map(fields);
    let product_id: i64 = f.get("product_id").and_then(|s| s.parse().ok()).ok_or_else(|| AppError::bad("Produit invalide"))?;
    let p = sqlx::query_as::<_, Product>("SELECT * FROM products WHERE id=$1 AND visible")
        .bind(product_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)?;
    let mut cart = Cart::load(&ctx);
    let edit: Option<usize> = f
        .get("edit")
        .and_then(|s| s.parse().ok())
        .filter(|i: &usize| cart.items.get(*i).map(|it| it.product_id == p.id).unwrap_or(false));
    let back = match edit {
        Some(i) => format!("/product/{}?edit={i}", p.slug),
        None => format!("/product/{}", p.slug),
    };
    let item = match build_item(&state, &p, &f).await? {
        Ok(i) => i,
        Err(msg) => {
            ctx.flash(&state, "error", msg).await;
            return Ok(Redirect::to(&back).into_response());
        }
    };
    match edit {
        Some(i) => {
            cart.items[i] = item;
            cart.save(&state, &ctx).await?;
            ctx.flash(&state, "success", format!("« {} » a été mis à jour.", p.name)).await;
        }
        None => {
            if cart.items.len() >= MAX_CART_ITEMS {
                ctx.flash(&state, "error", format!("Votre panier est limité à {MAX_CART_ITEMS} articles.")).await;
                return Ok(Redirect::to("/cart").into_response());
            }
            cart.items.push(item);
            cart.save(&state, &ctx).await?;
            ctx.flash(&state, "success", format!("« {} » a été ajouté au panier.", p.name)).await;
        }
    }
    Ok(Redirect::to("/cart").into_response())
}

#[derive(Deserialize)]
struct IndexForm {
    index: usize,
}

async fn cart_remove(State(state): State<AppState>, ctx: Ctx, Form(f): Form<IndexForm>) -> AppResult<Response> {
    let mut cart = Cart::load(&ctx);
    if f.index < cart.items.len() {
        cart.items.remove(f.index);
        if cart.items.is_empty() {
            cart.coupon = None;
        }
        cart.save(&state, &ctx).await?;
        ctx.flash(&state, "success", "L'article a été retiré du panier.").await;
    }
    Ok(Redirect::to("/cart").into_response())
}

async fn cart_clear(State(state): State<AppState>, ctx: Ctx) -> AppResult<Response> {
    Cart::default().save(&state, &ctx).await?;
    ctx.flash(&state, "success", "Le panier a été vidé.").await;
    Ok(Redirect::to("/cart").into_response())
}

#[derive(Deserialize)]
struct CouponForm {
    #[serde(default)]
    code: String,
    #[serde(default)]
    remove: Option<String>,
}

async fn cart_coupon(State(state): State<AppState>, ctx: Ctx, Form(f): Form<CouponForm>) -> AppResult<Response> {
    let mut cart = Cart::load(&ctx);
    let code = f.code.trim().to_string();
    if f.remove.is_some() || code.is_empty() {
        cart.coupon = None;
        cart.save(&state, &ctx).await?;
        ctx.flash(&state, "info", "Le code promo a été retiré.").await;
        return Ok(Redirect::to("/cart").into_response());
    }
    if code.len() > 64 || !code.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        ctx.flash(&state, "error", "Code promo invalide.").await;
        return Ok(Redirect::to("/cart").into_response());
    }
    let exists: Option<(i64,)> = sqlx::query_as(
        "SELECT id FROM coupons WHERE upper(code)=upper($1) AND active AND (expires_at IS NULL OR expires_at > now()) \
         AND (max_uses IS NULL OR uses < max_uses)",
    )
    .bind(&code)
    .fetch_optional(&state.db)
    .await?;
    if exists.is_none() {
        ctx.flash(&state, "error", "Ce code promo n'existe pas ou n'est plus valable.").await;
        return Ok(Redirect::to("/cart").into_response());
    }
    cart.coupon = Some(code);
    cart.save(&state, &ctx).await?;
    ctx.flash(&state, "success", "Code promo appliqué.").await;
    Ok(Redirect::to("/cart").into_response())
}

/// Infos d'affichage d'une ligne de panier (nom, slug) indépendantes du devis.
async fn cart_items_info(state: &AppState, cart: &Cart) -> AppResult<Vec<Value>> {
    let ids: Vec<i64> = cart.items.iter().map(|i| i.product_id).collect();
    let rows: Vec<(i64, String, String)> = sqlx::query_as("SELECT id, name, slug FROM products WHERE id = ANY($1)")
        .bind(&ids)
        .fetch_all(&state.db)
        .await?;
    Ok(cart
        .items
        .iter()
        .enumerate()
        .map(|(i, it)| {
            let (name, slug) = rows
                .iter()
                .find(|r| r.0 == it.product_id)
                .map(|r| (r.1.clone(), r.2.clone()))
                .unwrap_or_else(|| ("Produit indisponible".into(), String::new()));
            json!({ "index": i, "product_name": name, "product_slug": slug, "cycle": it.cycle,
                    "hostname": it.hostname, "options": it.options })
        })
        .collect())
}

async fn cart_page(State(state): State<AppState>, ctx: Ctx) -> AppResult<Response> {
    let cart = Cart::load(&ctx);
    let items = cart_items_info(&state, &cart).await?;
    let mut c = tera::Context::new();
    c.insert("items", &items);
    c.insert("coupon", &cart.coupon);
    let mut quote_error: Option<String> = None;
    let mut quote_v = Value::Null;
    if !cart.items.is_empty() {
        match billing::quote_cart(&state, &cart).await {
            Ok(q) => {
                quote_v = serde_json::to_value(&q).unwrap_or(Value::Null);
                // Ajoute le slug de chaque ligne (liens « Modifier »).
                if let Some(lines) = quote_v.get_mut("lines").and_then(|l| l.as_array_mut()) {
                    for l in lines {
                        let idx = l.get("index").and_then(|i| i.as_u64()).unwrap_or(u64::MAX) as usize;
                        let slug = items.get(idx).and_then(|i| i["product_slug"].as_str()).unwrap_or("").to_string();
                        l["product_slug"] = json!(slug);
                        l["has_setup"] = json!(json_decimal(&l["setup_fee"]) > Decimal::ZERO);
                    }
                }
                quote_v["has_discount"] = json!(q.discount > Decimal::ZERO);
            }
            Err(e) => {
                tracing::warn!("quote_cart: {e:#}");
                quote_error = Some(format!("Impossible de calculer le total du panier pour le moment ({e})."));
            }
        }
    }
    c.insert("quote", &quote_v);
    c.insert("quote_error", &quote_error);
    theme::render(&state, &ctx, "site/cart.html", c).await
}

async fn checkout(State(state): State<AppState>, ctx: Ctx, Form(fields): Form<Vec<(String, String)>>) -> AppResult<Response> {
    let f = form_map(fields);
    let Some(uid) = ctx.user_id() else {
        ctx.flash(&state, "info", "Connectez-vous ou créez un compte pour finaliser votre commande.").await;
        return Ok(Redirect::to("/login?next=/cart").into_response());
    };
    let cart = Cart::load(&ctx);
    if cart.items.is_empty() {
        ctx.flash(&state, "error", "Votre panier est vide.").await;
        return Ok(Redirect::to("/cart").into_response());
    }
    if !matches!(f.get("accept_terms").map(String::as_str), Some("1" | "on")) {
        ctx.flash(&state, "error", "Vous devez accepter les conditions générales de vente.").await;
        return Ok(Redirect::to("/cart").into_response());
    }
    // Revalide chaque ligne contre le catalogue (produit masqué, stock épuisé, prix supprimé...).
    for it in &cart.items {
        let p = sqlx::query_as::<_, Product>("SELECT * FROM products WHERE id=$1 AND visible")
            .bind(it.product_id)
            .fetch_optional(&state.db)
            .await?;
        let Some(p) = p else {
            ctx.flash(&state, "error", "Un produit de votre panier n'est plus disponible. Retirez-le pour continuer.").await;
            return Ok(Redirect::to("/cart").into_response());
        };
        let mut f2: HashMap<String, String> = it.options.iter().map(|(k, v)| (format!("opt_{k}"), v.clone())).collect();
        f2.insert("cycle".into(), it.cycle.clone());
        f2.insert("hostname".into(), it.hostname.clone());
        if let Some(t) = it.template_id {
            f2.insert("template_id".into(), t.to_string());
        }
        if let Err(msg) = build_item(&state, &p, &f2).await? {
            ctx.flash(&state, "error", format!("« {} » : {msg}", p.name)).await;
            return Ok(Redirect::to("/cart").into_response());
        }
    }
    match billing::checkout(&state, uid, &cart, &ctx.ip).await {
        Ok((order_id, invoice_id)) => {
            Cart::default().save(&state, &ctx).await?;
            ctx.log(&state, "order.created", json!({ "order_id": order_id, "invoice_id": invoice_id })).await;
            ctx.flash(&state, "success", "Merci ! Votre commande a été enregistrée.").await;
            Ok(Redirect::to(&format!("/client/invoices/{invoice_id}")).into_response())
        }
        Err(e) => {
            tracing::error!("checkout: {e:#}");
            ctx.flash(&state, "error", format!("La commande n'a pas pu être finalisée : {e}")).await;
            Ok(Redirect::to("/cart").into_response())
        }
    }
}

// ---------------------------------------------------------------------------
// Pages CMS et annonces
// ---------------------------------------------------------------------------

async fn cms_page(State(state): State<AppState>, ctx: Ctx, Path(slug): Path<String>) -> AppResult<Response> {
    let page = sqlx::query_as::<_, Page>("SELECT * FROM pages WHERE slug=$1")
        .bind(&slug)
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)?;
    let is_admin = ctx.user.as_ref().map(|u| u.is_admin()).unwrap_or(false);
    if !page.published && !is_admin {
        return Err(AppError::NotFound);
    }
    let mut c = tera::Context::new();
    c.insert("page", &page);
    theme::render(&state, &ctx, "site/page.html", c).await
}

#[derive(Deserialize)]
struct PageQuery {
    page: Option<i64>,
}

async fn announcements(State(state): State<AppState>, ctx: Ctx, Query(q): Query<PageQuery>) -> AppResult<Response> {
    const PER: i64 = 10;
    let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM announcements WHERE published").fetch_one(&state.db).await?;
    let pages = ((total + PER - 1) / PER).max(1);
    let page = q.page.unwrap_or(1).clamp(1, pages);
    let rows = sqlx::query_as::<_, Announcement>(
        "SELECT id, title, body, published, created_at FROM announcements WHERE published ORDER BY created_at DESC LIMIT $1 OFFSET $2",
    )
    .bind(PER)
    .bind((page - 1) * PER)
    .fetch_all(&state.db)
    .await?;
    let mut c = tera::Context::new();
    c.insert("announcements", &rows.iter().map(announcement_value).collect::<Vec<_>>());
    c.insert("page", &page);
    c.insert("pages", &pages);
    theme::render(&state, &ctx, "site/announcements.html", c).await
}

async fn announcement(State(state): State<AppState>, ctx: Ctx, Path(id): Path<i64>) -> AppResult<Response> {
    let a = sqlx::query_as::<_, Announcement>(
        "SELECT id, title, body, published, created_at FROM announcements WHERE id=$1 AND published",
    )
    .bind(id)
    .fetch_optional(&state.db)
    .await?
    .ok_or(AppError::NotFound)?;
    let others = sqlx::query_as::<_, Announcement>(
        "SELECT id, title, body, published, created_at FROM announcements WHERE published AND id<>$1 ORDER BY created_at DESC LIMIT 5",
    )
    .bind(id)
    .fetch_all(&state.db)
    .await?;
    let mut c = tera::Context::new();
    c.insert("announcement", &announcement_value(&a));
    c.insert("others", &others.iter().map(announcement_value).collect::<Vec<_>>());
    theme::render(&state, &ctx, "site/announcement.html", c).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_json_cannot_break_out() {
        let out = script_json(&json!({"name": "</script><script>alert(1)</script><!--", "a": "x&y"}));
        assert!(!out.contains('<') && !out.contains('>') && !out.contains('&'));
        let back: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(back["name"], "</script><script>alert(1)</script><!--");
        assert_eq!(back["a"], "x&y");
    }

    #[test]
    fn hostnames() {
        assert_eq!(valid_hostname("Srv1.Example.com.").as_deref(), Some("srv1.example.com"));
        assert!(valid_hostname("<x>").is_none());
        assert!(valid_hostname("-a.com").is_none());
        assert!(valid_hostname("a..com").is_none());
        assert_eq!(valid_hostname("monserveur").as_deref(), Some("monserveur"));
        assert!(valid_hostname(&"a".repeat(64)).is_none());
        assert!(valid_hostname(&format!("{}.com", ["abc"; 70].join("."))).is_none());
        assert!(valid_hostname("srv_1.example.com").is_none());
    }

    #[test]
    fn announcement_plain_text_is_escaped() {
        assert_eq!(announcement_html("a & b\nc"), "<p>a &amp; b<br>c</p>");
    }
}

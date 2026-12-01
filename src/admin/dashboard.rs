//! Admin — tableau de bord, et utilitaires partagés par les pages d'administration
//! (formulaires à clés répétées, pagination, sérialisation JSON des lignes SQL, slug). (agent admin)
use std::collections::HashMap;

use axum::extract::State;
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use rust_decimal::Decimal;
use serde_json::{json, Value};
use sqlx::{PgPool, Postgres, QueryBuilder};

use crate::auth::AdminUser;
use crate::error::{AppError, AppResult};
use crate::state::AppState;
use crate::theme;

pub fn router() -> Router<AppState> {
    Router::new().route("/", get(index))
}

// =====================================================================
// Utilitaires partagés (utilisés par users.rs, servers.rs, catalog.rs…)
// =====================================================================

/// Nombre de lignes par page dans les listes de l'administration.
pub const PER_PAGE: i64 = 25;

/// Formulaire urlencoded générique : conserve l'ordre et les clés répétées.
/// S'utilise avec `Form(f): Form<Vec<(String, String)>>` puis `Fm(f)`.
pub struct Fm(pub Vec<(String, String)>);

impl Fm {
    pub fn get(&self, k: &str) -> Option<&str> {
        self.0.iter().find(|(kk, _)| kk == k).map(|(_, v)| v.as_str())
    }
    /// Valeur nettoyée (trim), chaîne vide si absente.
    pub fn s(&self, k: &str) -> String {
        self.get(k).unwrap_or("").trim().to_string()
    }
    /// Valeur brute (sans trim, retours à la ligne normalisés) — pour les zones de texte.
    pub fn raw(&self, k: &str) -> String {
        self.get(k).unwrap_or("").replace("\r\n", "\n")
    }
    /// Toutes les valeurs d'une clé répétée, dans l'ordre.
    pub fn all(&self, k: &str) -> Vec<String> {
        self.0.iter().filter(|(kk, _)| kk == k).map(|(_, v)| v.trim().to_string()).collect()
    }
    /// Case à cocher.
    pub fn b(&self, k: &str) -> bool {
        matches!(self.get(k), Some("1" | "on" | "true" | "yes"))
    }
    pub fn i64o(&self, k: &str) -> Option<i64> {
        self.s(k).parse().ok()
    }
    pub fn i32o(&self, k: &str) -> Option<i32> {
        self.s(k).parse().ok()
    }
    pub fn i32_or(&self, k: &str, d: i32) -> i32 {
        self.i32o(k).unwrap_or(d)
    }
    pub fn dec(&self, k: &str) -> Option<Decimal> {
        parse_dec(&self.s(k))
    }
}

/// "12,5" / "12.50" / " 1 200,00 " -> Decimal arrondi à 2 décimales.
pub fn parse_dec(s: &str) -> Option<Decimal> {
    let s: String = s.trim().replace(',', ".").chars().filter(|c| !c.is_whitespace()).collect();
    if s.is_empty() {
        return None;
    }
    s.parse::<Decimal>().ok().map(|d| d.round_dp(2))
}

/// Enveloppe une requête pour récupérer toutes ses lignes sous forme d'un tableau JSON.
pub fn jw(sql: &str) -> String {
    format!("SELECT COALESCE(jsonb_agg(t), '[]'::jsonb) FROM ({sql}) t")
}

/// Enveloppe une requête pour récupérer une seule ligne sous forme d'objet JSON.
pub fn jw1(sql: &str) -> String {
    format!("SELECT to_jsonb(t) FROM ({sql}) t")
}

/// Début d'un QueryBuilder dont le résultat sera un tableau JSON (terminer avec `json_fetch`).
pub fn json_qb<'a>() -> QueryBuilder<'a, Postgres> {
    QueryBuilder::new("SELECT COALESCE(jsonb_agg(t), '[]'::jsonb) FROM (")
}

pub async fn json_fetch(mut qb: QueryBuilder<'_, Postgres>, db: &PgPool) -> AppResult<Value> {
    qb.push(") t");
    Ok(qb.build_query_scalar::<Value>().fetch_one(db).await?)
}

/// Exécute `jw(sql)` sans paramètre.
pub async fn rows(db: &PgPool, sql: &str) -> AppResult<Value> {
    Ok(sqlx::query_scalar::<_, Value>(&jw(sql)).fetch_one(db).await?)
}

/// Exécute `jw(sql)` avec un seul paramètre i64 ($1).
pub async fn rows_by(db: &PgPool, sql: &str, id: i64) -> AppResult<Value> {
    Ok(sqlx::query_scalar::<_, Value>(&jw(sql)).bind(id).fetch_one(db).await?)
}

/// Exécute `jw1(sql)` avec un seul paramètre i64 ($1) ; 404 si aucune ligne.
pub async fn row_by(db: &PgPool, sql: &str, id: i64) -> AppResult<Value> {
    sqlx::query_scalar::<_, Value>(&jw1(sql)).bind(id).fetch_optional(db).await?.ok_or(AppError::NotFound)
}

/// Numéro de page demandé (`?page=`), à partir de 1.
pub fn page_of(q: &HashMap<String, String>) -> i64 {
    q.get("page").and_then(|p| p.parse::<i64>().ok()).filter(|p| *p >= 1).unwrap_or(1)
}

/// Données de pagination pour `admin/partials/pagination.html`.
/// Conserve les autres paramètres de la requête (filtres) dans les liens.
pub fn pager(base: &str, q: &HashMap<String, String>, page: i64, total: i64) -> Value {
    let pages = ((total + PER_PAGE - 1) / PER_PAGE).max(1);
    let mut params: Vec<(&String, &String)> =
        q.iter().filter(|(k, v)| k.as_str() != "page" && !v.trim().is_empty()).collect();
    params.sort();
    let qs = serde_urlencoded::to_string(&params).unwrap_or_default();
    let url = |p: i64| {
        if qs.is_empty() { format!("{base}?page={p}") } else { format!("{base}?{qs}&page={p}") }
    };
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
        "prev": if page > 1 { Some(url(page - 1)) } else { None },
        "next": if page < pages { Some(url(page + 1)) } else { None },
        "links": links,
    })
}

/// "Serveur VPS Été 2 Go" -> "serveur-vps-ete-2-go"
pub fn slugify(s: &str) -> String {
    let mut out = String::new();
    for c in s.to_lowercase().chars() {
        let c = match c {
            'à' | 'á' | 'â' | 'ä' | 'ã' | 'å' => 'a',
            'ç' => 'c',
            'è' | 'é' | 'ê' | 'ë' => 'e',
            'ì' | 'í' | 'î' | 'ï' => 'i',
            'ñ' => 'n',
            'ò' | 'ó' | 'ô' | 'ö' | 'õ' => 'o',
            'ù' | 'ú' | 'û' | 'ü' => 'u',
            'ý' | 'ÿ' => 'y',
            'œ' => {
                out.push_str("oe");
                continue;
            }
            'æ' => {
                out.push_str("ae");
                continue;
            }
            c => c,
        };
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let s = out.trim_matches('-').to_string();
    if s.is_empty() { "element".into() } else { s.chars().take(80).collect() }
}

/// Format monétaire français pour les libellés générés côté serveur.
pub fn fmt_money(d: Decimal, sym: &str) -> String {
    format!("{:.2} {sym}", d.round_dp(2)).replace('.', ",")
}

// =====================================================================
// Tableau de bord
// =====================================================================

const MONTHS_FR: [&str; 12] =
    ["janv.", "févr.", "mars", "avr.", "mai", "juin", "juil.", "août", "sept.", "oct.", "nov.", "déc."];

/// Arrondit un maximum de graphique à une valeur « ronde » (1, 2, 2.5, 5 × 10^n).
fn nice_max(v: f64) -> f64 {
    if v <= 0.0 {
        return 100.0;
    }
    let exp = v.log10().floor();
    let base = 10f64.powf(exp);
    let f = v / base;
    let nf = if f <= 1.0 { 1.0 } else if f <= 2.0 { 2.0 } else if f <= 2.5 { 2.5 } else if f <= 5.0 { 5.0 } else { 10.0 };
    nf * base
}

async fn index(State(state): State<AppState>, AdminUser(_admin, ctx): AdminUser) -> AppResult<Response> {
    let db = &state.db;
    let sym = crate::settings::general_str(db, "currency_symbol", "€").await;

    let (rev_month, rev_prev): (Decimal, Decimal) = sqlx::query_as(
        "SELECT COALESCE(SUM(amount) FILTER (WHERE created_at >= date_trunc('month', now())), 0), \
                COALESCE(SUM(amount) FILTER (WHERE created_at >= date_trunc('month', now()) - interval '1 month' \
                                               AND created_at < date_trunc('month', now())), 0) \
         FROM transactions WHERE status = 'completed' AND gateway <> 'credit'",
    )
    .fetch_one(db)
    .await?;

    let mrr: Decimal = sqlx::query_scalar(
        "SELECT COALESCE(SUM(price / CASE billing_cycle WHEN 'monthly' THEN 1 WHEN 'quarterly' THEN 3 \
           WHEN 'semiannually' THEN 6 WHEN 'annually' THEN 12 WHEN 'biennially' THEN 24 END), 0)::numeric(12,2) \
         FROM services WHERE status = 'active' AND billing_cycle <> 'onetime'",
    )
    .fetch_one(db)
    .await?;

    let (active, pending_orders, unpaid_count, unpaid_total, open_tickets, failed, clients): (
        i64, i64, i64, Decimal, i64, i64, i64,
    ) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM services WHERE status = 'active'), \
                (SELECT COUNT(*) FROM orders WHERE status = 'pending'), \
                (SELECT COUNT(*) FROM invoices WHERE status = 'unpaid'), \
                (SELECT COALESCE(SUM(total), 0) FROM invoices WHERE status = 'unpaid'), \
                (SELECT COUNT(*) FROM tickets WHERE status IN ('open', 'customer_reply')), \
                (SELECT COUNT(*) FROM services WHERE status = 'failed'), \
                (SELECT COUNT(*) FROM users WHERE role = 'client')",
    )
    .fetch_one(db)
    .await?;

    // CA des 12 derniers mois (mois courant inclus).
    let months: Vec<(String, Decimal)> = sqlx::query_as(
        "SELECT to_char(m, 'YYYY-MM'), COALESCE(SUM(t.amount), 0) \
         FROM generate_series(date_trunc('month', now()) - interval '11 months', date_trunc('month', now()), interval '1 month') m \
         LEFT JOIN transactions t ON t.status = 'completed' AND t.gateway <> 'credit' \
              AND t.created_at >= m AND t.created_at < m + interval '1 month' \
         GROUP BY m ORDER BY m",
    )
    .fetch_all(db)
    .await?;
    let chart = build_chart(&months, &sym);

    let evolution = if rev_prev > Decimal::ZERO {
        let pct = ((rev_month - rev_prev) / rev_prev * Decimal::from(100)).round_dp(1);
        Some(pct.to_string().replace('.', ","))
    } else {
        None
    };

    let latest_orders = rows(
        db,
        "SELECT o.id, o.status, o.total, o.created_at, u.id AS user_id, u.email, \
                COALESCE(NULLIF(TRIM(u.first_name || ' ' || u.last_name), ''), u.email) AS name, \
                (SELECT COUNT(*) FROM services s WHERE s.order_id = o.id) AS services \
         FROM orders o JOIN users u ON u.id = o.user_id ORDER BY o.id DESC LIMIT 8",
    )
    .await?;
    let latest_users = rows(
        db,
        "SELECT id, email, COALESCE(NULLIF(TRIM(first_name || ' ' || last_name), ''), email) AS name, company, role, created_at \
         FROM users ORDER BY id DESC LIMIT 8",
    )
    .await?;
    let failed_services = rows(
        db,
        "SELECT s.id, COALESCE(NULLIF(s.label, ''), p.name, 'Service #' || s.id) AS label, s.hostname, s.last_error, s.updated_at, p.name AS product \
         FROM services s LEFT JOIN products p ON p.id = s.product_id \
         WHERE s.status = 'failed' ORDER BY s.updated_at DESC LIMIT 5",
    )
    .await?;

    let mut c = tera::Context::new();
    c.insert(
        "stats",
        &json!({
            "rev_month": rev_month, "rev_prev": rev_prev, "evolution": evolution, "mrr": mrr,
            "active": active, "pending_orders": pending_orders, "unpaid_count": unpaid_count,
            "unpaid_total": unpaid_total, "open_tickets": open_tickets, "failed": failed, "clients": clients,
        }),
    );
    c.insert("chart", &chart);
    c.insert("latest_orders", &latest_orders);
    c.insert("latest_users", &latest_users);
    c.insert("failed_services", &failed_services);
    theme::render(&state, &ctx, "admin/dashboard.html", c).await
}

/// Prépare les coordonnées du graphique SVG en barres (rendu entièrement côté serveur).
fn build_chart(months: &[(String, Decimal)], sym: &str) -> Value {
    const W: f64 = 760.0;
    const H: f64 = 260.0;
    const LEFT: f64 = 64.0;
    const RIGHT: f64 = 12.0;
    const TOP: f64 = 14.0;
    const BOTTOM: f64 = 30.0;
    let plot_w = W - LEFT - RIGHT;
    let plot_h = H - TOP - BOTTOM;
    let values: Vec<f64> = months.iter().map(|(_, v)| v.to_string().parse::<f64>().unwrap_or(0.0)).collect();
    let max = nice_max(values.iter().cloned().fold(0.0, f64::max));
    let n = months.len().max(1) as f64;
    let slot = plot_w / n;
    let bw = (slot * 0.62).max(4.0);

    let bars: Vec<Value> = months
        .iter()
        .zip(values.iter())
        .enumerate()
        .map(|(i, ((ym, d), v))| {
            let h = if max > 0.0 { (v / max * plot_h).max(if *v > 0.0 { 2.0 } else { 0.0 }) } else { 0.0 };
            let x = LEFT + slot * i as f64 + (slot - bw) / 2.0;
            let (y_str, m_str) = ym.split_once('-').unwrap_or(("", "01"));
            let mi: usize = m_str.parse::<usize>().unwrap_or(1).clamp(1, 12) - 1;
            json!({
                "x": format!("{x:.1}"), "y": format!("{:.1}", TOP + plot_h - h), "w": format!("{bw:.1}"), "h": format!("{h:.1}"),
                "cx": format!("{:.1}", x + bw / 2.0),
                "label": MONTHS_FR[mi],
                "title": format!("{} {} : {}", MONTHS_FR[mi], y_str, fmt_money(*d, sym)),
                "current": i + 1 == months.len(),
            })
        })
        .collect();
    let grid: Vec<Value> = (0..=4)
        .map(|k| {
            let frac = k as f64 / 4.0;
            let val = max * frac;
            let label = if val >= 1000.0 {
                format!("{} k", format!("{:.1}", val / 1000.0).trim_end_matches(".0").replace('.', ","))
            } else {
                format!("{val:.0}")
            };
            json!({"y": format!("{:.1}", TOP + plot_h - plot_h * frac), "label": label})
        })
        .collect();
    let total: Decimal = months.iter().map(|(_, d)| *d).sum();
    json!({
        "w": W, "h": H, "left": LEFT, "right": W - RIGHT, "base_y": format!("{:.1}", TOP + plot_h),
        "label_y": format!("{:.1}", H - 9.0), "bars": bars, "grid": grid, "total": total,
    })
}

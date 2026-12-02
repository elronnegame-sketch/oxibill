//! Moteur de thème :
//! - charge `templates/**/*.html`, puis superpose `themes/<theme.name>/templates/**/*.html`
//!   (un fichier de même chemin relatif remplace celui par défaut) ;
//! - sert `/theme.css` (variables CSS générées depuis le réglage `theme` + CSS personnalisé) ;
//! - `render()` injecte le contexte commun dans chaque page.
use std::collections::HashMap;
use std::path::Path;

use axum::extract::State;
use axum::http::header;
use axum::response::{Html, IntoResponse, Response};
use rust_decimal::Decimal;
use serde_json::{json, Value};
use tera::Tera;

use crate::auth::Ctx;
use crate::error::AppResult;
use crate::settings;
use crate::state::AppState;

fn load_dir(tera: &mut Tera, root: &Path) -> anyhow::Result<()> {
    if !root.exists() {
        return Ok(());
    }
    let mut files = vec![];
    for e in walkdir::WalkDir::new(root).into_iter().filter_map(|e| e.ok()) {
        if e.file_type().is_file() && e.path().extension().map(|x| x == "html").unwrap_or(false) {
            let rel = e.path().strip_prefix(root)?.to_string_lossy().replace('\\', "/");
            files.push((e.path().to_path_buf(), Some(rel)));
        }
    }
    tera.add_template_files(files)?;
    Ok(())
}

/// Construit le moteur Tera pour le thème `theme_name`.
pub fn build_tera(templates_dir: &str, themes_dir: &str, theme_name: &str) -> anyhow::Result<Tera> {
    let mut tera = Tera::default();
    tera.autoescape_on(vec![".html"]);
    load_dir(&mut tera, Path::new(templates_dir))?;
    if !theme_name.is_empty() && theme_name != "default" {
        load_dir(&mut tera, &Path::new(themes_dir).join(theme_name).join("templates"))?;
    }
    // Overrides créés depuis l'éditeur de templates de l'admin (toujours prioritaires).
    load_dir(&mut tera, &Path::new(themes_dir).join("_overrides"))?;
    register_filters(&mut tera);
    tera.build_inheritance_chains()?;
    Ok(tera)
}

/// Recharge les templates (après changement de thème ou édition d'un override).
pub async fn reload(state: &AppState) -> anyhow::Result<()> {
    let theme = settings::get(&state.db, "theme").await;
    let name = theme.get("name").and_then(|v| v.as_str()).unwrap_or("default");
    let tera = build_tera(&state.cfg.templates_dir, &state.cfg.themes_dir, name)?;
    *state.tera.write().await = tera;
    Ok(())
}

fn as_decimal(v: &Value) -> Decimal {
    match v {
        Value::String(s) => s.parse().unwrap_or_default(),
        Value::Number(n) => n.to_string().parse().unwrap_or_default(),
        _ => Decimal::ZERO,
    }
}

fn register_filters(tera: &mut Tera) {
    // {{ amount | money }} ou {{ amount | money(symbol="$") }} -> "12,50 €"
    tera.register_filter("money", |v: &Value, args: &HashMap<String, Value>| {
        let d = as_decimal(v).round_dp(2);
        let sym = args.get("symbol").and_then(|s| s.as_str()).unwrap_or("€");
        let s = format!("{:.2}", d).replace('.', ",");
        Ok(Value::String(format!("{s} {sym}")))
    });
    tera.register_filter("cycle_label", |v: &Value, _: &HashMap<String, Value>| {
        Ok(Value::String(crate::models::cycle_label(v.as_str().unwrap_or("")).to_string()))
    });
    // {{ status | status_class }} -> success | warning | danger | info | muted
    tera.register_filter("status_class", |v: &Value, _: &HashMap<String, Value>| {
        let c = match v.as_str().unwrap_or("") {
            "active" | "paid" | "completed" | "running" | "online" | "free" | "answered" => "success",
            "pending" | "provisioning" | "unpaid" | "customer_reply" | "open" | "reserved" | "draft" => "warning",
            "suspended" | "failed" | "fraud" | "cancelled" | "terminated" | "stopped" | "offline" | "refunded" => "danger",
            "assigned" | "installing" => "info",
            _ => "muted",
        };
        Ok(Value::String(c.into()))
    });
    // {{ status | status_label }} -> libellé français
    tera.register_filter("status_label", |v: &Value, _: &HashMap<String, Value>| {
        let s = v.as_str().unwrap_or("");
        let l = match s {
            "active" => "Actif", "pending" => "En attente", "provisioning" => "Installation",
            "suspended" => "Suspendu", "terminated" => "Résilié", "cancelled" => "Annulé",
            "failed" => "Échec", "paid" => "Payée", "unpaid" => "Impayée", "refunded" => "Remboursée",
            "draft" => "Brouillon", "open" => "Ouvert", "answered" => "Répondu",
            "customer_reply" => "Réponse client", "closed" => "Fermé", "running" => "En ligne",
            "stopped" => "Arrêté", "completed" => "Terminé", "free" => "Libre",
            "assigned" => "Attribuée", "reserved" => "Réservée", "fraud" => "Fraude",
            other => other,
        };
        Ok(Value::String(l.into()))
    });
    // {{ date | date_fr }} accepte "2026-01-31" ou un timestamp RFC3339 -> "31/01/2026"
    tera.register_filter("date_fr", |v: &Value, args: &HashMap<String, Value>| {
        let s = v.as_str().unwrap_or("");
        let with_time = args.get("time").and_then(|b| b.as_bool()).unwrap_or(false);
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
            let dt = dt.with_timezone(&chrono::Local);
            return Ok(Value::String(if with_time { dt.format("%d/%m/%Y %H:%M").to_string() } else { dt.format("%d/%m/%Y").to_string() }));
        }
        if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
            return Ok(Value::String(d.format("%d/%m/%Y").to_string()));
        }
        Ok(Value::String(s.to_string()))
    });
    // {{ bytes | filesize }} -> "1,5 Go"
    tera.register_filter("filesize", |v: &Value, _: &HashMap<String, Value>| {
        let b = v.as_f64().unwrap_or(0.0);
        let units = ["o", "Ko", "Mo", "Go", "To"];
        let mut x = b;
        let mut i = 0;
        while x >= 1024.0 && i < units.len() - 1 {
            x /= 1024.0;
            i += 1;
        }
        Ok(Value::String(format!("{:.1} {}", x, units[i]).replace('.', ",")))
    });
}

/// Rend un template avec le contexte commun :
/// `theme`, `site` (réglages généraux), `user`, `is_admin`, `csrf`, `flash`, `nav_pages`, `path`, `year`.
pub async fn render(state: &AppState, ctx: &Ctx, template: &str, mut c: tera::Context) -> AppResult<Response> {
    let theme = settings::get(&state.db, "theme").await;
    let general = settings::get(&state.db, "general").await;
    let nav_pages: Vec<(String, String)> =
        sqlx::query_as("SELECT slug, title FROM pages WHERE published AND show_in_nav ORDER BY sort, id")
            .fetch_all(&state.db)
            .await
            .unwrap_or_default();
    let flash = ctx.take_flash(state).await;
    c.insert("theme", &theme);
    c.insert("site", &general);
    c.insert("currency", general.get("currency_symbol").and_then(|v| v.as_str()).unwrap_or("€"));
    c.insert("user", &ctx.user);
    c.insert("is_admin", &ctx.user.as_ref().map(|u| u.is_admin()).unwrap_or(false));
    c.insert("csrf", &ctx.csrf);
    c.insert("flash", &flash);
    c.insert(
        "nav_pages",
        &nav_pages.iter().map(|(s, t)| json!({"slug": s, "title": t})).collect::<Vec<_>>(),
    );
    c.insert("path", &ctx.path);
    c.insert("year", &chrono::Utc::now().format("%Y").to_string());
    c.insert("version", asset_version(&state.cfg.static_dir));
    // Usurpation en cours (« se connecter en tant que ») : bandeau de retour à l'administration.
    let impersonating = ctx.user.is_some() && ctx.get_data("impersonator").and_then(|v| v.as_i64()).is_some();
    c.insert("impersonating", &impersonating);
    let cart_count = ctx.get_data("cart").and_then(|c| c.get("items")).and_then(|i| i.as_array()).map(|a| a.len()).unwrap_or(0);
    c.insert("cart_count", &cart_count);
    let html = state.tera.read().await.render(template, &c)?;
    Ok(Html(html).into_response())
}

/// GET /theme.css — variables CSS du thème + CSS personnalisé.
pub async fn theme_css(State(state): State<AppState>) -> Response {
    let t = settings::get(&state.db, "theme").await;
    let g = |k: &str, d: &str| t.get(k).and_then(|v| v.as_str()).filter(|s| !s.is_empty()).unwrap_or(d).to_string();
    let css = format!(
        ":root{{--primary:{p};--primary-contrast:{pc};--accent:{a};--success:{su};--warning:{wa};--danger:{da};--radius:{r};--font:'{f}',system-ui,-apple-system,Segoe UI,Roboto,sans-serif;}}\n\
         :root,[data-theme=dark]{{--bg:{bg};--surface:{s1};--surface-2:{s2};--border:{bo};--text:{tx};--muted:{mu};}}\n\
         [data-theme=light]{{--bg:{lbg};--surface:{ls1};--surface-2:{ls2};--border:{lbo};--text:{ltx};--muted:{lmu};}}\n{custom}",
        p = g("primary", "#6366f1"), pc = g("primary_contrast", "#fff"), a = g("accent", "#22d3ee"),
        su = g("success", "#22c55e"), wa = g("warning", "#f59e0b"), da = g("danger", "#ef4444"),
        r = g("radius", "12px"), f = g("font", "Inter"),
        bg = g("bg", "#0b0d12"), s1 = g("surface", "#131722"), s2 = g("surface2", "#1a1f2e"),
        bo = g("border", "#262c3d"), tx = g("text", "#e5e7eb"), mu = g("muted", "#9ca3af"),
        lbg = g("light_bg", "#f6f7fb"), ls1 = g("light_surface", "#fff"), ls2 = g("light_surface2", "#f1f3f9"),
        lbo = g("light_border", "#e2e5ee"), ltx = g("light_text", "#111827"), lmu = g("light_muted", "#6b7280"),
        custom = g("custom_css", ""),
    );
    ([(header::CONTENT_TYPE, "text/css; charset=utf-8"), (header::CACHE_CONTROL, "no-cache")], css).into_response()
}

// ---------------------------------------------------------------------------
// Valeurs par défaut, préréglages et thèmes installés (utilisés par l'admin).
// ---------------------------------------------------------------------------

/// Réglage `theme` par défaut (identique à la migration initiale).
pub fn default_theme() -> Value {
    json!({
        "name": "default", "mode": "dark", "allow_toggle": true,
        "primary": "#6366f1", "primary_contrast": "#ffffff", "accent": "#22d3ee",
        "bg": "#0b0d12", "surface": "#131722", "surface2": "#1a1f2e", "border": "#262c3d", "text": "#e5e7eb", "muted": "#9ca3af",
        "success": "#22c55e", "warning": "#f59e0b", "danger": "#ef4444",
        "light_bg": "#f6f7fb", "light_surface": "#ffffff", "light_surface2": "#f1f3f9", "light_border": "#e2e5ee",
        "light_text": "#111827", "light_muted": "#6b7280",
        "radius": "12px", "font": "Inter",
        "font_url": "https://fonts.googleapis.com/css2?family=Inter:wght@400;500;600;700&display=swap",
        "logo_url": "", "favicon_url": "",
        "hero_title": "Hébergement haute performance",
        "hero_subtitle": "VPS, serveurs de jeux et plus, déployés en quelques secondes.",
        "hero_image": "", "footer_text": "© Oxibill", "layout": "sidebar", "navbar_style": "glass",
        "custom_css": "", "custom_head": "", "custom_js": "", "show_announcements": true
    })
}

/// Préréglages de palettes (sombre + clair). Chaque préréglage est un patch du réglage `theme`.
pub fn presets() -> Value {
    let p = |label: &str, primary: &str, contrast: &str, accent: &str, dark: [&str; 6], light: [&str; 6]| {
        json!({
            "label": label,
            "values": {
                "primary": primary, "primary_contrast": contrast, "accent": accent,
                "bg": dark[0], "surface": dark[1], "surface2": dark[2], "border": dark[3], "text": dark[4], "muted": dark[5],
                "light_bg": light[0], "light_surface": light[1], "light_surface2": light[2], "light_border": light[3],
                "light_text": light[4], "light_muted": light[5]
            }
        })
    };
    json!({
        "indigo": p("Indigo", "#6366f1", "#ffffff", "#22d3ee",
            ["#0b0d12", "#131722", "#1a1f2e", "#262c3d", "#e5e7eb", "#9ca3af"],
            ["#f6f7fb", "#ffffff", "#f1f3f9", "#e2e5ee", "#111827", "#6b7280"]),
        "emeraude": p("Émeraude", "#10b981", "#ffffff", "#a3e635",
            ["#08110e", "#0f1c17", "#15261f", "#21372d", "#e3f1ea", "#8fa89b"],
            ["#f3faf6", "#ffffff", "#eaf5ef", "#d5e8dd", "#0d1f17", "#5b7166"]),
        "rose": p("Rose", "#ec4899", "#ffffff", "#f97316",
            ["#120a0f", "#1d1119", "#271722", "#3a2332", "#f5e6ef", "#b097a6"],
            ["#fdf4f8", "#ffffff", "#fbeaf2", "#f1d5e3", "#2a0f1e", "#7d5f70"]),
        "ambre": p("Ambre", "#f59e0b", "#1a1200", "#ef4444",
            ["#110d07", "#1c160d", "#261e12", "#3a2e1c", "#f4ecdf", "#ab9d86"],
            ["#fdf8ef", "#ffffff", "#f8f0e0", "#ecdfc6", "#231a08", "#7a6a4e"]),
        "ocean": p("Océan", "#0ea5e9", "#ffffff", "#14b8a6",
            ["#07101a", "#0c1826", "#112133", "#1c3249", "#e2eef8", "#8ea4b8"],
            ["#f2f8fc", "#ffffff", "#e7f1f9", "#d0e2ef", "#0a1b2b", "#5a7185"]),
        "monochrome": p("Monochrome", "#e5e5e5", "#0a0a0a", "#a3a3a3",
            ["#0a0a0a", "#141414", "#1c1c1c", "#2a2a2a", "#ededed", "#9a9a9a"],
            ["#f7f7f7", "#ffffff", "#f0f0f0", "#e0e0e0", "#111111", "#666666"]),
        "violet": p("Violet", "#8b5cf6", "#ffffff", "#f472b6",
            ["#0e0b16", "#161222", "#1e1830", "#2d2545", "#ece7f8", "#a59cba"],
            ["#f8f6fd", "#ffffff", "#f0ecfa", "#e0d9f2", "#1a1230", "#6c6283"]),
        "corail": p("Corail", "#f43f5e", "#ffffff", "#fb923c",
            ["#130a0b", "#1e1113", "#29171a", "#3d2327", "#f7e7e9", "#b39a9d"],
            ["#fdf5f6", "#ffffff", "#fbeaec", "#f1d4d8", "#2b0d12", "#7f5f64"])
    })
}

/// Thèmes installés (dossiers de `themes/`, hors `_overrides` et dossiers cachés).
/// Chaque entrée : `{name, label, description, author, templates, settings}` (lu depuis `theme.json` s'il existe).
pub fn list_themes(themes_dir: &str) -> Vec<Value> {
    let mut out = vec![];
    let mut has_default = false;
    if let Ok(rd) = std::fs::read_dir(themes_dir) {
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if !ft.is_dir() {
                continue;
            }
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || name.starts_with('_') || !is_valid_theme_name(&name) {
                continue;
            }
            if name == "default" {
                has_default = true;
            }
            let meta: Value = std::fs::read_to_string(e.path().join("theme.json"))
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_else(|| json!({}));
            let templates = walkdir::WalkDir::new(e.path().join("templates"))
                .into_iter()
                .filter_map(|x| x.ok())
                .filter(|x| x.file_type().is_file() && x.path().extension().map(|e| e == "html").unwrap_or(false))
                .count();
            out.push(json!({
                "name": name,
                "label": meta.get("label").and_then(|v| v.as_str()).unwrap_or(&name),
                "description": meta.get("description").and_then(|v| v.as_str()).unwrap_or(""),
                "author": meta.get("author").and_then(|v| v.as_str()).unwrap_or(""),
                "templates": templates,
                "settings": meta.get("settings").cloned().unwrap_or_else(|| json!({})),
            }));
        }
    }
    if !has_default {
        out.push(json!({"name": "default", "label": "Par défaut", "description": "Templates d'origine d'Oxibill.",
            "author": "Oxibill", "templates": 0, "settings": {}}));
    }
    out.sort_by(|a, b| {
        let an = a["name"].as_str().unwrap_or("");
        let bn = b["name"].as_str().unwrap_or("");
        (an != "default").cmp(&(bn != "default")).then(an.cmp(bn))
    });
    out
}

/// Nom de thème valide : lettres, chiffres, `-` et `_` (pas de séparateur de chemin).
pub fn is_valid_theme_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name != "_overrides"
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Empreinte des fichiers de /static (calculée une fois au démarrage) : ajoutée aux liens
/// `?v=…`, elle change à chaque mise à jour des CSS/JS et force les navigateurs à recharger
/// des fichiers que Caddy leur dit de garder 7 jours.
pub fn asset_version(static_dir: &str) -> &'static str {
    use sha2::{Digest, Sha256};
    static V: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    V.get_or_init(|| {
        fn walk(dir: &std::path::Path, files: &mut Vec<std::path::PathBuf>) {
            if let Ok(rd) = std::fs::read_dir(dir) {
                for e in rd.flatten() {
                    let p = e.path();
                    if p.is_dir() { walk(&p, files) } else { files.push(p) }
                }
            }
        }
        let mut files = Vec::new();
        walk(std::path::Path::new(static_dir), &mut files);
        files.sort();
        let mut h = Sha256::new();
        h.update(env!("CARGO_PKG_VERSION").as_bytes());
        for f in &files {
            h.update(f.to_string_lossy().as_bytes());
            if let Ok(b) = std::fs::read(f) { h.update(&b); }
        }
        h.finalize().iter().take(5).map(|b| format!("{b:02x}")).collect()
    })
}

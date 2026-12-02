//! Admin — éditeur de thème + éditeur de templates + pages CMS. (agent site)
//!
//! Routes (montées sous `/admin`) :
//! - `/theme` (GET/POST), `/theme/upload`, `/theme/active`, `/theme/export`, `/theme/import`, `/theme/reset`
//! - `/theme/templates`, `/theme/templates/edit?path=`, `/theme/templates/save`, `/theme/templates/revert`
//! - `/pages`, `/pages/new`, `/pages/{id}`, `/pages/{id}/delete`
use std::collections::HashMap;
use std::path::{Component, Path as FsPath, PathBuf};

use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::auth::{random_token, AdminUser, Ctx};
use crate::error::{AppError, AppResult};
use crate::settings;
use crate::site::Page;
use crate::state::AppState;
use crate::theme;

const MAX_UPLOAD: usize = 2 * 1024 * 1024;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/theme", get(theme_page).post(theme_save))
        .route("/theme/upload", post(theme_upload).layer(DefaultBodyLimit::max(MAX_UPLOAD + 256 * 1024)))
        .route("/theme/active", post(theme_active))
        .route("/theme/export", get(theme_export))
        .route("/theme/import", post(theme_import).layer(DefaultBodyLimit::max(1024 * 1024)))
        .route("/theme/reset", post(theme_reset))
        .route("/theme/templates", get(templates_list))
        .route("/theme/templates/edit", get(template_edit))
        .route("/theme/templates/save", post(template_save))
        .route("/theme/templates/revert", post(template_revert))
        .route("/pages", get(pages_list))
        .route("/pages/new", get(page_new).post(page_create))
        .route("/pages/{id}", get(page_edit).post(page_update))
        .route("/pages/{id}/delete", post(page_delete))
}

fn redirect(to: &str) -> AppResult<Response> {
    Ok(Redirect::to(to).into_response())
}

/// Lit puis efface un brouillon stocké en session (formulaire invalide → PRG sans perdre la saisie).
async fn take_draft(state: &AppState, ctx: &Ctx, key: &str) -> Option<Value> {
    let v = ctx.get_data(key).cloned().filter(|v| !v.is_null());
    if v.is_some() {
        let _ = ctx.set_data(state, key, Value::Null).await;
    }
    v
}

// ---------------------------------------------------------------------------
// Validation des réglages du thème
// ---------------------------------------------------------------------------

const COLOR_KEYS: [&str; 18] = [
    "primary", "primary_contrast", "accent", "success", "warning", "danger",
    "bg", "surface", "surface2", "border", "text", "muted",
    "light_bg", "light_surface", "light_surface2", "light_border", "light_text", "light_muted",
];
const BOOL_KEYS: [&str; 2] = ["allow_toggle", "show_announcements"];
const IMAGE_KEYS: [&str; 3] = ["logo_url", "favicon_url", "hero_image"];

fn color_label(k: &str) -> &'static str {
    match k.trim_start_matches("light_") {
        "primary" => "Couleur principale",
        "primary_contrast" => "Texte sur couleur principale",
        "accent" => "Accent",
        "success" => "Succès",
        "warning" => "Avertissement",
        "danger" => "Danger",
        "bg" => "Fond de page",
        "surface" => "Surface (cartes)",
        "surface2" => "Surface secondaire",
        "border" => "Bordures",
        "text" => "Texte",
        "muted" => "Texte atténué",
        _ => "Couleur",
    }
}

/// Couleur CSS sûre (pas de `;`, `{`, `}` ni guillemets : la valeur est injectée dans /theme.css).
fn valid_color(v: &str) -> bool {
    let v = v.trim();
    if v.is_empty() || v.len() > 64 {
        return false;
    }
    if let Some(hex) = v.strip_prefix('#') {
        return matches!(hex.len(), 3 | 4 | 6 | 8) && hex.chars().all(|c| c.is_ascii_hexdigit());
    }
    let lower = v.to_ascii_lowercase();
    let func = ["rgb(", "rgba(", "hsl(", "hsla(", "oklch(", "oklab(", "color-mix("].iter().any(|f| lower.starts_with(f)) && lower.ends_with(')');
    let named = lower.chars().all(|c| c.is_ascii_alphabetic()) && lower.len() <= 30;
    (func || named) && v.chars().all(|c| c.is_ascii_alphanumeric() || " #(),.%/-".contains(c))
}

fn valid_radius(v: &str) -> bool {
    let v = v.trim();
    if v == "0" {
        return true;
    }
    let num = v.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let unit = &v[num.len()..];
    matches!(unit, "px" | "rem" | "em") && !num.is_empty() && num.len() <= 6 && num.parse::<f64>().map(|n| (0.0..=64.0).contains(&n)).unwrap_or(false)
}

fn valid_font(v: &str) -> bool {
    !v.trim().is_empty() && v.len() <= 60 && v.chars().all(|c| c.is_ascii_alphanumeric() || c == ' ' || c == '-' || c == '_')
}

/// URL d'image : vide, chemin local (/uploads/, /static/) ou http(s), sans caractères dangereux.
fn valid_image_url(v: &str) -> bool {
    v.is_empty()
        || ((v.starts_with("/uploads/") || v.starts_with("/static/") || v.starts_with("https://") || v.starts_with("http://"))
            && v.len() <= 500
            && !v.contains("..")
            && !v.chars().any(|c| c.is_whitespace() || "\"'<>`\\(){};".contains(c)))
}

fn valid_font_url(v: &str) -> bool {
    v.is_empty() || (v.starts_with("https://") && v.len() <= 500 && !v.chars().any(|c| c.is_whitespace() || "\"'<>`\\".contains(c)))
}

fn as_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        other => other.to_string(),
    }
}

fn as_bool(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::String(s) => matches!(s.as_str(), "1" | "on" | "true" | "yes"),
        Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
        _ => false,
    }
}

/// Applique `input` (clés connues uniquement) sur `base` après validation.
/// La clé `name` est ignorée ici (gérée par le choix du thème actif).
/// Renvoie le nombre de clés appliquées ou la liste des erreurs.
fn apply_theme_input(base: &mut Map<String, Value>, input: &Map<String, Value>) -> Result<usize, Vec<String>> {
    let mut errors = vec![];
    let mut n = 0;
    let defaults = theme::default_theme();
    for (k, v) in input {
        let s = as_text(v).trim().to_string();
        let ok: Option<Value> = if COLOR_KEYS.contains(&k.as_str()) {
            if valid_color(&s) { Some(json!(s)) } else { errors.push(format!("Couleur invalide pour « {} » : {s}", k)); None }
        } else if BOOL_KEYS.contains(&k.as_str()) {
            Some(json!(as_bool(v)))
        } else if IMAGE_KEYS.contains(&k.as_str()) {
            if valid_image_url(&s) { Some(json!(s)) } else { errors.push(format!("URL d'image invalide pour « {k} ».")); None }
        } else {
            match k.as_str() {
                "mode" => matches!(s.as_str(), "dark" | "light" | "auto").then(|| json!(s)).or_else(|| { errors.push("Mode par défaut invalide.".into()); None }),
                "layout" => matches!(s.as_str(), "sidebar" | "topnav" | "compact").then(|| json!(s)).or_else(|| { errors.push("Disposition invalide.".into()); None }),
                "navbar_style" => matches!(s.as_str(), "glass" | "solid" | "transparent").then(|| json!(s)).or_else(|| { errors.push("Style de barre de navigation invalide.".into()); None }),
                "radius" => valid_radius(&s).then(|| json!(s)).or_else(|| { errors.push("Rayon invalide (ex. 12px, 0.75rem, 0 ; max 64).".into()); None }),
                "font" => valid_font(&s).then(|| json!(s)).or_else(|| { errors.push("Nom de police invalide (lettres, chiffres, espaces).".into()); None }),
                "font_url" => valid_font_url(&s).then(|| json!(s)).or_else(|| { errors.push("L'URL de police doit commencer par https://.".into()); None }),
                "hero_title" => (s.chars().count() <= 200).then(|| json!(s)).or_else(|| { errors.push("Titre d'accueil trop long (200 max).".into()); None }),
                "hero_subtitle" => (s.chars().count() <= 500).then(|| json!(s)).or_else(|| { errors.push("Sous-titre trop long (500 max).".into()); None }),
                "footer_text" => (s.chars().count() <= 300).then(|| json!(s)).or_else(|| { errors.push("Texte du pied de page trop long (300 max).".into()); None }),
                // Code personnalisé : on garde le texte tel quel (pas de trim), longueur bornée.
                "custom_css" | "custom_head" | "custom_js" => {
                    let raw = as_text(v).replace("\r\n", "\n");
                    if raw.len() <= 200_000 { Some(json!(raw)) } else { errors.push(format!("« {k} » est trop volumineux (200 Ko max).")); None }
                }
                _ => {
                    // Clé inconnue : conservée seulement si elle existe dans les valeurs par défaut (sinon ignorée).
                    if k != "name" && defaults.get(k).is_some() { Some(v.clone()) } else { None }
                }
            }
        };
        if let Some(val) = ok {
            base.insert(k.clone(), val);
            n += 1;
        }
    }
    if errors.is_empty() { Ok(n) } else { Err(errors) }
}

/// Réglage `theme` courant, complété par les valeurs par défaut.
async fn current_theme(state: &AppState) -> Map<String, Value> {
    let mut t = theme::default_theme().as_object().cloned().unwrap_or_default();
    if let Some(cur) = settings::get(&state.db, "theme").await.as_object() {
        for (k, v) in cur {
            t.insert(k.clone(), v.clone());
        }
    }
    t
}

// ---------------------------------------------------------------------------
// Éditeur de thème
// ---------------------------------------------------------------------------

async fn theme_page(State(state): State<AppState>, AdminUser(_admin, ctx): AdminUser) -> AppResult<Response> {
    let t = current_theme(&state).await;
    let color = |k: &&str| json!({ "key": k, "label": color_label(k), "value": t.get(*k).map(as_text).unwrap_or_default() });
    let groups = json!([
        { "title": "Couleurs de marque", "help": "Communes aux modes sombre et clair.", "fields": (["primary", "primary_contrast", "accent"].iter().map(color).collect::<Vec<_>>()) },
        { "title": "États", "help": "Badges, alertes et boutons d'état.", "fields": (["success", "warning", "danger"].iter().map(color).collect::<Vec<_>>()) },
        { "title": "Mode sombre", "help": "", "fields": (["bg", "surface", "surface2", "border", "text", "muted"].iter().map(color).collect::<Vec<_>>()) },
        { "title": "Mode clair", "help": "", "fields": (["light_bg", "light_surface", "light_surface2", "light_border", "light_text", "light_muted"].iter().map(color).collect::<Vec<_>>()) },
    ]);
    let active = t.get("name").and_then(|v| v.as_str()).unwrap_or("default").to_string();
    let mut c = tera::Context::new();
    c.insert("t", &t);
    c.insert("color_groups", &groups);
    c.insert("presets", &theme::presets());
    c.insert("presets_json", &serde_json::to_string(&theme::presets()).unwrap_or_default().replace("</", "<\\/"));
    c.insert("themes", &theme::list_themes(&state.cfg.themes_dir));
    c.insert("active_theme", &active);
    c.insert("image_fields", &json!([
        { "key": "logo_url", "label": "Logo", "help": "Affiché dans la barre de navigation (hauteur ~34 px)." },
        { "key": "favicon_url", "label": "Favicon", "help": "Icône de l'onglet du navigateur (.ico, .png ou .svg)." },
        { "key": "hero_image", "label": "Image de l'accueil", "help": "Illustration affichée à côté du titre de l'accueil." },
    ]));
    theme::render(&state, &ctx, "admin/theme.html", c).await
}

async fn theme_save(
    State(state): State<AppState>,
    AdminUser(admin, ctx): AdminUser,
    Form(fields): Form<Vec<(String, String)>>,
) -> AppResult<Response> {
    let mut input: Map<String, Value> = fields.into_iter().filter(|(k, _)| k != "_csrf").map(|(k, v)| (k, Value::String(v))).collect();
    // Cases décochées : absentes du formulaire.
    for k in BOOL_KEYS {
        input.entry(k.to_string()).or_insert(json!(false));
    }
    let mut t = current_theme(&state).await;
    match apply_theme_input(&mut t, &input) {
        Ok(_) => {
            settings::set(&state.db, "theme", Value::Object(t)).await?;
            ctx.log(&state, "admin.theme.update", json!({ "by": admin.id })).await;
            ctx.flash(&state, "success", "Thème enregistré.").await;
        }
        Err(errs) => {
            ctx.flash(&state, "error", format!("Le thème n'a pas été enregistré : {}", errs.join(" "))).await;
        }
    }
    redirect("/admin/theme")
}

/// Vérifie la signature binaire d'une image selon son extension.
fn check_image(ext: &str, data: &[u8]) -> Result<(), &'static str> {
    let ok = match ext {
        "png" => data.starts_with(b"\x89PNG\r\n\x1a\n"),
        "jpg" | "jpeg" => data.starts_with(&[0xFF, 0xD8, 0xFF]),
        "webp" => data.len() > 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP",
        "ico" => data.starts_with(&[0, 0, 1, 0]) || data.starts_with(b"\x89PNG"),
        "svg" => {
            let s = String::from_utf8_lossy(data).to_ascii_lowercase();
            if !s.contains("<svg") {
                return Err("Le fichier SVG est invalide.");
            }
            if svg_is_active(&s) {
                return Err("Le SVG contient du code actif (script, gestionnaires d'événements) et a été refusé.");
            }
            true
        }
        _ => false,
    };
    if ok { Ok(()) } else { Err("Le contenu du fichier ne correspond pas à son extension.") }
}

/// Détecte du contenu actif dans un SVG (déjà mis en minuscules). Volontairement strict :
/// un logo n'a besoin ni de script, ni de liens, ni d'animations, ni d'entités numériques
/// (utilisées pour masquer `javascript:`), ni de DTD.
fn svg_is_active(s: &str) -> bool {
    static RE: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| {
        regex::Regex::new(concat!(
            r#"(<script|<foreignobject|<iframe|<embed|<object|<handler|<listener|<!entity|<!doctype|<\?xml-stylesheet"#,
            r#"|<a[\s/>]|<set[\s/>]|<animate|<use[^>]*href\s*=\s*["']?\s*[^"'\s#]"#,
            r#"|javascript:|vbscript:|data:text|data:application|&#|@import"#,
            r#"|[^a-z0-9_:-]on[a-z]+\s*=)"#
        ))
        .expect("regex")
    });
    RE.is_match(s)
}

async fn theme_upload(State(state): State<AppState>, AdminUser(admin, ctx): AdminUser, mut mp: Multipart) -> AppResult<Response> {
    let mut target = String::new();
    let mut file: Option<(String, Vec<u8>)> = None;
    while let Some(field) = mp.next_field().await.map_err(|_| AppError::bad("Envoi invalide ou fichier trop volumineux (2 Mo max)."))? {
        match field.name().unwrap_or("") {
            "target" => target = field.text().await.unwrap_or_default(),
            "file" => {
                let fname = field.file_name().unwrap_or("").to_string();
                let data = field.bytes().await.map_err(|_| AppError::bad("Fichier trop volumineux (2 Mo max)."))?;
                if !fname.is_empty() {
                    file = Some((fname, data.to_vec()));
                }
            }
            _ => {}
        }
    }
    if !IMAGE_KEYS.contains(&target.as_str()) {
        ctx.flash(&state, "error", "Destination d'image inconnue.").await;
        return redirect("/admin/theme#images");
    }
    let Some((fname, data)) = file else {
        ctx.flash(&state, "error", "Aucun fichier sélectionné.").await;
        return redirect("/admin/theme#images");
    };
    let ext = FsPath::new(&fname).extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    if !matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp" | "svg" | "ico") {
        ctx.flash(&state, "error", "Format non autorisé (png, jpg, jpeg, webp, svg, ico).").await;
        return redirect("/admin/theme#images");
    }
    if data.is_empty() || data.len() > MAX_UPLOAD {
        ctx.flash(&state, "error", "Le fichier doit faire entre 1 octet et 2 Mo.").await;
        return redirect("/admin/theme#images");
    }
    if let Err(msg) = check_image(&ext, &data) {
        ctx.flash(&state, "error", msg).await;
        return redirect("/admin/theme#images");
    }
    let name = format!("{}.{}", random_token(24).to_ascii_lowercase(), ext);
    let dir = PathBuf::from(&state.cfg.uploads_dir);
    tokio::fs::create_dir_all(&dir).await.map_err(|e| AppError::Other(e.into()))?;
    tokio::fs::write(dir.join(&name), &data).await.map_err(|e| AppError::Other(e.into()))?;
    settings::merge(&state.db, "theme", json!({ target.clone(): format!("/uploads/{name}") })).await?;
    ctx.log(&state, "admin.theme.upload", json!({ "by": admin.id, "target": target, "file": name })).await;
    ctx.flash(&state, "success", "Image envoyée et appliquée.").await;
    redirect("/admin/theme#images")
}

#[derive(Deserialize)]
struct ActiveForm {
    name: String,
    #[serde(default)]
    apply_settings: Option<String>,
}

async fn theme_active(State(state): State<AppState>, AdminUser(admin, ctx): AdminUser, Form(f): Form<ActiveForm>) -> AppResult<Response> {
    let themes = theme::list_themes(&state.cfg.themes_dir);
    let Some(meta) = themes.iter().find(|t| t["name"].as_str() == Some(f.name.as_str())).cloned() else {
        ctx.flash(&state, "error", "Thème introuvable.").await;
        return redirect("/admin/theme#themes");
    };
    let previous = settings::get(&state.db, "theme").await;
    let mut t = current_theme(&state).await;
    t.insert("name".into(), json!(f.name));
    let mut note = String::new();
    if f.apply_settings.is_some() {
        if let Some(s) = meta["settings"].as_object().filter(|s| !s.is_empty()) {
            match apply_theme_input(&mut t, s) {
                Ok(n) => note = format!(" ({n} réglage(s) recommandé(s) appliqué(s))"),
                Err(e) => note = format!(" (réglages recommandés ignorés : {})", e.join(" ")),
            }
        }
    }
    settings::set(&state.db, "theme", Value::Object(t)).await?;
    if let Err(e) = theme::reload(&state).await {
        settings::set(&state.db, "theme", previous).await?;
        let _ = theme::reload(&state).await;
        ctx.flash(&state, "error", format!("Le thème « {} » contient une erreur et n'a pas été activé : {e:#}", f.name)).await;
        return redirect("/admin/theme#themes");
    }
    ctx.log(&state, "admin.theme.activate", json!({ "by": admin.id, "theme": f.name })).await;
    ctx.flash(&state, "success", format!("Thème « {} » activé{note}.", meta["label"].as_str().unwrap_or(&f.name))).await;
    redirect("/admin/theme#themes")
}

async fn theme_export(State(state): State<AppState>, AdminUser(_admin, _ctx): AdminUser) -> AppResult<Response> {
    let t = current_theme(&state).await;
    let body = serde_json::to_string_pretty(&json!({ "oxibill_theme": 1, "theme": t })).unwrap_or_default();
    let fname = format!("oxibill-theme-{}.json", chrono::Utc::now().format("%Y%m%d"));
    Ok((
        [
            (header::CONTENT_TYPE, "application/json; charset=utf-8".to_string()),
            (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{fname}\"")),
        ],
        body,
    )
        .into_response())
}

async fn theme_import(State(state): State<AppState>, AdminUser(admin, ctx): AdminUser, mut mp: Multipart) -> AppResult<Response> {
    let mut raw = String::new();
    while let Some(field) = mp.next_field().await.map_err(|_| AppError::bad("Envoi invalide ou fichier trop volumineux (1 Mo max)."))? {
        match field.name().unwrap_or("") {
            "file" => {
                let b = field.bytes().await.map_err(|_| AppError::bad("Fichier trop volumineux."))?;
                if !b.is_empty() {
                    raw = String::from_utf8_lossy(&b).to_string();
                }
            }
            "json" if raw.is_empty() => raw = field.text().await.unwrap_or_default(),
            _ => {}
        }
    }
    if raw.trim().is_empty() {
        ctx.flash(&state, "error", "Choisissez un fichier JSON ou collez son contenu.").await;
        return redirect("/admin/theme#io");
    }
    let parsed: Value = match serde_json::from_str(raw.trim_start_matches('\u{feff}')) {
        Ok(v) => v,
        Err(e) => {
            ctx.flash(&state, "error", format!("JSON invalide : {e}")).await;
            return redirect("/admin/theme#io");
        }
    };
    let obj = parsed.get("theme").and_then(|v| v.as_object()).or_else(|| parsed.as_object()).cloned().unwrap_or_default();
    if obj.is_empty() {
        ctx.flash(&state, "error", "Le fichier ne contient aucun réglage de thème.").await;
        return redirect("/admin/theme#io");
    }
    let mut t = current_theme(&state).await;
    let n = match apply_theme_input(&mut t, &obj) {
        Ok(n) => n,
        Err(errs) => {
            ctx.flash(&state, "error", format!("Import refusé : {}", errs.join(" "))).await;
            return redirect("/admin/theme#io");
        }
    };
    // Thème actif : seulement s'il est installé ici.
    let mut name_note = String::new();
    if let Some(name) = obj.get("name").and_then(|v| v.as_str()) {
        if theme::list_themes(&state.cfg.themes_dir).iter().any(|x| x["name"].as_str() == Some(name)) {
            t.insert("name".into(), json!(name));
        } else {
            name_note = format!(" Le thème « {name} » n'est pas installé : le thème actif est conservé.");
        }
    }
    let previous = settings::get(&state.db, "theme").await;
    settings::set(&state.db, "theme", Value::Object(t)).await?;
    if let Err(e) = theme::reload(&state).await {
        settings::set(&state.db, "theme", previous).await?;
        let _ = theme::reload(&state).await;
        ctx.flash(&state, "error", format!("Import annulé, erreur de templates : {e:#}")).await;
        return redirect("/admin/theme#io");
    }
    ctx.log(&state, "admin.theme.import", json!({ "by": admin.id, "keys": n })).await;
    ctx.flash(&state, "success", format!("Thème importé ({n} réglage(s)).{name_note}")).await;
    redirect("/admin/theme")
}

async fn theme_reset(State(state): State<AppState>, AdminUser(admin, ctx): AdminUser) -> AppResult<Response> {
    let name = settings::get(&state.db, "theme").await.get("name").cloned().unwrap_or_else(|| json!("default"));
    let mut t = theme::default_theme();
    t["name"] = name;
    settings::set(&state.db, "theme", t).await?;
    ctx.log(&state, "admin.theme.reset", json!({ "by": admin.id })).await;
    ctx.flash(&state, "success", "Le thème a été réinitialisé aux valeurs par défaut (le thème actif est conservé).").await;
    redirect("/admin/theme")
}

// ---------------------------------------------------------------------------
// Éditeur de templates
// ---------------------------------------------------------------------------

fn overrides_dir(state: &AppState) -> PathBuf {
    PathBuf::from(&state.cfg.themes_dir).join("_overrides")
}

/// Chemin de template sûr : relatif, `.html`, segments simples, pas de `..` ni de fichier caché.
fn safe_template_path(p: &str) -> Option<String> {
    let p = p.trim();
    if p.is_empty() || p.len() > 200 || !p.ends_with(".html") || p.starts_with('/') || p.contains('\\') {
        return None;
    }
    if !p.chars().all(|c| c.is_ascii_alphanumeric() || "_-./".contains(c)) {
        return None;
    }
    let segs_ok = p.split('/').all(|s| !s.is_empty() && s != "." && s != ".." && !s.starts_with('.'));
    let comps_ok = FsPath::new(p).components().all(|c| matches!(c, Component::Normal(_)));
    (segs_ok && comps_ok).then(|| p.to_string())
}

async fn active_theme_name(state: &AppState) -> String {
    settings::get(&state.db, "theme").await.get("name").and_then(|v| v.as_str()).unwrap_or("default").to_string()
}

/// Origine d'un template : override, thème actif ou défaut.
fn template_source(state: &AppState, active: &str, path: &str) -> &'static str {
    if overrides_dir(state).join(path).is_file() {
        "override"
    } else if active != "default" && FsPath::new(&state.cfg.themes_dir).join(active).join("templates").join(path).is_file() {
        "theme"
    } else {
        "default"
    }
}

/// Contenu « d'origine » (thème actif puis templates par défaut), sans l'override.
fn original_content(state: &AppState, active: &str, path: &str) -> Option<String> {
    if active != "default" {
        if let Ok(s) = std::fs::read_to_string(FsPath::new(&state.cfg.themes_dir).join(active).join("templates").join(path)) {
            return Some(s);
        }
    }
    std::fs::read_to_string(FsPath::new(&state.cfg.templates_dir).join(path)).ok()
}

/// Supprime les dossiers devenus vides entre `file` et `root` (exclu).
fn remove_empty_dirs(root: &FsPath, file: &FsPath) {
    let mut dir = file.parent().map(PathBuf::from);
    while let Some(d) = dir {
        if d == root || !d.starts_with(root) || std::fs::remove_dir(&d).is_err() {
            break;
        }
        dir = d.parent().map(PathBuf::from);
    }
}

async fn templates_list(State(state): State<AppState>, AdminUser(_admin, ctx): AdminUser) -> AppResult<Response> {
    let active = active_theme_name(&state).await;
    let mut names: Vec<String> = state.tera.read().await.get_template_names().map(String::from).collect();
    names.sort();
    let mut groups: Vec<(String, Vec<Value>)> = vec![];
    for n in names {
        let folder = n.split_once('/').map(|(a, _)| a.to_string()).unwrap_or_else(|| "(racine)".into());
        let entry = json!({ "path": n, "source": template_source(&state, &active, &n) });
        match groups.iter_mut().find(|(f, _)| *f == folder) {
            Some((_, v)) => v.push(entry),
            None => groups.push((folder, vec![entry])),
        }
    }
    let overrides = groups.iter().flat_map(|(_, v)| v).filter(|e| e["source"] == "override").count();
    let mut c = tera::Context::new();
    c.insert("groups", &groups.into_iter().map(|(f, v)| json!({ "folder": f, "templates": v })).collect::<Vec<_>>());
    c.insert("active_theme", &active);
    c.insert("overrides_count", &overrides);
    theme::render(&state, &ctx, "admin/theme_templates.html", c).await
}

#[derive(Deserialize)]
struct PathQuery {
    path: String,
}

async fn template_edit(State(state): State<AppState>, AdminUser(_admin, ctx): AdminUser, Query(q): Query<PathQuery>) -> AppResult<Response> {
    let path = safe_template_path(&q.path).ok_or_else(|| AppError::bad("Chemin de template invalide."))?;
    let known = state.tera.read().await.get_template_names().any(|n| n == path);
    if !known {
        return Err(AppError::NotFound);
    }
    let active = active_theme_name(&state).await;
    let source = template_source(&state, &active, &path);
    let original = original_content(&state, &active, &path).unwrap_or_default();
    let current = if source == "override" {
        std::fs::read_to_string(overrides_dir(&state).join(&path)).unwrap_or_else(|_| original.clone())
    } else {
        original.clone()
    };
    // Brouillon rejeté (erreur de syntaxe) : on réaffiche la saisie.
    let draft = take_draft(&state, &ctx, "tpl_draft").await.filter(|d| d["path"].as_str() == Some(path.as_str()));
    let mut c = tera::Context::new();
    c.insert("tpl_path", &path);
    c.insert("source", &source);
    c.insert("content", &draft.as_ref().and_then(|d| d["content"].as_str()).map(String::from).unwrap_or(current));
    c.insert("original", &original);
    c.insert("draft_error", &draft.as_ref().and_then(|d| d["error"].as_str()).map(String::from));
    c.insert("active_theme", &active);
    theme::render(&state, &ctx, "admin/theme_template_edit.html", c).await
}

#[derive(Deserialize)]
struct TemplateSaveForm {
    path: String,
    #[serde(default)]
    content: String,
}

async fn template_save(State(state): State<AppState>, AdminUser(admin, ctx): AdminUser, Form(f): Form<TemplateSaveForm>) -> AppResult<Response> {
    let path = safe_template_path(&f.path).ok_or_else(|| AppError::bad("Chemin de template invalide."))?;
    let known = state.tera.read().await.get_template_names().any(|n| n == path);
    if !known {
        return Err(AppError::NotFound);
    }
    let edit_url = format!("/admin/theme/templates/edit?path={}", urlencoding::encode(&path));
    let content = f.content.replace("\r\n", "\n");
    if content.len() > 1_000_000 {
        ctx.flash(&state, "error", "Template trop volumineux (1 Mo max).").await;
        return redirect(&edit_url);
    }
    let root = overrides_dir(&state);
    let target = root.join(&path);
    let parent = target.parent().map(PathBuf::from).unwrap_or_else(|| root.clone());
    tokio::fs::create_dir_all(&parent).await.map_err(|e| AppError::Other(e.into()))?;
    // Défense en profondeur (liens symboliques) : le dossier cible doit rester sous _overrides.
    let (Ok(canon_root), Ok(canon_parent)) = (std::fs::canonicalize(&root), std::fs::canonicalize(&parent)) else {
        return Err(AppError::bad("Chemin de template invalide."));
    };
    if !canon_parent.starts_with(&canon_root) || target.is_symlink() {
        return Err(AppError::bad("Chemin de template invalide."));
    }

    let previous = tokio::fs::read_to_string(&target).await.ok();
    tokio::fs::write(&target, &content).await.map_err(|e| AppError::Other(e.into()))?;
    let active = active_theme_name(&state).await;
    let (tdir, thdir) = (state.cfg.templates_dir.clone(), state.cfg.themes_dir.clone());
    let check = tokio::task::spawn_blocking(move || theme::build_tera(&tdir, &thdir, &active).map(|_| ()))
        .await
        .map_err(|e| AppError::Other(e.into()))?;
    if let Err(e) = check {
        // Restaure l'état précédent.
        match previous {
            Some(p) => tokio::fs::write(&target, p).await.map_err(|e| AppError::Other(e.into()))?,
            None => {
                let _ = tokio::fs::remove_file(&target).await;
                remove_empty_dirs(&root, &target);
            }
        }
        let msg = format!("{e:#}");
        ctx.set_data(&state, "tpl_draft", json!({ "path": path, "content": content, "error": msg })).await?;
        ctx.flash(&state, "error", "Le template contient une erreur : il n'a pas été enregistré.").await;
        return redirect(&edit_url);
    }
    theme::reload(&state).await.map_err(AppError::Other)?;
    ctx.log(&state, "admin.template.save", json!({ "by": admin.id, "path": path })).await;
    ctx.flash(&state, "success", format!("Template « {path} » enregistré.")).await;
    redirect(&edit_url)
}

async fn template_revert(State(state): State<AppState>, AdminUser(admin, ctx): AdminUser, Form(f): Form<PathQuery>) -> AppResult<Response> {
    let path = safe_template_path(&f.path).ok_or_else(|| AppError::bad("Chemin de template invalide."))?;
    let target = overrides_dir(&state).join(&path);
    if !target.is_file() {
        ctx.flash(&state, "info", "Ce template n'a pas été modifié.").await;
        return redirect("/admin/theme/templates");
    }
    tokio::fs::remove_file(&target).await.map_err(|e| AppError::Other(e.into()))?;
    remove_empty_dirs(&overrides_dir(&state), &target);
    if let Err(e) = theme::reload(&state).await {
        ctx.flash(&state, "error", format!("Override supprimé, mais le rechargement a échoué : {e:#}")).await;
        return redirect("/admin/theme/templates");
    }
    ctx.log(&state, "admin.template.revert", json!({ "by": admin.id, "path": path })).await;
    ctx.flash(&state, "success", format!("« {path} » est revenu à sa version d'origine.")).await;
    let known = state.tera.read().await.get_template_names().any(|n| n == path);
    if known {
        redirect(&format!("/admin/theme/templates/edit?path={}", urlencoding::encode(&path)))
    } else {
        redirect("/admin/theme/templates")
    }
}

// ---------------------------------------------------------------------------
// Pages CMS
// ---------------------------------------------------------------------------

async fn pages_list(State(state): State<AppState>, AdminUser(_admin, ctx): AdminUser) -> AppResult<Response> {
    let pages = sqlx::query_as::<_, Page>("SELECT * FROM pages ORDER BY sort, title").fetch_all(&state.db).await?;
    let mut c = tera::Context::new();
    c.insert("pages", &pages);
    theme::render(&state, &ctx, "admin/pages.html", c).await
}

fn empty_page() -> Value {
    json!({ "id": null, "slug": "", "title": "", "body": "", "published": true, "show_in_nav": false, "sort": 0 })
}

async fn page_new(State(state): State<AppState>, AdminUser(_admin, ctx): AdminUser) -> AppResult<Response> {
    let draft = take_draft(&state, &ctx, "page_draft").await.filter(|d| d["id"].is_null());
    let mut c = tera::Context::new();
    c.insert("page", &draft.unwrap_or_else(empty_page));
    c.insert("is_new", &true);
    theme::render(&state, &ctx, "admin/pages_form.html", c).await
}

async fn page_edit(State(state): State<AppState>, AdminUser(_admin, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    let page = sqlx::query_as::<_, Page>("SELECT * FROM pages WHERE id=$1").bind(id).fetch_optional(&state.db).await?.ok_or(AppError::NotFound)?;
    let draft = take_draft(&state, &ctx, "page_draft").await.filter(|d| d["id"].as_i64() == Some(id));
    let mut c = tera::Context::new();
    c.insert("page", &draft.unwrap_or_else(|| serde_json::to_value(&page).unwrap_or_default()));
    c.insert("is_new", &false);
    theme::render(&state, &ctx, "admin/pages_form.html", c).await
}

struct PageInput {
    slug: String,
    title: String,
    body: String,
    published: bool,
    show_in_nav: bool,
    sort: i32,
}

fn parse_page(f: &HashMap<String, String>) -> (PageInput, Vec<String>) {
    let g = |k: &str| f.get(k).cloned().unwrap_or_default();
    let slug = g("slug").trim().to_ascii_lowercase();
    let title = g("title").trim().to_string();
    let body = g("body").replace("\r\n", "\n");
    let sort_raw = g("sort");
    let mut errors = vec![];
    let slug_ok = !slug.is_empty()
        && slug.len() <= 80
        && slug.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !slug.starts_with('-')
        && !slug.ends_with('-')
        && !slug.contains("--");
    if !slug_ok {
        errors.push("Slug invalide : lettres minuscules, chiffres et tirets (80 caractères max).".to_string());
    }
    if title.is_empty() || title.chars().count() > 200 {
        errors.push("Le titre est obligatoire (200 caractères max).".to_string());
    }
    if body.len() > 500_000 {
        errors.push("Le contenu est trop volumineux (500 Ko max).".to_string());
    }
    let sort = if sort_raw.trim().is_empty() {
        0
    } else {
        match sort_raw.trim().parse::<i32>() {
            Ok(n) if (-10000..=10000).contains(&n) => n,
            _ => {
                errors.push("L'ordre doit être un entier entre -10000 et 10000.".to_string());
                0
            }
        }
    };
    let on = |k: &str| matches!(f.get(k).map(String::as_str), Some("1" | "on" | "true"));
    (PageInput { slug, title, body, published: on("published"), show_in_nav: on("show_in_nav"), sort }, errors)
}

fn page_draft(id: Option<i64>, p: &PageInput) -> Value {
    json!({ "id": id, "slug": p.slug, "title": p.title, "body": p.body, "published": p.published, "show_in_nav": p.show_in_nav, "sort": p.sort })
}

async fn slug_taken(state: &AppState, slug: &str, except: Option<i64>) -> AppResult<bool> {
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pages WHERE slug=$1 AND id <> COALESCE($2, -1)")
        .bind(slug)
        .bind(except)
        .fetch_one(&state.db)
        .await?;
    Ok(n > 0)
}

async fn page_create(
    State(state): State<AppState>,
    AdminUser(admin, ctx): AdminUser,
    Form(fields): Form<Vec<(String, String)>>,
) -> AppResult<Response> {
    let (p, mut errors) = parse_page(&fields.into_iter().collect());
    if errors.is_empty() && slug_taken(&state, &p.slug, None).await? {
        errors.push(format!("Le slug « {} » est déjà utilisé.", p.slug));
    }
    if !errors.is_empty() {
        ctx.set_data(&state, "page_draft", page_draft(None, &p)).await?;
        ctx.flash(&state, "error", errors.join(" ")).await;
        return redirect("/admin/pages/new");
    }
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO pages (slug, title, body, published, show_in_nav, sort) VALUES ($1,$2,$3,$4,$5,$6) RETURNING id",
    )
    .bind(&p.slug)
    .bind(&p.title)
    .bind(&p.body)
    .bind(p.published)
    .bind(p.show_in_nav)
    .bind(p.sort)
    .fetch_one(&state.db)
    .await?;
    ctx.log(&state, "admin.page.create", json!({ "by": admin.id, "page_id": id, "slug": p.slug })).await;
    ctx.flash(&state, "success", format!("Page « {} » créée.", p.title)).await;
    redirect(&format!("/admin/pages/{id}"))
}

async fn page_update(
    State(state): State<AppState>,
    AdminUser(admin, ctx): AdminUser,
    Path(id): Path<i64>,
    Form(fields): Form<Vec<(String, String)>>,
) -> AppResult<Response> {
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM pages WHERE id=$1").bind(id).fetch_optional(&state.db).await?;
    if exists.is_none() {
        return Err(AppError::NotFound);
    }
    let (p, mut errors) = parse_page(&fields.into_iter().collect());
    if errors.is_empty() && slug_taken(&state, &p.slug, Some(id)).await? {
        errors.push(format!("Le slug « {} » est déjà utilisé.", p.slug));
    }
    if !errors.is_empty() {
        ctx.set_data(&state, "page_draft", page_draft(Some(id), &p)).await?;
        ctx.flash(&state, "error", errors.join(" ")).await;
        return redirect(&format!("/admin/pages/{id}"));
    }
    sqlx::query("UPDATE pages SET slug=$2, title=$3, body=$4, published=$5, show_in_nav=$6, sort=$7 WHERE id=$1")
        .bind(id)
        .bind(&p.slug)
        .bind(&p.title)
        .bind(&p.body)
        .bind(p.published)
        .bind(p.show_in_nav)
        .bind(p.sort)
        .execute(&state.db)
        .await?;
    ctx.log(&state, "admin.page.update", json!({ "by": admin.id, "page_id": id })).await;
    ctx.flash(&state, "success", "Page enregistrée.").await;
    redirect(&format!("/admin/pages/{id}"))
}

async fn page_delete(State(state): State<AppState>, AdminUser(admin, ctx): AdminUser, Path(id): Path<i64>) -> AppResult<Response> {
    let r = sqlx::query("DELETE FROM pages WHERE id=$1").bind(id).execute(&state.db).await?;
    if r.rows_affected() == 0 {
        return Err(AppError::NotFound);
    }
    ctx.log(&state, "admin.page.delete", json!({ "by": admin.id, "page_id": id })).await;
    ctx.flash(&state, "success", "Page supprimée.").await;
    redirect("/admin/pages")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn svg_active_content_refused() {
        let bad = [
            r#"<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg" onload="alert(1)"></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg"/onload="alert(1)"></svg>"#,
            "<svg xmlns=\"http://www.w3.org/2000/svg\"\tonload\t=\"alert(1)\"></svg>",
            r#"<svg><a xlink:href="&#106;avascript:alert(1)"><rect/></a></svg>"#,
            r#"<svg><set attributename="onmouseover" to="alert(1)"/></svg>"#,
            r#"<svg><animate attributename="href" values="javascript:alert(1)"/></svg>"#,
            r#"<svg><use href="https://evil/x.svg#a"/></svg>"#,
            r#"<!doctype svg [<!entity x "y">]><svg></svg>"#,
            r#"<svg><foreignobject><body/></foreignobject></svg>"#,
        ];
        for b in bad {
            assert!(check_image("svg", b.as_bytes()).is_err(), "devrait être refusé : {b}");
        }
    }

    #[test]
    fn svg_plain_logo_accepted() {
        let ok = r##"<?xml version="1.0" encoding="UTF-8"?>
<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" viewBox="0 0 10 10" font-family="Inter">
  <defs><linearGradient id="g"><stop offset="0" stop-color="#fff"/></linearGradient></defs>
  <rect width="10" height="10" fill="url(#g)"/><use href="#g"/><text x="1" y="8">Oxi &amp; co</text>
</svg>"##;
        assert!(check_image("svg", ok.as_bytes()).is_ok());
    }

    #[test]
    fn image_magic_bytes() {
        assert!(check_image("png", b"\x89PNG\r\n\x1a\nrest").is_ok());
        assert!(check_image("png", b"<html>").is_err());
        assert!(check_image("jpg", b"GIF89a").is_err());
        assert!(check_image("exe", b"MZ").is_err());
    }

    #[test]
    fn template_paths() {
        assert_eq!(safe_template_path("auth/login.html").as_deref(), Some("auth/login.html"));
        for bad in ["../x.html", "auth/../x.html", "/etc/x.html", "auth\\x.html", ".hidden/x.html", "x.txt", "a//b.html"] {
            assert!(safe_template_path(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn colors() {
        assert!(valid_color("#6366f1"));
        assert!(valid_color("rgb(1, 2, 3)"));
        assert!(!valid_color("red;}body{x:y}"));
        assert!(!valid_color("url(javascript:x)"));
    }
}

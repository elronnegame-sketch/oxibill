//! Oxibill — espace client, facturation et provisioning.
//!
//! Commandes :
//!   oxibill                       démarre le serveur (migrations auto)
//!   oxibill migrate               applique les migrations puis quitte
//!   oxibill create-admin EMAIL [MOT_DE_PASSE|-]   crée (ou promeut) un administrateur
//!     (sans mot de passe ou avec « - » : lu sur l'entrée standard, ou dans OXIBILL_ADMIN_PASSWORD)
use std::sync::Arc;

use axum::routing::get;
use axum::{middleware, Router};
use sqlx::postgres::PgPoolOptions;
use tokio::sync::RwLock;
use tower_http::services::ServeDir;
use tower_http::set_header::SetResponseHeaderLayer;
use tower_http::trace::TraceLayer;

mod admin;
mod auth;
mod billing;
mod cart;
mod client;
mod config;
mod console;
mod crypto;
mod error;
mod ippool;
mod mail;
mod models;
mod modules;
mod provisioning;
mod settings;
mod site;
mod state;
mod theme;

use state::AppState;

async fn health(axum::extract::State(state): axum::extract::State<AppState>) -> (axum::http::StatusCode, &'static str) {
    match sqlx::query("SELECT 1").execute(&state.db).await {
        Ok(_) => (axum::http::StatusCode::OK, "ok"),
        Err(_) => (axum::http::StatusCode::SERVICE_UNAVAILABLE, "db"),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = dotenvy::dotenv();
    let _ = rustls::crypto::ring::default_provider().install_default();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "oxibill=info,tower_http=warn,sqlx=warn".into()),
        )
        .init();

    let cfg = config::Config::from_env()?;
    let db = PgPoolOptions::new().max_connections(20).connect(&cfg.database_url).await?;
    sqlx::migrate!("./migrations").run(&db).await?;

    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("migrate") => {
            println!("Migrations appliquées.");
            return Ok(());
        }
        Some("create-admin") => {
            let Some(email) = args.get(2) else {
                anyhow::bail!("usage: oxibill create-admin EMAIL [MOT_DE_PASSE|-]");
            };
            // Mot de passe : argument, sinon OXIBILL_ADMIN_PASSWORD, sinon entrée standard
            // (évite qu'il apparaisse dans la liste des processus).
            let pw = match args.get(3).map(String::as_str) {
                Some(p) if p != "-" => p.to_string(),
                _ => match std::env::var("OXIBILL_ADMIN_PASSWORD") {
                    Ok(p) if !p.is_empty() => p,
                    _ => {
                        let mut line = String::new();
                        std::io::stdin().read_line(&mut line)?;
                        line.trim_end_matches(['\r', '\n']).to_string()
                    }
                },
            };
            if pw.chars().count() < 10 {
                anyhow::bail!("Mot de passe trop court (10 caractères minimum).");
            }
            let hash = auth::hash_password(&pw)?;
            sqlx::query(
                "INSERT INTO users (email, password_hash, role, email_verified, first_name) VALUES ($1,$2,'admin',TRUE,'Admin') \
                 ON CONFLICT (email) DO UPDATE SET role='admin', password_hash=EXCLUDED.password_hash",
            )
            .bind(email.to_lowercase())
            .bind(hash)
            .execute(&db)
            .await?;
            println!("Administrateur {email} prêt.");
            return Ok(());
        }
        _ => {}
    }

    let theme_name = settings::get(&db, "theme").await.get("name").and_then(|v| v.as_str()).unwrap_or("default").to_string();
    let tera = theme::build_tera(&cfg.templates_dir, &cfg.themes_dir, &theme_name)?;
    std::fs::create_dir_all(&cfg.uploads_dir).ok();

    let state = AppState {
        db,
        cfg: Arc::new(cfg.clone()),
        tera: Arc::new(RwLock::new(tera)),
        http: modules::http_client(true),
    };

    billing::cron::spawn(state.clone());

    let dynamic = Router::new()
        .merge(site::auth_routes::router())
        .merge(site::router())
        .merge(client::router())
        .nest("/admin", admin::router())
        .merge(billing::routes::router())
        .merge(console::router())
        .route("/theme.css", get(theme::theme_css))
        .layer(middleware::from_fn_with_state(state.clone(), auth::session_middleware));

    let app = Router::new()
        .route("/health", get(health))
        .merge(dynamic)
        .nest_service("/static", ServeDir::new(&cfg.static_dir))
        // Fichiers envoyés (logo, favicon…) : jamais interprétés comme du HTML/JS actif.
        .nest_service(
            "/uploads",
            tower::ServiceBuilder::new()
                .layer(SetResponseHeaderLayer::overriding(
                    http::header::X_CONTENT_TYPE_OPTIONS,
                    http::HeaderValue::from_static("nosniff"),
                ))
                .layer(SetResponseHeaderLayer::overriding(
                    http::header::CONTENT_SECURITY_POLICY,
                    http::HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; sandbox"),
                ))
                .service(ServeDir::new(&cfg.uploads_dir)),
        )
        .layer(TraceLayer::new_for_http())
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(&cfg.bind).await?;
    tracing::info!("Oxibill démarré sur http://{}", cfg.bind);
    axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await?;
    Ok(())
}

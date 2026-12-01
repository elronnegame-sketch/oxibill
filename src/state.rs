use std::sync::Arc;

use sqlx::PgPool;
use tokio::sync::RwLock;

use crate::config::Config;

/// État partagé, cloné dans chaque handler (tout est derrière des Arc).
#[derive(Clone)]
pub struct AppState {
    pub db: PgPool,
    pub cfg: Arc<Config>,
    /// Moteur de templates. Rechargé à chaud quand le thème change (voir `theme::reload`).
    pub tera: Arc<RwLock<tera::Tera>>,
    /// Client HTTP partagé (vérification TLS active). Les modules qui ont `verify_tls=false`
    /// construisent le leur via `crate::modules::http_client(verify_tls)`.
    pub http: reqwest::Client,
}

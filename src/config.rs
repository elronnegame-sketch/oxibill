/// Configuration de démarrage (variables d'environnement / fichier .env).
/// Tout le reste (thème, paiements, mails...) est en base dans `settings` et éditable dans l'admin.
#[derive(Debug, Clone)]
pub struct Config {
    pub database_url: String,
    pub bind: String,
    /// URL publique, ex: https://billing.example.com (sert aux callbacks Stripe/PayPal, mails).
    pub app_url: String,
    /// Clé 32+ caractères pour chiffrer les secrets sensibles (mots de passe de services).
    pub app_key: String,
    pub templates_dir: String,
    pub themes_dir: String,
    pub static_dir: String,
    pub uploads_dir: String,
    pub secure_cookies: bool,
}

impl Config {
    pub fn from_env() -> anyhow::Result<Self> {
        let get = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_string());
        let app_url = get("APP_URL", "http://localhost:8080");
        Ok(Self {
            database_url: std::env::var("DATABASE_URL")
                .map_err(|_| anyhow::anyhow!("DATABASE_URL manquant"))?,
            bind: get("BIND", "0.0.0.0:8080"),
            secure_cookies: app_url.starts_with("https://"),
            app_url: app_url.trim_end_matches('/').to_string(),
            app_key: get("APP_KEY", "change-me-change-me-change-me-32"),
            templates_dir: get("TEMPLATES_DIR", "templates"),
            themes_dir: get("THEMES_DIR", "themes"),
            static_dir: get("STATIC_DIR", "static"),
            uploads_dir: get("UPLOADS_DIR", "uploads"),
        })
    }
}

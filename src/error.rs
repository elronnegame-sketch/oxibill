use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Redirect, Response};

pub type AppResult<T> = Result<T, AppError>;

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("Page introuvable")]
    NotFound,
    #[error("Accès refusé")]
    Forbidden,
    #[error("{0}")]
    BadRequest(String),
    /// Redirige (ex: vers /login quand la session manque).
    #[error("redirect")]
    Redirect(String),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    #[error(transparent)]
    Template(#[from] tera::Error),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl AppError {
    pub fn bad(msg: impl Into<String>) -> Self {
        AppError::BadRequest(msg.into())
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (code, msg) = match &self {
            AppError::Redirect(to) => return Redirect::to(to).into_response(),
            AppError::NotFound => (StatusCode::NOT_FOUND, self.to_string()),
            AppError::Db(sqlx::Error::RowNotFound) => (StatusCode::NOT_FOUND, "Page introuvable".into()),
            AppError::Forbidden => (StatusCode::FORBIDDEN, self.to_string()),
            AppError::BadRequest(m) => (StatusCode::BAD_REQUEST, m.clone()),
            other => {
                tracing::error!("erreur interne: {other:?}");
                (StatusCode::INTERNAL_SERVER_ERROR, "Erreur interne du serveur".into())
            }
        };
        let body = format!(
            "<!doctype html><html><head><meta charset=utf-8><title>{c}</title><link rel=stylesheet href=/static/css/app.css></head>\
             <body class=\"error-page\"><div class=\"card\" style=\"max-width:520px;margin:15vh auto;text-align:center\">\
             <h1>{c}</h1><p class=muted>{m}</p><a class=\"btn\" href=\"/\">Retour à l'accueil</a></div></body></html>",
            c = code.as_u16(),
            m = html_escape(&msg)
        );
        (code, Html(body)).into_response()
    }
}

pub fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

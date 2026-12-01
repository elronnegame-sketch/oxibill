use axum::Router;

use crate::state::AppState;

pub mod billing;
pub mod catalog;
pub mod dashboard;
pub mod ippools;
pub mod logs;
pub mod servers;
pub mod services;
pub mod settings;
pub mod theme;
pub mod tickets;
pub mod users;

pub fn router() -> Router<AppState> {
    Router::new()
        .merge(dashboard::router())
        .merge(users::router())
        .merge(servers::router())
        .merge(catalog::router())
        .merge(services::router())
        .merge(ippools::router())
        .merge(billing::router())
        .merge(tickets::router())
        .merge(settings::router())
        .merge(theme::router())
        .merge(logs::router())
}

use axum::Router;

use crate::state::AppState;

pub mod account;
pub mod billing;
pub mod services;
pub mod tickets;

pub fn router() -> Router<AppState> {
    Router::new()
        .merge(account::router())
        .merge(services::router())
        .merge(billing::router())
        .merge(tickets::router())
}

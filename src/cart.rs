//! Panier, stocké dans `sessions.data.cart`.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::auth::Ctx;
use crate::error::AppResult;
use crate::state::AppState;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CartItem {
    pub product_id: i64,
    pub cycle: String,
    #[serde(default)]
    pub template_id: Option<i64>,
    #[serde(default)]
    pub hostname: String,
    /// options configurables choisies : key -> valeur (cf. product_options.key)
    #[serde(default)]
    pub options: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Cart {
    #[serde(default)]
    pub items: Vec<CartItem>,
    #[serde(default)]
    pub coupon: Option<String>,
}

impl Cart {
    pub fn load(ctx: &Ctx) -> Cart {
        ctx.get_data("cart").and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default()
    }
    pub async fn save(&self, state: &AppState, ctx: &Ctx) -> AppResult<()> {
        ctx.set_data(state, "cart", serde_json::to_value(self).unwrap_or_default()).await
    }
}

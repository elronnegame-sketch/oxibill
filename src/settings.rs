//! Paramètres stockés en base (table `settings`, valeur JSON), avec cache mémoire.
//! Clés existantes : general, theme, payments, mail. Toute nouvelle clé est libre.
use std::collections::HashMap;

use once_cell::sync::Lazy;
use serde_json::{json, Value};
use sqlx::PgPool;
use tokio::sync::RwLock;

static CACHE: Lazy<RwLock<HashMap<String, Value>>> = Lazy::new(|| RwLock::new(HashMap::new()));

pub async fn get(db: &PgPool, key: &str) -> Value {
    if let Some(v) = CACHE.read().await.get(key) {
        return v.clone();
    }
    let v: Value = sqlx::query_scalar("SELECT value FROM settings WHERE key=$1")
        .bind(key)
        .fetch_optional(db)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({}));
    CACHE.write().await.insert(key.to_string(), v.clone());
    v
}

pub async fn set(db: &PgPool, key: &str, value: Value) -> anyhow::Result<()> {
    sqlx::query("INSERT INTO settings (key, value) VALUES ($1,$2) ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value")
        .bind(key)
        .bind(&value)
        .execute(db)
        .await?;
    CACHE.write().await.insert(key.to_string(), value);
    Ok(())
}

/// Fusionne un objet JSON dans la valeur existante (mise à jour partielle).
pub async fn merge(db: &PgPool, key: &str, patch: Value) -> anyhow::Result<Value> {
    let mut cur = get(db, key).await;
    if let (Some(c), Some(p)) = (cur.as_object_mut(), patch.as_object()) {
        for (k, v) in p {
            c.insert(k.clone(), v.clone());
        }
    } else {
        cur = patch;
    }
    set(db, key, cur.clone()).await?;
    Ok(cur)
}

pub async fn general_str(db: &PgPool, field: &str, default: &str) -> String {
    get(db, "general").await.get(field).and_then(|v| v.as_str()).unwrap_or(default).to_string()
}

pub async fn general_i64(db: &PgPool, field: &str, default: i64) -> i64 {
    let g = get(db, "general").await;
    crate::models::cfg_i64(&g, field).unwrap_or(default)
}

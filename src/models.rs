//! Modèles partagés (une struct = une ligne de table, `SELECT *` compatible).
use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::FromRow;

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct User {
    pub id: i64,
    pub email: String,
    #[serde(skip_serializing)]
    pub password_hash: String,
    pub first_name: String,
    pub last_name: String,
    pub company: String,
    pub address: String,
    pub city: String,
    pub zip: String,
    pub country: String,
    pub phone: String,
    pub vat_number: String,
    pub role: String,
    pub credit: Decimal,
    #[serde(skip_serializing)]
    pub totp_secret: Option<String>,
    pub email_verified: bool,
    pub locked: bool,
    pub language: String,
    pub notes: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl User {
    pub fn is_admin(&self) -> bool {
        self.role == "admin"
    }
    pub fn full_name(&self) -> String {
        let n = format!("{} {}", self.first_name, self.last_name).trim().to_string();
        if n.is_empty() { self.email.clone() } else { n }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Server {
    pub id: i64,
    pub name: String,
    pub kind: String,
    pub hostname: String,
    pub port: i32,
    pub username: String,
    #[serde(skip_serializing)]
    pub secret: String,
    #[serde(skip_serializing)]
    pub secret2: String,
    pub verify_tls: bool,
    pub config: Value,
    pub max_services: Option<i32>,
    pub active: bool,
    pub created_at: DateTime<Utc>,
}

impl Server {
    /// https://hostname:port (sans slash final)
    pub fn base_url(&self) -> String {
        let h = self.hostname.trim_end_matches('/');
        if h.starts_with("http://") || h.starts_with("https://") {
            if self.port == 443 || self.port == 80 || self.port == 0 { h.to_string() } else { format!("{h}:{}", self.port) }
        } else if self.port == 443 || self.port == 0 {
            format!("https://{h}")
        } else {
            format!("https://{h}:{}", self.port)
        }
    }
    pub fn cfg_str(&self, key: &str) -> Option<String> {
        cfg_str(&self.config, key)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct OsTemplate {
    pub id: i64,
    pub server_id: i64,
    pub name: String,
    pub external_ref: String,
    pub family: String,
    pub config: Value,
    pub visible: bool,
    pub sort: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct IpPool {
    pub id: i64,
    pub name: String,
    pub server_id: Option<i64>,
    pub family: i32,
    pub cidr: String,
    pub gateway: String,
    pub dns: String,
    pub vlan: Option<i32>,
    pub bridge: String,
    pub mac_prefix: String,
    pub notes: String,
    pub created_at: DateTime<Utc>,
}

impl IpPool {
    pub fn prefix_len(&self) -> u8 {
        self.cidr.split('/').nth(1).and_then(|p| p.parse().ok()).unwrap_or(if self.family == 6 { 64 } else { 24 })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct IpAddress {
    pub id: i64,
    pub pool_id: i64,
    pub address: String,
    pub status: String,
    pub service_id: Option<i64>,
    pub is_primary: bool,
    pub mac: String,
    pub rdns: String,
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Category {
    pub id: i64,
    pub slug: String,
    pub name: String,
    pub description: String,
    pub icon: String,
    pub sort: i32,
    pub visible: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Product {
    pub id: i64,
    pub category_id: Option<i64>,
    pub slug: String,
    pub name: String,
    pub description: String,
    pub features: Value,
    pub module: String,
    pub server_id: Option<i64>,
    pub module_config: Value,
    pub ip_pool_id: Option<i64>,
    pub ip_pool6_id: Option<i64>,
    pub ipv4_count: i32,
    pub ipv6_count: i32,
    pub stock: Option<i32>,
    pub setup_fee: Decimal,
    pub allow_template_choice: bool,
    pub visible: bool,
    pub sort: i32,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ProductPrice {
    pub id: i64,
    pub product_id: i64,
    pub cycle: String,
    pub price: Decimal,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ProductOption {
    pub id: i64,
    pub product_id: i64,
    pub name: String,
    pub key: String,
    pub kind: String,
    pub choices: Value,
    pub unit_price: Decimal,
    pub min_value: Option<i32>,
    pub max_value: Option<i32>,
    pub required: bool,
    pub sort: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Service {
    pub id: i64,
    pub user_id: i64,
    pub order_id: Option<i64>,
    pub product_id: Option<i64>,
    pub server_id: Option<i64>,
    pub status: String,
    pub label: String,
    pub hostname: String,
    pub billing_cycle: String,
    pub price: Decimal,
    pub next_due: Option<NaiveDate>,
    pub external_id: Option<String>,
    pub external_ref: Option<String>,
    pub template_id: Option<i64>,
    pub options: Value,
    #[serde(skip_serializing)]
    pub credentials: Value,
    pub suspend_reason: String,
    pub last_error: String,
    pub cancel_requested: bool,
    pub cancel_reason: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Invoice {
    pub id: i64,
    pub user_id: i64,
    pub number: String,
    pub status: String,
    pub subtotal: Decimal,
    pub tax_rate: Decimal,
    pub tax: Decimal,
    pub credit_applied: Decimal,
    pub total: Decimal,
    pub currency: String,
    pub due_date: NaiveDate,
    pub paid_at: Option<DateTime<Utc>>,
    pub notes: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct InvoiceItem {
    pub id: i64,
    pub invoice_id: i64,
    pub service_id: Option<i64>,
    pub kind: String,
    pub description: String,
    pub amount: Decimal,
    pub period_start: Option<NaiveDate>,
    pub period_end: Option<NaiveDate>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Ticket {
    pub id: i64,
    pub user_id: i64,
    pub service_id: Option<i64>,
    pub subject: String,
    pub department: String,
    pub priority: String,
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct TicketMessage {
    pub id: i64,
    pub ticket_id: i64,
    pub user_id: Option<i64>,
    pub is_staff: bool,
    pub body: String,
    pub created_at: DateTime<Utc>,
}

pub fn cfg_str(v: &Value, key: &str) -> Option<String> {
    match v.get(key)? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

pub fn cfg_i64(v: &Value, key: &str) -> Option<i64> {
    match v.get(key)? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

pub fn cfg_bool(v: &Value, key: &str) -> bool {
    match v.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => matches!(s.as_str(), "1" | "true" | "on" | "yes"),
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        _ => false,
    }
}

/// Mois couverts par un cycle de facturation (0 = paiement unique).
pub fn cycle_months(cycle: &str) -> u32 {
    match cycle {
        "monthly" => 1,
        "quarterly" => 3,
        "semiannually" => 6,
        "annually" => 12,
        "biennially" => 24,
        _ => 0,
    }
}

pub fn cycle_label(cycle: &str) -> &'static str {
    match cycle {
        "monthly" => "Mensuel",
        "quarterly" => "Trimestriel",
        "semiannually" => "Semestriel",
        "annually" => "Annuel",
        "biennially" => "Biennal",
        "onetime" => "Paiement unique",
        _ => "—",
    }
}

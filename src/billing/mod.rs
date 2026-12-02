//! Facturation (agent billing). API publique utilisée par les autres parties :
//! - `quote_cart` : calcule le panier (site / checkout)
//! - `checkout` : crée commande + services (pending) + facture à partir du panier
//! - `mark_invoice_paid` : enregistre un paiement, active/renouvelle les services (appelle provisioning)
//! - `apply_credit` : paye une facture avec le crédit du compte
//! - `cron::spawn` : tâches périodiques (factures de renouvellement, relances, suspensions, résiliations)
//!
//! Conventions :
//! - `invoices.subtotal` = somme des lignes HT (remises négatives incluses), `tax` = TVA, `total` = TTC.
//! - Le reste à payer = `total` − somme des transactions `completed` de la facture.
//! - `credit_applied` = part réglée avec le crédit du compte (informatif).
use chrono::{Datelike, NaiveDate};
use rust_decimal::Decimal;
use serde::Serialize;
use serde_json::{json, Value};
use sqlx::{FromRow, PgConnection};

use crate::cart::Cart;
use crate::models::{cycle_label, cycle_months, Invoice, InvoiceItem, Product, ProductOption, Service, User};
use crate::state::AppState;

pub mod calc;
pub mod cron;
pub mod gateways;
pub mod routes;
#[cfg(test)]
mod tests;

pub use calc::{fmt_money, round2};

/// Motif de suspension utilisé pour les impayés (réactivation automatique au paiement).
pub const SUSPEND_REASON_UNPAID: &str = "Facture impayée";

#[derive(Debug, Clone, Default, Serialize)]
pub struct QuoteLine {
    pub index: usize,
    pub product_id: i64,
    pub product_name: String,
    pub cycle: String,
    pub hostname: String,
    pub template_name: Option<String>,
    /// lignes détaillées : (libellé, montant)
    pub details: Vec<(String, Decimal)>,
    pub recurring: Decimal,
    pub setup_fee: Decimal,
    pub due_today: Decimal,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct CartQuote {
    pub lines: Vec<QuoteLine>,
    pub coupon: Option<String>,
    pub coupon_error: Option<String>,
    pub discount: Decimal,
    pub subtotal: Decimal,
    pub tax_rate: Decimal,
    pub tax: Decimal,
    pub total: Decimal,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize, FromRow)]
pub struct Coupon {
    pub id: i64,
    pub code: String,
    pub kind: String,
    pub value: Decimal,
    pub recurring: bool,
    pub max_uses: Option<i32>,
    pub uses: i32,
    pub product_ids: Value,
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
    pub active: bool,
}

impl Coupon {
    pub fn product_list(&self) -> Vec<i64> {
        self.product_ids
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok()))).collect())
            .unwrap_or_default()
    }
    pub fn applies_to(&self, product_id: i64) -> bool {
        let l = self.product_list();
        l.is_empty() || l.contains(&product_id)
    }
    /// Vérifie que le coupon est utilisable maintenant (actif, non expiré, quota).
    pub fn check_usable(&self, now: chrono::DateTime<chrono::Utc>) -> Result<(), String> {
        if !self.active {
            return Err("Ce code promo n'est plus actif.".into());
        }
        if self.expires_at.map(|e| e <= now).unwrap_or(false) {
            return Err("Ce code promo a expiré.".into());
        }
        if self.max_uses.map(|m| self.uses >= m).unwrap_or(false) {
            return Err("Ce code promo a atteint son nombre maximal d'utilisations.".into());
        }
        Ok(())
    }
}

/// Date du jour (fuseau du serveur).
pub fn today() -> NaiveDate {
    chrono::Local::now().date_naive()
}

/// Taux de TVA configuré (`general.tax_rate`).
pub async fn tax_rate(state: &AppState) -> Decimal {
    let g = crate::settings::get(&state.db, "general").await;
    calc::json_decimal(g.get("tax_rate")).max(Decimal::ZERO)
}

pub async fn currency(state: &AppState) -> (String, String) {
    let g = crate::settings::get(&state.db, "general").await;
    (
        g.get("currency").and_then(|v| v.as_str()).unwrap_or("EUR").to_string(),
        g.get("currency_symbol").and_then(|v| v.as_str()).unwrap_or("€").to_string(),
    )
}

// ---------------------------------------------------------------------------------------------
// Devis du panier
// ---------------------------------------------------------------------------------------------

/// Détail interne d'une ligne (utilisé par checkout).
#[derive(Debug, Clone)]
pub(crate) struct LineCalc {
    pub product: Product,
    pub cycle: String,
    pub hostname: String,
    pub template_id: Option<i64>,
    pub options: Value,
    pub option_labels: Vec<String>,
    pub recurring_gross: Decimal,
    pub recurring_net: Decimal,
    pub setup: Decimal,
    pub discount: Decimal,
}

async fn compute_quote(state: &AppState, cart: &Cart) -> anyhow::Result<(CartQuote, Vec<LineCalc>, Option<Coupon>)> {
    let rate = tax_rate(state).await;
    let mut quote = CartQuote { tax_rate: rate, ..Default::default() };
    let mut calcs = Vec::new();

    // Coupon
    let mut coupon: Option<Coupon> = None;
    if let Some(code) = cart.coupon.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
        let c = sqlx::query_as::<_, Coupon>("SELECT * FROM coupons WHERE lower(code) = lower($1)")
            .bind(code)
            .fetch_optional(&state.db)
            .await?;
        match c {
            None => quote.coupon_error = Some("Code promo inconnu.".into()),
            Some(c) => match c.check_usable(chrono::Utc::now()) {
                Ok(()) => coupon = Some(c),
                Err(e) => quote.coupon_error = Some(e),
            },
        }
    }

    let mut per_product: std::collections::HashMap<i64, i32> = Default::default();
    for (index, item) in cart.items.iter().enumerate() {
        let product = sqlx::query_as::<_, Product>("SELECT * FROM products WHERE id=$1")
            .bind(item.product_id)
            .fetch_optional(&state.db)
            .await?
            .filter(|p| p.visible)
            .ok_or_else(|| anyhow::anyhow!("Un produit de votre panier n'est plus disponible."))?;
        let price: Option<Decimal> = sqlx::query_scalar("SELECT price FROM product_prices WHERE product_id=$1 AND cycle=$2")
            .bind(product.id)
            .bind(&item.cycle)
            .fetch_optional(&state.db)
            .await?;
        let Some(base_price) = price else {
            anyhow::bail!("Le cycle de facturation choisi n'est pas disponible pour « {} ».", product.name);
        };
        let count = per_product.entry(product.id).or_default();
        *count += 1;
        if let Some(stock) = product.stock {
            if *count > stock {
                anyhow::bail!("« {} » est en rupture de stock.", product.name);
            }
        }

        // Règle de prix (identique à l'affichage JS du site) : les prix des options configurables
        // (`choices[].price`, `unit_price × quantité`, checkbox) sont MENSUELS et multipliés par
        // `cycle_months(cycle)` ; pour `onetime` on multiplie par 1 (voir `calc::price_option`).
        // Les frais d'installation (`setup_fee`) ne sont jamais multipliés.
        let months = cycle_months(&item.cycle);
        let mut details = vec![(format!("{} ({})", product.name, cycle_label(&item.cycle)), round2(base_price))];
        let mut recurring = round2(base_price);
        let mut opts_json = serde_json::Map::new();
        let mut labels = vec![];
        let options = sqlx::query_as::<_, ProductOption>("SELECT * FROM product_options WHERE product_id=$1 ORDER BY sort, id")
            .bind(product.id)
            .fetch_all(&state.db)
            .await?;
        for o in &options {
            let p = calc::price_option(o, item.options.get(&o.key).map(String::as_str), months).map_err(|e| anyhow::anyhow!(e))?;
            if let Some(v) = p.value {
                opts_json.insert(o.key.clone(), Value::String(v));
            }
            if !p.label.is_empty() {
                labels.push(p.label.clone());
                details.push((p.label, p.price));
            }
            recurring += p.price;
        }

        let mut template_name = None;
        let mut template_id = None;
        if let (Some(tid), true) = (item.template_id, product.allow_template_choice) {
            let row: Option<(String, i64)> =
                sqlx::query_as("SELECT name, server_id FROM os_templates WHERE id=$1 AND visible")
                    .bind(tid)
                    .fetch_optional(&state.db)
                    .await?;
            match row {
                Some((name, sid)) if product.server_id.map(|p| p == sid).unwrap_or(true) => {
                    template_name = Some(name);
                    template_id = Some(tid);
                }
                _ => anyhow::bail!("Le système choisi pour « {} » n'est pas disponible.", product.name),
            }
        }

        let setup = round2(product.setup_fee.max(Decimal::ZERO));
        if setup > Decimal::ZERO {
            details.push(("Frais d'installation".into(), setup));
        }
        let recurring = round2(recurring);

        // Remise
        let mut discount = Decimal::ZERO;
        let mut recurring_net = recurring;
        // Règle des coupons :
        // - `percent` : la remise s'applique à chaque ligne éligible (récurrent + installation) ;
        // - `fixed` : le montant est accordé UNE SEULE FOIS par commande, réparti dans l'ordre du
        //   panier sur les lignes éligibles sans jamais dépasser leur montant (voir plus bas) ;
        // - coupon récurrent (`recurring`) : le prix récurrent de CHAQUE service éligible est
        //   remisé à chaque renouvellement (pourcentage, ou montant fixe borné au prix récurrent).
        //   Un montant fixe récurrent est donc une remise « par service et par période ».
        if let Some(c) = &coupon {
            if c.applies_to(product.id) {
                if c.kind != "fixed" {
                    discount = calc::coupon_discount(&c.kind, c.value, recurring + setup);
                }
                if c.recurring {
                    recurring_net = recurring - calc::coupon_discount(&c.kind, c.value, recurring);
                }
            }
        }

        let hostname: String = item.hostname.trim().chars().take(253).collect();
        quote.lines.push(QuoteLine {
            index,
            product_id: product.id,
            product_name: product.name.clone(),
            cycle: item.cycle.clone(),
            hostname: hostname.clone(),
            template_name,
            details,
            recurring,
            setup_fee: setup,
            due_today: recurring + setup,
        });
        calcs.push(LineCalc {
            product,
            cycle: item.cycle.clone(),
            hostname,
            template_id,
            options: Value::Object(opts_json),
            option_labels: labels,
            recurring_gross: recurring,
            recurring_net: round2(recurring_net.max(Decimal::ZERO)),
            setup,
            discount,
        });
    }

    if let Some(c) = &coupon {
        if !calcs.is_empty() && !calcs.iter().any(|l| c.applies_to(l.product.id)) {
            quote.coupon_error = Some("Ce code promo ne s'applique à aucun produit de votre panier.".into());
            coupon = None;
            for l in calcs.iter_mut() {
                l.discount = Decimal::ZERO;
                l.recurring_net = l.recurring_gross;
            }
        }
    }
    if let Some(c) = coupon.as_ref().filter(|c| c.kind == "fixed") {
        let mut remaining = round2(c.value.max(Decimal::ZERO));
        for l in calcs.iter_mut().filter(|l| c.applies_to(l.product.id)) {
            let d = remaining.min(l.recurring_gross + l.setup).max(Decimal::ZERO);
            l.discount = d;
            remaining -= d;
        }
    }
    quote.coupon = coupon.as_ref().map(|c| c.code.clone());
    quote.discount = round2(calcs.iter().map(|l| l.discount).sum());
    let gross: Decimal = quote.lines.iter().map(|l| l.due_today).sum();
    quote.subtotal = round2(gross - quote.discount);
    quote.tax = calc::tax_amount(quote.subtotal, rate);
    quote.total = round2(quote.subtotal + quote.tax);
    Ok((quote, calcs, coupon))
}

/// Calcule le devis du panier (prix, options, frais d'installation, coupon, TVA).
/// `subtotal` est le montant HT après remise. Un produit invisible ou sans prix pour le cycle
/// choisi renvoie une erreur (message affichable au client). Un coupon invalide ne fait pas
/// échouer le devis : il est signalé dans `coupon_error`.
pub async fn quote_cart(state: &AppState, cart: &Cart) -> anyhow::Result<CartQuote> {
    Ok(compute_quote(state, cart).await?.0)
}

// ---------------------------------------------------------------------------------------------
// Factures
// ---------------------------------------------------------------------------------------------

/// Ligne de facture à créer.
#[derive(Debug, Clone)]
pub struct NewItem {
    pub service_id: Option<i64>,
    pub kind: String,
    pub description: String,
    pub amount: Decimal,
    pub period_start: Option<NaiveDate>,
    pub period_end: Option<NaiveDate>,
}

impl NewItem {
    pub fn simple(kind: &str, description: impl Into<String>, amount: Decimal) -> Self {
        NewItem { service_id: None, kind: kind.into(), description: description.into(), amount: round2(amount), period_start: None, period_end: None }
    }
}

/// Numéro suivant : `prefix + année + "-" + séquence sur 4 chiffres` (ex. INV-2026-0001).
/// Doit être appelé dans une transaction (verrou consultatif de transaction).
pub async fn next_invoice_number(conn: &mut PgConnection, prefix: &str) -> anyhow::Result<String> {
    sqlx::query("SELECT pg_advisory_xact_lock(74210001)").execute(&mut *conn).await?;
    let year = chrono::Local::now().format("%Y").to_string();
    let base = format!("{prefix}{year}-");
    let like = format!("{}%", base.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"));
    let rows: Vec<String> = sqlx::query_scalar("SELECT number FROM invoices WHERE number LIKE $1")
        .bind(&like)
        .fetch_all(&mut *conn)
        .await?;
    let max = rows
        .iter()
        .filter_map(|n| n.strip_prefix(&base).and_then(|s| s.parse::<u64>().ok()))
        .max()
        .unwrap_or(0);
    Ok(format!("{base}{:04}", max + 1))
}

/// Crée une facture `unpaid` avec ses lignes et retourne son id.
pub async fn create_invoice(
    conn: &mut PgConnection,
    state: &AppState,
    user_id: i64,
    items: &[NewItem],
    due_date: NaiveDate,
    notes: &str,
    rate: Decimal,
) -> anyhow::Result<i64> {
    let prefix = crate::settings::general_str(&state.db, "invoice_prefix", "INV-").await;
    let (cur, _) = currency(state).await;
    let number = next_invoice_number(conn, &prefix).await?;
    let subtotal = round2(items.iter().map(|i| i.amount).sum());
    let tax = calc::tax_amount(subtotal, rate);
    let total = round2((subtotal + tax).max(Decimal::ZERO));
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO invoices (user_id, number, status, subtotal, tax_rate, tax, total, currency, due_date, notes) \
         VALUES ($1,$2,'unpaid',$3,$4,$5,$6,$7,$8,$9) RETURNING id",
    )
    .bind(user_id)
    .bind(&number)
    .bind(subtotal)
    .bind(rate)
    .bind(tax)
    .bind(total)
    .bind(cur)
    .bind(due_date)
    .bind(notes)
    .fetch_one(&mut *conn)
    .await?;
    for it in items {
        sqlx::query(
            "INSERT INTO invoice_items (invoice_id, service_id, kind, description, amount, period_start, period_end) VALUES ($1,$2,$3,$4,$5,$6,$7)",
        )
        .bind(id)
        .bind(it.service_id)
        .bind(&it.kind)
        .bind(&it.description)
        .bind(round2(it.amount))
        .bind(it.period_start)
        .bind(it.period_end)
        .execute(&mut *conn)
        .await?;
    }
    Ok(id)
}

/// Recalcule sous-total / TVA / total à partir des lignes (après édition admin).
pub async fn recalc_invoice(conn: &mut PgConnection, invoice_id: i64) -> anyhow::Result<()> {
    let (rate,): (Decimal,) = sqlx::query_as("SELECT tax_rate FROM invoices WHERE id=$1").bind(invoice_id).fetch_one(&mut *conn).await?;
    let sub: Option<Decimal> = sqlx::query_scalar("SELECT SUM(amount) FROM invoice_items WHERE invoice_id=$1")
        .bind(invoice_id)
        .fetch_one(&mut *conn)
        .await?;
    let sub = round2(sub.unwrap_or_default());
    let tax = calc::tax_amount(sub, rate);
    sqlx::query("UPDATE invoices SET subtotal=$2, tax=$3, total=$4 WHERE id=$1")
        .bind(invoice_id)
        .bind(sub)
        .bind(tax)
        .bind(round2((sub + tax).max(Decimal::ZERO)))
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Somme nette encaissée sur la facture (paiements `completed` moins remboursements `refunded`, négatifs).
pub async fn invoice_paid_amount(conn: &mut PgConnection, invoice_id: i64) -> anyhow::Result<Decimal> {
    let s: Option<Decimal> =
        sqlx::query_scalar("SELECT SUM(amount) FROM transactions WHERE invoice_id=$1 AND status IN ('completed','refunded')")
            .bind(invoice_id)
            .fetch_one(&mut *conn)
            .await?;
    Ok(round2(s.unwrap_or_default()))
}

/// Reste à payer (jamais négatif).
pub async fn invoice_balance(state: &AppState, inv: &Invoice) -> Decimal {
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(_) => return inv.total,
    };
    let paid = invoice_paid_amount(&mut conn, inv.id).await.unwrap_or_default();
    round2((inv.total - paid).max(Decimal::ZERO))
}

/// Mouvement de crédit (positif = ajout). Échoue si le solde deviendrait négatif. Retourne le nouveau solde.
pub async fn adjust_credit(
    conn: &mut PgConnection,
    user_id: i64,
    amount: Decimal,
    reason: &str,
    invoice_id: Option<i64>,
    admin_id: Option<i64>,
) -> anyhow::Result<Decimal> {
    let amount = round2(amount);
    let bal: Option<Decimal> = sqlx::query_scalar("UPDATE users SET credit = credit + $2, updated_at = now() WHERE id=$1 RETURNING credit")
        .bind(user_id)
        .bind(amount)
        .fetch_optional(&mut *conn)
        .await?;
    let bal = bal.ok_or_else(|| anyhow::anyhow!("Client introuvable."))?;
    if bal < Decimal::ZERO {
        anyhow::bail!("Solde de crédit insuffisant.");
    }
    sqlx::query("INSERT INTO credit_log (user_id, amount, balance_after, reason, invoice_id, admin_id) VALUES ($1,$2,$3,$4,$5,$6)")
        .bind(user_id)
        .bind(amount)
        .bind(bal)
        .bind(reason)
        .bind(invoice_id)
        .bind(admin_id)
        .execute(&mut *conn)
        .await?;
    Ok(bal)
}

// ---------------------------------------------------------------------------------------------
// Commande
// ---------------------------------------------------------------------------------------------

/// Crée la commande, les services (status=pending) et la facture. Retourne (order_id, invoice_id).
/// Si la facture est à 0 elle est marquée payée immédiatement (ce qui lance le provisioning).
pub async fn checkout(state: &AppState, user_id: i64, cart: &Cart, ip: &str) -> anyhow::Result<(i64, i64)> {
    let (quote, lines, coupon) = compute_quote(state, cart).await?;
    if lines.is_empty() {
        anyhow::bail!("Votre panier est vide.");
    }
    if let Some(e) = &quote.coupon_error {
        anyhow::bail!("{e} Retirez-le du panier pour continuer.");
    }
    let today = today();
    let mut tx = state.db.begin().await?;

    if let Some(c) = &coupon {
        let locked = sqlx::query_as::<_, Coupon>("SELECT * FROM coupons WHERE id=$1 FOR UPDATE")
            .bind(c.id)
            .fetch_one(&mut *tx)
            .await?;
        locked.check_usable(chrono::Utc::now()).map_err(|e| anyhow::anyhow!(e))?;
        sqlx::query("UPDATE coupons SET uses = uses + 1 WHERE id=$1").bind(c.id).execute(&mut *tx).await?;
    }
    for l in &lines {
        if l.product.stock.is_some() {
            let r = sqlx::query("UPDATE products SET stock = stock - 1 WHERE id=$1 AND stock > 0")
                .bind(l.product.id)
                .execute(&mut *tx)
                .await?;
            if r.rows_affected() == 0 {
                anyhow::bail!("« {} » est en rupture de stock.", l.product.name);
            }
        }
    }

    let order_id: i64 = sqlx::query_scalar("INSERT INTO orders (user_id, status, coupon_id, total, ip) VALUES ($1,'pending',$2,$3,$4) RETURNING id")
        .bind(user_id)
        .bind(coupon.as_ref().map(|c| c.id))
        .bind(quote.total)
        .bind(ip)
        .fetch_one(&mut *tx)
        .await?;

    let mut items = Vec::new();
    for l in &lines {
        let service_id: i64 = sqlx::query_scalar(
            "INSERT INTO services (user_id, order_id, product_id, server_id, status, label, hostname, billing_cycle, price, template_id, options) \
             VALUES ($1,$2,$3,$4,'pending',$5,$6,$7,$8,$9,$10) RETURNING id",
        )
        .bind(user_id)
        .bind(order_id)
        .bind(l.product.id)
        .bind(l.product.server_id)
        .bind(&l.product.name)
        .bind(&l.hostname)
        .bind(&l.cycle)
        .bind(l.recurring_net)
        .bind(l.template_id)
        .bind(&l.options)
        .fetch_one(&mut *tx)
        .await?;

        let period_end = calc::add_cycle(today, &l.cycle);
        let mut desc = format!("{} ({})", l.product.name, cycle_label(&l.cycle));
        if !l.hostname.is_empty() {
            desc.push_str(&format!(" — {}", l.hostname));
        }
        if !l.option_labels.is_empty() {
            desc.push_str(&format!(" · {}", l.option_labels.join(", ")));
        }
        if let Some(end) = period_end {
            desc.push_str(&format!(" · du {} au {}", today.format("%d/%m/%Y"), end.format("%d/%m/%Y")));
        }
        items.push(NewItem {
            service_id: Some(service_id),
            kind: "service".into(),
            description: desc,
            amount: l.recurring_gross,
            period_start: period_end.map(|_| today),
            period_end,
        });
        if l.setup > Decimal::ZERO {
            items.push(NewItem {
                service_id: Some(service_id),
                kind: "setup".into(),
                description: format!("Frais d'installation — {}", l.product.name),
                amount: l.setup,
                period_start: None,
                period_end: None,
            });
        }
        if l.discount > Decimal::ZERO {
            let code = coupon.as_ref().map(|c| c.code.as_str()).unwrap_or("");
            items.push(NewItem {
                service_id: Some(service_id),
                kind: "discount".into(),
                description: format!("Remise {code} — {}", l.product.name),
                amount: -l.discount,
                period_start: None,
                period_end: None,
            });
        }
    }

    let invoice_id = create_invoice(&mut tx, state, user_id, &items, today, "", quote.tax_rate).await?;
    tx.commit().await?;

    crate::auth::log_activity(state, Some(user_id), "order.created", json!({"order_id": order_id, "invoice_id": invoice_id}), ip).await;

    let total: Decimal = sqlx::query_scalar("SELECT total FROM invoices WHERE id=$1").bind(invoice_id).fetch_one(&state.db).await?;
    if total <= Decimal::ZERO {
        mark_invoice_paid(state, invoice_id, "manual", "", Decimal::ZERO).await?;
    } else {
        send_invoice_email(state, invoice_id, "invoice_created", json!({})).await;
    }
    Ok((order_id, invoice_id))
}

// ---------------------------------------------------------------------------------------------
// Paiements
// ---------------------------------------------------------------------------------------------

/// Effets à appliquer après validation de la transaction SQL d'un paiement.
#[derive(Debug, Default)]
pub(crate) struct PaidEffects {
    pub invoice_id: i64,
    pub user_id: i64,
    pub just_paid: bool,
    pub total: Decimal,
    pub to_provision: Vec<i64>,
    pub to_unsuspend: Vec<i64>,
    pub credit_added: Decimal,
    pub credit_balance: Decimal,
}

/// Enregistre un paiement dans une transaction SQL. `None` si déjà enregistré (idempotence).
pub(crate) async fn record_payment(
    conn: &mut PgConnection,
    invoice_id: i64,
    gateway: &str,
    external_id: &str,
    amount: Decimal,
    raw: Value,
    require_open: bool,
) -> anyhow::Result<Option<PaidEffects>> {
    let amount = round2(amount);
    if amount < Decimal::ZERO {
        anyhow::bail!("Montant de paiement invalide.");
    }
    let inv = sqlx::query_as::<_, Invoice>("SELECT * FROM invoices WHERE id=$1 FOR UPDATE")
        .bind(invoice_id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Facture {invoice_id} introuvable."))?;
    if !external_id.is_empty() {
        let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM transactions WHERE gateway=$1 AND external_id=$2")
            .bind(gateway)
            .bind(external_id)
            .fetch_optional(&mut *conn)
            .await?;
        if exists.is_some() {
            return Ok(None);
        }
    }
    // Saisie manuelle / crédit : la facture doit encore être ouverte (vérifié sous verrou, ce qui
    // neutralise un double clic qui transformerait le second paiement en crédit).
    if require_open && inv.status != "unpaid" && inv.status != "draft" {
        anyhow::bail!("Cette facture n'est plus en attente de paiement.");
    }
    sqlx::query(
        "INSERT INTO transactions (user_id, invoice_id, gateway, external_id, amount, currency, status, raw) VALUES ($1,$2,$3,$4,$5,$6,'completed',$7)",
    )
    .bind(inv.user_id)
    .bind(inv.id)
    .bind(gateway)
    .bind(external_id)
    .bind(amount)
    .bind(&inv.currency)
    .bind(raw)
    .execute(&mut *conn)
    .await?;
    if gateway == "credit" {
        sqlx::query("UPDATE invoices SET credit_applied = credit_applied + $2 WHERE id=$1")
            .bind(inv.id)
            .bind(amount)
            .execute(&mut *conn)
            .await?;
    }

    let mut fx = PaidEffects { invoice_id: inv.id, user_id: inv.user_id, total: inv.total, ..Default::default() };

    if inv.status != "unpaid" && inv.status != "draft" {
        // Paiement reçu sur une facture déjà réglée / annulée : on le conserve en crédit.
        if amount > Decimal::ZERO {
            fx.credit_balance = adjust_credit(
                conn,
                inv.user_id,
                amount,
                &format!("Paiement excédentaire sur la facture {}", inv.number),
                Some(inv.id),
                None,
            )
            .await?;
            fx.credit_added = amount;
        }
        return Ok(Some(fx));
    }

    let paid = invoice_paid_amount(conn, inv.id).await?;
    if paid < inv.total {
        return Ok(Some(fx));
    }

    // Facture soldée
    fx.just_paid = true;
    sqlx::query("UPDATE invoices SET status='paid', paid_at=now() WHERE id=$1").bind(inv.id).execute(&mut *conn).await?;
    let excess = round2(paid - inv.total).min(amount);
    if excess > Decimal::ZERO {
        fx.credit_balance = adjust_credit(conn, inv.user_id, excess, &format!("Trop-perçu sur la facture {}", inv.number), Some(inv.id), None).await?;
    }

    let today = today();
    let items = sqlx::query_as::<_, InvoiceItem>("SELECT * FROM invoice_items WHERE invoice_id=$1 ORDER BY id")
        .bind(inv.id)
        .fetch_all(&mut *conn)
        .await?;
    let mut service_ids = vec![];
    for it in &items {
        match it.kind.as_str() {
            "credit" if it.amount > Decimal::ZERO => {
                fx.credit_balance = adjust_credit(
                    conn,
                    inv.user_id,
                    it.amount,
                    &format!("Ajout de fonds (facture {})", inv.number),
                    Some(inv.id),
                    None,
                )
                .await?;
                fx.credit_added += it.amount;
            }
            "service" | "renewal" => {
                let Some(sid) = it.service_id else { continue };
                if service_ids.contains(&sid) {
                    continue;
                }
                service_ids.push(sid);
                let Some(svc) = sqlx::query_as::<_, Service>("SELECT * FROM services WHERE id=$1 FOR UPDATE")
                    .bind(sid)
                    .fetch_optional(&mut *conn)
                    .await?
                else {
                    continue;
                };
                let months = cycle_months(&svc.billing_cycle);
                let anchor: Option<i16> = sqlx::query_scalar("SELECT billing_day FROM services WHERE id=$1")
                    .bind(sid)
                    .fetch_one(&mut *conn)
                    .await?;
                let anchor = anchor.and_then(|a| u32::try_from(a).ok());
                match svc.status.as_str() {
                    "pending" => {
                        if svc.next_due.is_none() && months > 0 {
                            sqlx::query("UPDATE services SET next_due=$2, billing_day=$3, updated_at=now() WHERE id=$1")
                                .bind(sid)
                                .bind(calc::add_months(today, months))
                                .bind(today.day() as i16)
                                .execute(&mut *conn)
                                .await?;
                        }
                        fx.to_provision.push(sid);
                    }
                    "terminated" | "cancelled" => {}
                    _ => {
                        if months > 0 {
                            let new_due = match (it.period_start, it.period_end, svc.next_due) {
                                // facture de renouvellement couvrant exactement la période due
                                (Some(ps), Some(pe), Some(nd)) if ps == nd => pe,
                                (_, Some(pe), Some(nd)) if pe <= nd => nd, // période déjà couverte
                                (_, _, Some(nd)) => calc::add_months_anchored(nd, months, anchor),
                                (_, _, None) => calc::add_months(today, months),
                            };
                            // L'ancre est conservée tant qu'elle reste cohérente avec la nouvelle échéance.
                            let new_anchor = calc::effective_anchor(new_due, anchor.or(svc.next_due.map(|d| d.day())));
                            sqlx::query("UPDATE services SET next_due=$2, billing_day=$3, updated_at=now() WHERE id=$1")
                                .bind(sid)
                                .bind(new_due)
                                .bind(new_anchor as i16)
                                .execute(&mut *conn)
                                .await?;
                        }
                        if svc.status == "suspended" && svc.suspend_reason == SUSPEND_REASON_UNPAID {
                            let other: i64 = sqlx::query_scalar(
                                "SELECT COUNT(DISTINCT i.id) FROM invoices i JOIN invoice_items ii ON ii.invoice_id=i.id \
                                 WHERE ii.service_id=$1 AND i.status='unpaid' AND i.due_date < $2",
                            )
                            .bind(sid)
                            .bind(today)
                            .fetch_one(&mut *conn)
                            .await?;
                            if other == 0 {
                                fx.to_unsuspend.push(sid);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if !service_ids.is_empty() {
        sqlx::query("UPDATE orders SET status='active' WHERE status='pending' AND id IN (SELECT order_id FROM services WHERE id = ANY($1))")
            .bind(&service_ids)
            .execute(&mut *conn)
            .await?;
    }
    Ok(Some(fx))
}

/// Applique les effets (provisioning, réactivations, e-mails) après COMMIT.
pub(crate) async fn apply_effects(state: &AppState, fx: PaidEffects) {
    for sid in &fx.to_provision {
        crate::provisioning::event(state, *sid, None, "paid", "Paiement reçu, installation lancée").await;
        crate::provisioning::spawn_provision(state.clone(), *sid);
    }
    for sid in fx.to_unsuspend.clone() {
        let st = state.clone();
        tokio::spawn(async move {
            if let Err(e) = crate::provisioning::unsuspend(&st, sid).await {
                tracing::error!("réactivation du service {sid} après paiement : {e:#}");
            }
        });
    }
    if fx.just_paid && fx.total > Decimal::ZERO {
        send_invoice_email(state, fx.invoice_id, "invoice_paid", json!({})).await;
    }
    if fx.credit_added > Decimal::ZERO {
        if let Ok(user) = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id=$1").bind(fx.user_id).fetch_one(&state.db).await {
            let (_, sym) = currency(state).await;
            crate::mail::send_template(
                state,
                &user.email,
                "credit_added",
                json!({
                    "user": user,
                    "amount": fx.credit_added,
                    "amount_fmt": fmt_money(fx.credit_added, &sym),
                    "balance": user.credit,
                    "balance_fmt": fmt_money(user.credit, &sym),
                    "reason": "",
                }),
            );
        }
    }
}

/// Enregistre un paiement (idempotent sur (gateway, external_id)) et, si la facture est soldée :
/// passe la facture à `paid`, prolonge `next_due` des services renouvelés, lance le provisioning
/// des services `pending`, réactive les services suspendus pour impayé, crédite le compte pour une facture d'ajout de fonds.
pub async fn mark_invoice_paid(
    state: &AppState,
    invoice_id: i64,
    gateway: &str,
    external_id: &str,
    amount: Decimal,
) -> anyhow::Result<()> {
    mark_invoice_paid_raw(state, invoice_id, gateway, external_id, amount, json!({})).await
}

/// Variante avec la charge utile brute de la passerelle (stockée dans `transactions.raw`).
pub async fn mark_invoice_paid_raw(
    state: &AppState,
    invoice_id: i64,
    gateway: &str,
    external_id: &str,
    amount: Decimal,
    raw: Value,
) -> anyhow::Result<()> {
    record_and_apply(state, invoice_id, gateway, external_id, amount, raw, false).await
}

/// Comme `mark_invoice_paid_raw`, mais échoue si la facture n'est plus `unpaid`/`draft` au moment
/// du verrouillage (saisie manuelle par l'administration : protège du double envoi du formulaire).
pub async fn mark_invoice_paid_strict(
    state: &AppState,
    invoice_id: i64,
    gateway: &str,
    external_id: &str,
    amount: Decimal,
    raw: Value,
) -> anyhow::Result<()> {
    record_and_apply(state, invoice_id, gateway, external_id, amount, raw, true).await
}

async fn record_and_apply(
    state: &AppState,
    invoice_id: i64,
    gateway: &str,
    external_id: &str,
    amount: Decimal,
    raw: Value,
    require_open: bool,
) -> anyhow::Result<()> {
    let mut tx = state.db.begin().await?;
    let fx = record_payment(&mut tx, invoice_id, gateway, external_id, amount, raw, require_open).await?;
    tx.commit().await?;
    match fx {
        Some(fx) => {
            tracing::info!("paiement {gateway} de {amount} enregistré sur la facture {invoice_id} (soldée: {})", fx.just_paid);
            apply_effects(state, fx).await;
        }
        None => tracing::info!("paiement {gateway}/{external_id} déjà enregistré, ignoré"),
    }
    Ok(())
}

/// La facture est-elle une facture d'ajout de crédit ?
pub async fn is_credit_invoice(conn: &mut PgConnection, invoice_id: i64) -> anyhow::Result<bool> {
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM invoice_items WHERE invoice_id=$1 AND kind='credit'")
        .bind(invoice_id)
        .fetch_one(&mut *conn)
        .await?;
    Ok(n > 0)
}

/// Paye (tout ou partie) une facture avec le crédit du client.
pub async fn apply_credit(state: &AppState, invoice_id: i64, user_id: i64) -> anyhow::Result<()> {
    let mut tx = state.db.begin().await?;
    // Ordre des verrous : facture puis client (le même que record_payment -> adjust_credit),
    // pour éviter un interblocage avec un webhook concurrent sur la même facture.
    let inv = sqlx::query_as::<_, Invoice>("SELECT * FROM invoices WHERE id=$1 AND user_id=$2 FOR UPDATE")
        .bind(invoice_id)
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Facture introuvable."))?;
    let credit: Decimal = sqlx::query_scalar("SELECT credit FROM users WHERE id=$1 FOR UPDATE")
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Client introuvable."))?;
    if inv.status != "unpaid" {
        anyhow::bail!("Cette facture n'est pas en attente de paiement.");
    }
    if is_credit_invoice(&mut tx, inv.id).await? {
        anyhow::bail!("Une facture d'ajout de crédit ne peut pas être réglée avec du crédit.");
    }
    let paid = invoice_paid_amount(&mut tx, inv.id).await?;
    let balance = round2((inv.total - paid).max(Decimal::ZERO));
    let use_amount = credit.min(balance);
    if use_amount <= Decimal::ZERO {
        anyhow::bail!(if balance <= Decimal::ZERO { "Cette facture est déjà soldée." } else { "Votre solde de crédit est insuffisant." });
    }
    adjust_credit(&mut tx, user_id, -use_amount, &format!("Paiement de la facture {}", inv.number), Some(inv.id), None).await?;
    let fx = record_payment(&mut tx, inv.id, "credit", "", use_amount, json!({}), true).await?;
    tx.commit().await?;
    if let Some(fx) = fx {
        apply_effects(state, fx).await;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// E-mails de facture
// ---------------------------------------------------------------------------------------------

/// Variables Tera décrivant une facture (pour e-mails et pages).
pub async fn invoice_vars(state: &AppState, invoice_id: i64) -> anyhow::Result<(User, Value)> {
    let inv = sqlx::query_as::<_, Invoice>("SELECT * FROM invoices WHERE id=$1").bind(invoice_id).fetch_one(&state.db).await?;
    let user = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id=$1").bind(inv.user_id).fetch_one(&state.db).await?;
    let items = sqlx::query_as::<_, InvoiceItem>("SELECT * FROM invoice_items WHERE invoice_id=$1 ORDER BY id")
        .bind(invoice_id)
        .fetch_all(&state.db)
        .await?;
    let (_, sym) = currency(state).await;
    let balance = invoice_balance(state, &inv).await;
    let mut invj = serde_json::to_value(&inv)?;
    if let Some(o) = invj.as_object_mut() {
        o.insert("total_fmt".into(), json!(fmt_money(inv.total, &sym)));
        o.insert("subtotal_fmt".into(), json!(fmt_money(inv.subtotal, &sym)));
        o.insert("tax_fmt".into(), json!(fmt_money(inv.tax, &sym)));
        o.insert("balance".into(), json!(balance));
        o.insert("balance_fmt".into(), json!(fmt_money(balance, &sym)));
        o.insert("due_date_fmt".into(), json!(inv.due_date.format("%d/%m/%Y").to_string()));
    }
    let items: Vec<Value> = items
        .iter()
        .map(|i| json!({"description": i.description, "amount": i.amount, "amount_fmt": fmt_money(i.amount, &sym), "kind": i.kind}))
        .collect();
    let vars = json!({
        "user": user,
        "invoice": invj,
        "items": items,
        "url": format!("{}/client/invoices/{}", state.cfg.app_url, inv.id),
    });
    Ok((user, vars))
}

/// Envoie un e-mail lié à une facture (`invoice_created`, `invoice_paid`, `invoice_reminder`, `invoice_overdue`).
/// `extra` est fusionné dans les variables.
pub async fn send_invoice_email(state: &AppState, invoice_id: i64, key: &str, extra: Value) {
    match invoice_vars(state, invoice_id).await {
        Ok((user, mut vars)) => {
            if let (Some(v), Some(e)) = (vars.as_object_mut(), extra.as_object()) {
                for (k, x) in e {
                    v.insert(k.clone(), x.clone());
                }
            }
            crate::mail::send_template(state, &user.email, key, vars);
        }
        Err(e) => tracing::error!("e-mail {key} pour la facture {invoice_id} : {e:#}"),
    }
}

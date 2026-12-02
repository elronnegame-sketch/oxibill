//! Tests d'intégration de la facturation sur une vraie base PostgreSQL.
//!
//! Ignorés (succès immédiat) si `OXIBILL_TEST_DATABASE_URL` n'est pas défini :
//!   OXIBILL_TEST_DATABASE_URL=postgres://oxibill:oxibill@localhost/oxibill_c cargo test billing::tests
//! La base doit être migrée (`oxibill migrate`). Les tests s'exécutent l'un après l'autre (verrou global)
//! et ne doivent pas tourner pendant qu'un serveur (et son cron) utilise la même base.
use std::sync::Arc;

use chrono::NaiveDate;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::json;
use tokio::sync::RwLock;

use super::*;
use crate::config::Config;

static SERIAL: once_cell::sync::Lazy<tokio::sync::Mutex<()>> = once_cell::sync::Lazy::new(|| tokio::sync::Mutex::new(()));

async fn state() -> Option<AppState> {
    let url = std::env::var("OXIBILL_TEST_DATABASE_URL").ok()?;
    let db = sqlx::postgres::PgPoolOptions::new().max_connections(10).connect(&url).await.expect("connexion base de test");
    let cfg = Config {
        database_url: url,
        bind: "127.0.0.1:0".into(),
        app_url: "http://test.local".into(),
        app_key: "test-key-test-key-test-key-test-key".into(),
        templates_dir: "templates".into(),
        themes_dir: "themes".into(),
        static_dir: "static".into(),
        uploads_dir: "uploads".into(),
        secure_cookies: false,
    };
    // Mails désactivés : rendus puis ignorés.
    crate::settings::merge(&db, "mail", json!({"enabled": false})).await.ok();
    // Isole des exécutions précédentes : les services de test restants ne sont plus renouvelés.
    sqlx::query("UPDATE services SET status='terminated' WHERE label LIKE 'TEST-%' AND status <> 'terminated'").execute(&db).await.unwrap();
    Some(AppState { db, cfg: Arc::new(cfg), tera: Arc::new(RwLock::new(tera::Tera::default())), http: reqwest::Client::new() })
}

async fn user(st: &AppState, credit: Decimal) -> i64 {
    sqlx::query_scalar("INSERT INTO users (email, password_hash, credit) VALUES ($1,'x',$2) RETURNING id")
        .bind(format!("t-{}@test.local", uuid::Uuid::new_v4()))
        .bind(credit)
        .fetch_one(&st.db)
        .await
        .unwrap()
}

async fn invoice(st: &AppState, uid: i64, items: &[NewItem], due: NaiveDate) -> i64 {
    let mut tx = st.db.begin().await.unwrap();
    let id = create_invoice(&mut tx, st, uid, items, due, "", Decimal::ZERO).await.unwrap();
    tx.commit().await.unwrap();
    id
}

async fn service(st: &AppState, uid: i64, status: &str, next_due: Option<NaiveDate>, price: Decimal, anchor: Option<i16>) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO services (user_id, status, label, billing_cycle, price, next_due, billing_day) VALUES ($1,$2,'TEST-svc','monthly',$3,$4,$5) RETURNING id",
    )
    .bind(uid)
    .bind(status)
    .bind(price)
    .bind(next_due)
    .bind(anchor)
    .fetch_one(&st.db)
    .await
    .unwrap()
}

async fn credit_of(st: &AppState, uid: i64) -> Decimal {
    sqlx::query_scalar("SELECT credit FROM users WHERE id=$1").bind(uid).fetch_one(&st.db).await.unwrap()
}

async fn status_of(st: &AppState, inv: i64) -> String {
    sqlx::query_scalar("SELECT status FROM invoices WHERE id=$1").bind(inv).fetch_one(&st.db).await.unwrap()
}

async fn total_of(st: &AppState, inv: i64) -> Decimal {
    sqlx::query_scalar("SELECT total FROM invoices WHERE id=$1").bind(inv).fetch_one(&st.db).await.unwrap()
}

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

#[tokio::test]
async fn credit_double_spend_is_impossible() {
    let _g = SERIAL.lock().await;
    let Some(st) = state().await else { return };
    // Même facture payée deux fois en parallèle par le crédit.
    let uid = user(&st, dec!(10)).await;
    let inv = invoice(&st, uid, &[NewItem::simple("other", "x", dec!(10))], today()).await;
    let (a, b) = tokio::join!(apply_credit(&st, inv, uid), apply_credit(&st, inv, uid));
    assert!(a.is_ok() ^ b.is_ok(), "un seul paiement doit réussir : {a:?} {b:?}");
    assert_eq!(credit_of(&st, uid).await, dec!(0));
    assert_eq!(status_of(&st, inv).await, "paid");
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM transactions WHERE invoice_id=$1").bind(inv).fetch_one(&st.db).await.unwrap();
    assert_eq!(n, 1);

    // Deux factures en parallèle avec un crédit insuffisant pour les deux : jamais de solde négatif.
    let uid = user(&st, dec!(15)).await;
    let i1 = invoice(&st, uid, &[NewItem::simple("other", "a", dec!(10))], today()).await;
    let i2 = invoice(&st, uid, &[NewItem::simple("other", "b", dec!(10))], today()).await;
    let (a, b) = tokio::join!(apply_credit(&st, i1, uid), apply_credit(&st, i2, uid));
    assert!(a.is_ok() && b.is_ok());
    assert_eq!(credit_of(&st, uid).await, dec!(0));
    let used: Decimal = sqlx::query_scalar("SELECT SUM(amount) FROM transactions WHERE invoice_id = ANY($1)")
        .bind(vec![i1, i2])
        .fetch_one(&st.db)
        .await
        .unwrap();
    assert_eq!(used, dec!(15));
    let log: Decimal = sqlx::query_scalar("SELECT SUM(amount) FROM credit_log WHERE user_id=$1").bind(uid).fetch_one(&st.db).await.unwrap();
    assert_eq!(log, dec!(-15));
}

#[tokio::test]
async fn gateway_replay_and_partial_overpayment() {
    let _g = SERIAL.lock().await;
    let Some(st) = state().await else { return };
    let uid = user(&st, dec!(0)).await;
    let inv = invoice(&st, uid, &[NewItem::simple("other", "x", dec!(10))], today()).await;
    let ext = format!("pi_{}", uuid::Uuid::new_v4().simple());
    // Paiement partiel rejoué deux fois en parallèle (webhook + retour)
    let (a, b) = tokio::join!(
        mark_invoice_paid(&st, inv, "stripe", &ext, dec!(4)),
        mark_invoice_paid(&st, inv, "stripe", &ext, dec!(4))
    );
    assert!(a.is_ok() || b.is_ok());
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM transactions WHERE invoice_id=$1").bind(inv).fetch_one(&st.db).await.unwrap();
    assert_eq!(n, 1);
    assert_eq!(status_of(&st, inv).await, "unpaid");
    // Trop-perçu : 10 reçus pour 6 restants -> 4 en crédit
    mark_invoice_paid(&st, inv, "paypal", &format!("CAP-{}", uuid::Uuid::new_v4().simple()), dec!(10)).await.unwrap();
    assert_eq!(status_of(&st, inv).await, "paid");
    assert_eq!(credit_of(&st, uid).await, dec!(4));
    // Rejeu après solde : ignoré, pas de crédit supplémentaire
    mark_invoice_paid(&st, inv, "stripe", &ext, dec!(4)).await.unwrap();
    assert_eq!(credit_of(&st, uid).await, dec!(4));
}

#[tokio::test]
async fn admin_double_submit_does_not_create_credit() {
    let _g = SERIAL.lock().await;
    let Some(st) = state().await else { return };
    let uid = user(&st, dec!(0)).await;
    let inv = invoice(&st, uid, &[NewItem::simple("other", "x", dec!(25))], today()).await;
    let (a, b) = tokio::join!(
        mark_invoice_paid_strict(&st, inv, "manual", "", dec!(25), json!({})),
        mark_invoice_paid_strict(&st, inv, "manual", "", dec!(25), json!({}))
    );
    assert!(a.is_ok() ^ b.is_ok(), "{a:?} {b:?}");
    assert_eq!(credit_of(&st, uid).await, dec!(0));
    assert_eq!(status_of(&st, inv).await, "paid");
}

#[tokio::test]
async fn zero_invoice_is_paid() {
    let _g = SERIAL.lock().await;
    let Some(st) = state().await else { return };
    let uid = user(&st, dec!(0)).await;
    let inv = invoice(
        &st,
        uid,
        &[NewItem::simple("other", "x", dec!(10)), NewItem::simple("discount", "remise", dec!(-10))],
        today(),
    )
    .await;
    let total: Decimal = sqlx::query_scalar("SELECT total FROM invoices WHERE id=$1").bind(inv).fetch_one(&st.db).await.unwrap();
    assert_eq!(total, dec!(0));
    mark_invoice_paid(&st, inv, "manual", "", Decimal::ZERO).await.unwrap();
    assert_eq!(status_of(&st, inv).await, "paid");
    assert_eq!(credit_of(&st, uid).await, dec!(0));
}

#[tokio::test]
async fn renewals_end_of_month_and_no_duplicates() {
    let _g = SERIAL.lock().await;
    let Some(st) = state().await else { return };
    let uid = user(&st, dec!(0)).await;
    let sid = service(&st, uid, "active", Some(d(2031, 1, 31)), dec!(9.99), Some(31)).await;

    // Deux passes simultanées : une seule facture pour la période
    let t = d(2031, 1, 25);
    let (a, b) = tokio::join!(cron::renewals(&st, t, 7), cron::renewals(&st, t, 7));
    a.unwrap();
    b.unwrap();
    let rows: Vec<(i64, NaiveDate, NaiveDate)> = sqlx::query_as(
        "SELECT invoice_id, period_start, period_end FROM invoice_items WHERE service_id=$1 ORDER BY id",
    )
    .bind(sid)
    .fetch_all(&st.db)
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].1, rows[0].2), (d(2031, 1, 31), d(2031, 2, 28)));
    let tot = total_of(&st, rows[0].0).await;
    mark_invoice_paid(&st, rows[0].0, "manual", "", tot).await.unwrap();
    let nd: NaiveDate = sqlx::query_scalar("SELECT next_due FROM services WHERE id=$1").bind(sid).fetch_one(&st.db).await.unwrap();
    assert_eq!(nd, d(2031, 2, 28));

    // Période suivante : 28/02 -> 31/03 (pas de dérive vers le 28)
    cron::renewals(&st, d(2031, 2, 22), 7).await.unwrap();
    let (inv2, ps, pe): (i64, NaiveDate, NaiveDate) = sqlx::query_as(
        "SELECT invoice_id, period_start, period_end FROM invoice_items WHERE service_id=$1 ORDER BY id DESC LIMIT 1",
    )
    .bind(sid)
    .fetch_one(&st.db)
    .await
    .unwrap();
    assert_eq!((ps, pe), (d(2031, 2, 28), d(2031, 3, 31)));
    // Rejouer la passe ne crée rien de plus
    cron::renewals(&st, d(2031, 2, 23), 7).await.unwrap();
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM invoice_items WHERE service_id=$1").bind(sid).fetch_one(&st.db).await.unwrap();
    assert_eq!(n, 2);
    let tot = total_of(&st, inv2).await;
    mark_invoice_paid(&st, inv2, "manual", "", tot).await.unwrap();
    let nd: NaiveDate = sqlx::query_scalar("SELECT next_due FROM services WHERE id=$1").bind(sid).fetch_one(&st.db).await.unwrap();
    assert_eq!(nd, d(2031, 3, 31));

    // Résiliation demandée : plus de facture de renouvellement
    sqlx::query("UPDATE services SET cancel_requested=TRUE WHERE id=$1").bind(sid).execute(&st.db).await.unwrap();
    cron::renewals(&st, d(2031, 3, 28), 7).await.unwrap();
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM invoice_items WHERE service_id=$1").bind(sid).fetch_one(&st.db).await.unwrap();
    assert_eq!(n, 2);
    // ... et résiliation à l'échéance, pas avant
    cron::cancellations(&st, d(2031, 3, 30)).await.unwrap();
    let s: String = sqlx::query_scalar("SELECT status FROM services WHERE id=$1").bind(sid).fetch_one(&st.db).await.unwrap();
    assert_eq!(s, "active");
    cron::cancellations(&st, d(2031, 3, 31)).await.unwrap();
    let s: String = sqlx::query_scalar("SELECT status FROM services WHERE id=$1").bind(sid).fetch_one(&st.db).await.unwrap();
    assert_eq!(s, "terminated");
}

#[tokio::test]
async fn suspension_and_termination_delays() {
    let _g = SERIAL.lock().await;
    let Some(st) = state().await else { return };
    let uid = user(&st, dec!(0)).await;
    let sid = service(&st, uid, "active", Some(d(2032, 5, 10)), dec!(5), Some(10)).await;
    cron::renewals(&st, d(2032, 5, 5), 7).await.unwrap();
    let inv: i64 = sqlx::query_scalar("SELECT invoice_id FROM invoice_items WHERE service_id=$1").bind(sid).fetch_one(&st.db).await.unwrap();
    // acompte : doit être reversé en crédit à l'annulation
    mark_invoice_paid(&st, inv, "manual", &format!("acompte-{}", uuid::Uuid::new_v4().simple()), dec!(2)).await.unwrap();
    let svc_status = |st: AppState| async move {
        sqlx::query_scalar::<_, String>("SELECT status FROM services WHERE id=$1").bind(sid).fetch_one(&st.db).await.unwrap()
    };
    // échéance 10/05, suspension après 3 jours : le 13 non, le 14 oui
    cron::suspensions(&st, d(2032, 5, 13), 3).await.unwrap();
    assert_eq!(svc_status(st.clone()).await, "active");
    cron::suspensions(&st, d(2032, 5, 14), 3).await.unwrap();
    assert_eq!(svc_status(st.clone()).await, "suspended");
    // résiliation après 14 jours : le 24 non, le 25 oui
    cron::terminations(&st, d(2032, 5, 24), 14).await.unwrap();
    assert_eq!(svc_status(st.clone()).await, "suspended");
    cron::terminations(&st, d(2032, 5, 25), 14).await.unwrap();
    assert_eq!(svc_status(st.clone()).await, "terminated");
    assert_eq!(status_of(&st, inv).await, "cancelled");
    assert_eq!(credit_of(&st, uid).await, dec!(2));
}

#[tokio::test]
async fn coupon_max_uses_under_concurrency() {
    let _g = SERIAL.lock().await;
    let Some(st) = state().await else { return };
    let slug = format!("test-{}", uuid::Uuid::new_v4().simple());
    let pid: i64 = sqlx::query_scalar("INSERT INTO products (slug, name, setup_fee) VALUES ($1,'TEST-prod',5) RETURNING id")
        .bind(&slug)
        .fetch_one(&st.db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO product_prices (product_id, cycle, price) VALUES ($1,'quarterly',10)").bind(pid).execute(&st.db).await.unwrap();
    sqlx::query("INSERT INTO product_options (product_id, name, key, kind, unit_price, min_value, max_value) VALUES ($1,'IP','ip','number',1.50,0,4)")
        .bind(pid)
        .execute(&st.db)
        .await
        .unwrap();
    let code = format!("T{}", &uuid::Uuid::new_v4().simple().to_string()[..10]).to_uppercase();
    sqlx::query("INSERT INTO coupons (code, kind, value, recurring, max_uses) VALUES ($1,'percent',10,TRUE,1)").bind(&code).execute(&st.db).await.unwrap();
    let cart = crate::cart::Cart {
        items: vec![crate::cart::CartItem {
            product_id: pid,
            cycle: "quarterly".into(),
            options: [("ip".to_string(), "2".to_string())].into_iter().collect(),
            ..Default::default()
        }],
        coupon: Some(code.to_lowercase()),
    };
    // Devis : 10 + 2 × 1,50 × 3 mois = 19 ; + 5 d'installation ; remise 10 % sur 24 = 2,40
    let q = quote_cart(&st, &cart).await.unwrap();
    assert_eq!(q.lines[0].recurring, dec!(19.00));
    assert_eq!(q.discount, dec!(2.40));
    assert_eq!(q.subtotal, dec!(21.60));
    let u1 = user(&st, dec!(0)).await;
    let u2 = user(&st, dec!(0)).await;
    let (a, b) = tokio::join!(checkout(&st, u1, &cart, "127.0.0.1"), checkout(&st, u2, &cart, "127.0.0.1"));
    assert!(a.is_ok() ^ b.is_ok(), "{a:?} {b:?}");
    let uses: i32 = sqlx::query_scalar("SELECT uses FROM coupons WHERE code=$1").bind(&code).fetch_one(&st.db).await.unwrap();
    assert_eq!(uses, 1);
    let (_, inv) = a.or(b).unwrap();
    let price: Decimal = sqlx::query_scalar("SELECT s.price FROM services s JOIN invoice_items ii ON ii.service_id=s.id WHERE ii.invoice_id=$1 LIMIT 1")
        .bind(inv)
        .fetch_one(&st.db)
        .await
        .unwrap();
    assert_eq!(price, dec!(17.10)); // remise récurrente de 10 % sur 19
    sqlx::query("UPDATE products SET visible=FALSE WHERE id=$1").bind(pid).execute(&st.db).await.unwrap();
}

#[tokio::test]
async fn cancelled_renewal_period_is_never_reinvoiced() {
    let _g = SERIAL.lock().await;
    let Some(st) = state().await else { return };
    let uid = user(&st, dec!(0)).await;
    let sid = service(&st, uid, "active", Some(d(2033, 3, 15)), dec!(7), Some(15)).await;
    cron::renewals(&st, d(2033, 3, 10), 7).await.unwrap();
    let inv: i64 = sqlx::query_scalar("SELECT invoice_id FROM invoice_items WHERE service_id=$1").bind(sid).fetch_one(&st.db).await.unwrap();
    sqlx::query("UPDATE invoices SET status='cancelled' WHERE id=$1").bind(inv).execute(&st.db).await.unwrap();
    for day in [11, 12, 20] {
        cron::renewals(&st, d(2033, 3, day), 7).await.unwrap();
    }
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM invoice_items WHERE service_id=$1").bind(sid).fetch_one(&st.db).await.unwrap();
    assert_eq!(n, 1, "la période annulée ne doit pas être refacturée");
}

#[tokio::test]
async fn fixed_coupon_once_per_order() {
    let _g = SERIAL.lock().await;
    let Some(st) = state().await else { return };
    let mk_product = |setup: Decimal| {
        let st = st.clone();
        async move {
            let pid: i64 = sqlx::query_scalar("INSERT INTO products (slug, name, setup_fee) VALUES ($1,'TEST-prod',$2) RETURNING id")
                .bind(format!("test-{}", uuid::Uuid::new_v4().simple()))
                .bind(setup)
                .fetch_one(&st.db)
                .await
                .unwrap();
            sqlx::query("INSERT INTO product_prices (product_id, cycle, price) VALUES ($1,'monthly',10)").bind(pid).execute(&st.db).await.unwrap();
            pid
        }
    };
    let p1 = mk_product(dec!(0)).await;
    let p2 = mk_product(dec!(2)).await;
    let other = mk_product(dec!(0)).await;
    let coupon = |value: Decimal, recurring: bool, products: Vec<i64>| {
        let st = st.clone();
        async move {
            let code = format!("F{}", &uuid::Uuid::new_v4().simple().to_string()[..10]).to_uppercase();
            sqlx::query("INSERT INTO coupons (code, kind, value, recurring, product_ids) VALUES ($1,'fixed',$2,$3,$4)")
                .bind(&code)
                .bind(value)
                .bind(recurring)
                .bind(json!(products))
                .execute(&st.db)
                .await
                .unwrap();
            code
        }
    };
    let item = |pid: i64| crate::cart::CartItem { product_id: pid, cycle: "monthly".into(), ..Default::default() };
    let cart = |code: String| crate::cart::Cart { items: vec![item(p1), item(p2), item(other)], coupon: Some(code) };

    // 5 € fixes : une seule fois pour toute la commande (et non 5 € par produit)
    let (q, calcs, _) = compute_quote(&st, &cart(coupon(dec!(5), false, vec![]).await)).await.unwrap();
    assert_eq!(q.discount, dec!(5.00));
    assert_eq!(calcs.iter().map(|l| l.discount).collect::<Vec<_>>(), vec![dec!(5), dec!(0), dec!(0)]);
    assert!(calcs.iter().all(|l| l.recurring_net == dec!(10)));

    // 15 € fixes limités à p1 et p2 : 10 sur p1, puis 5 sur p2 ; rien sur le produit non éligible
    let (q, calcs, _) = compute_quote(&st, &cart(coupon(dec!(15), false, vec![p1, p2]).await)).await.unwrap();
    assert_eq!(q.discount, dec!(15.00));
    assert_eq!(calcs.iter().map(|l| l.discount).collect::<Vec<_>>(), vec![dec!(10), dec!(5), dec!(0)]);

    // Montant supérieur au total éligible (10 + 12) : borné à 22
    let (q, _, _) = compute_quote(&st, &cart(coupon(dec!(100), false, vec![p1, p2]).await)).await.unwrap();
    assert_eq!(q.discount, dec!(22.00));

    // Fixe récurrent de 4 € : une fois sur la commande, mais 4 € de moins sur le prix récurrent de chaque service éligible
    let (q, calcs, _) = compute_quote(&st, &cart(coupon(dec!(4), true, vec![p1, p2]).await)).await.unwrap();
    assert_eq!(q.discount, dec!(4.00));
    assert_eq!(calcs.iter().map(|l| l.recurring_net).collect::<Vec<_>>(), vec![dec!(6), dec!(6), dec!(10)]);

    sqlx::query("UPDATE products SET visible=FALSE WHERE id = ANY($1)").bind(vec![p1, p2, other]).execute(&st.db).await.unwrap();
}

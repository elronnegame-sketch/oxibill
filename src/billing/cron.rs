//! Tâches périodiques (agent billing).
//!
//! Toutes les 5 minutes (première passe 30 s après le démarrage), sous verrou consultatif
//! PostgreSQL (une seule instance exécute la passe) :
//! 1. factures de renouvellement `invoice_days_before` jours avant `next_due` (une par période :
//!    une période (service, period_start) déjà facturée ne l'est jamais une seconde fois, même si la
//!    facture a été annulée — une annulation par l'équipe vaut renonciation à cette période) ;
//! 2. relances : J-3, jour J, retard ;
//! 3. suspension après `suspend_after_days` jours de retard ;
//! 4. résiliation après `terminate_after_days` jours de retard (et annulation des commandes jamais payées) ;
//! 5. résiliation des services dont la résiliation a été demandée, arrivés à échéance ;
//! 6. nettoyage des sessions et jetons expirés.
use std::time::Duration;

use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde_json::json;

use super::{calc, NewItem, SUSPEND_REASON_UNPAID};
use crate::models::{cycle_label, cycle_months, Service};
use crate::state::AppState;

const LOCK_KEY: i64 = 74210002;
const INTERVAL: Duration = Duration::from_secs(300);

pub fn spawn(state: AppState) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(30)).await;
        loop {
            let st = state.clone();
            // Une passe ne doit jamais faire tomber la boucle (panic isolé dans sa propre tâche).
            match tokio::spawn(async move { run_locked(&st).await }).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::error!("cron facturation : {e:#}"),
                Err(e) => tracing::error!("cron facturation interrompu : {e}"),
            }
            tokio::time::sleep(INTERVAL).await;
        }
    });
}

async fn run_locked(state: &AppState) -> anyhow::Result<()> {
    let mut conn = state.db.acquire().await?;
    let got: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)").bind(LOCK_KEY).fetch_one(&mut *conn).await?;
    if !got {
        tracing::debug!("cron facturation déjà en cours ailleurs, passe ignorée");
        return Ok(());
    }
    let res = run_once(state).await;
    if let Err(e) = sqlx::query("SELECT pg_advisory_unlock($1)").bind(LOCK_KEY).execute(&mut *conn).await {
        tracing::error!("cron : libération du verrou : {e}");
        // Connexion potentiellement inutilisable : on la détache du pool pour libérer le verrou.
        let _ = conn.detach();
    }
    res
}

/// Exécute une passe complète. Chaque étape est indépendante : une erreur est loguée et n'empêche pas les suivantes.
pub async fn run_once(state: &AppState) -> anyhow::Result<()> {
    let today = super::today();
    let g = crate::settings::get(&state.db, "general").await;
    let days_before = crate::models::cfg_i64(&g, "invoice_days_before").unwrap_or(7).clamp(0, 90);
    let suspend_after = crate::models::cfg_i64(&g, "suspend_after_days").unwrap_or(3).max(0);
    let terminate_after = crate::models::cfg_i64(&g, "terminate_after_days").unwrap_or(14).max(suspend_after);

    if let Err(e) = renewals(state, today, days_before).await {
        tracing::error!("cron renouvellements : {e:#}");
    }
    if let Err(e) = reminders(state, today, suspend_after).await {
        tracing::error!("cron relances : {e:#}");
    }
    if let Err(e) = suspensions(state, today, suspend_after).await {
        tracing::error!("cron suspensions : {e:#}");
    }
    if let Err(e) = terminations(state, today, terminate_after).await {
        tracing::error!("cron résiliations : {e:#}");
    }
    if let Err(e) = cancellations(state, today).await {
        tracing::error!("cron résiliations demandées : {e:#}");
    }
    if let Err(e) = cleanup(state).await {
        tracing::error!("cron nettoyage : {e:#}");
    }
    Ok(())
}

/// 1. Factures de renouvellement.
pub(super) async fn renewals(state: &AppState, today: NaiveDate, days_before: i64) -> anyhow::Result<()> {
    let horizon = today + chrono::Duration::days(days_before);
    let services = sqlx::query_as::<_, Service>(
        "SELECT s.* FROM services s \
         WHERE s.status IN ('active','suspended') AND s.next_due IS NOT NULL AND s.next_due <= $1 \
           AND s.billing_cycle <> 'onetime' AND NOT s.cancel_requested \
           AND NOT EXISTS (SELECT 1 FROM invoice_items ii JOIN invoices i ON i.id = ii.invoice_id \
                           WHERE ii.service_id = s.id AND ii.period_start = s.next_due) \
         ORDER BY s.next_due, s.id LIMIT 500",
    )
    .bind(horizon)
    .fetch_all(&state.db)
    .await?;
    if services.is_empty() {
        return Ok(());
    }
    let rate = super::tax_rate(state).await;
    for svc in services {
        let Some(start) = svc.next_due else { continue };
        let months = cycle_months(&svc.billing_cycle);
        if months == 0 {
            continue;
        }
        let anchor: Option<i16> = sqlx::query_scalar("SELECT billing_day FROM services WHERE id=$1")
            .bind(svc.id)
            .fetch_one(&state.db)
            .await
            .unwrap_or(None);
        let end = calc::add_months_anchored(start, months, anchor.and_then(|a| u32::try_from(a).ok()));
        let mut desc = format!("Renouvellement {} ({})", svc.label, cycle_label(&svc.billing_cycle));
        if !svc.hostname.is_empty() {
            desc.push_str(&format!(" — {}", svc.hostname));
        }
        desc.push_str(&format!(" · du {} au {}", start.format("%d/%m/%Y"), end.format("%d/%m/%Y")));
        let item = NewItem {
            service_id: Some(svc.id),
            kind: "renewal".into(),
            description: desc,
            amount: svc.price,
            period_start: Some(start),
            period_end: Some(end),
        };
        let res: anyhow::Result<i64> = async {
            let mut tx = state.db.begin().await?;
            // Re-vérification sous verrou du service (évite un doublon en cas de passe concurrente,
            // et ne facture pas un service payé / résilié / dont la résiliation a été demandée entre-temps).
            let cur: Option<(String, Option<NaiveDate>, bool)> =
                sqlx::query_as("SELECT status, next_due, cancel_requested FROM services WHERE id=$1 FOR UPDATE")
                    .bind(svc.id)
                    .fetch_optional(&mut *tx)
                    .await?;
            match cur {
                Some((st, nd, cr)) if matches!(st.as_str(), "active" | "suspended") && nd == Some(start) && !cr => {}
                _ => return Ok(0),
            }
            let dup: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM invoice_items ii JOIN invoices i ON i.id = ii.invoice_id \
                 WHERE ii.service_id=$1 AND ii.period_start=$2",
            )
            .bind(svc.id)
            .bind(start)
            .fetch_one(&mut *tx)
            .await?;
            if dup > 0 {
                return Ok(0);
            }
            let id = super::create_invoice(&mut tx, state, svc.user_id, &[item], start, "", rate).await?;
            tx.commit().await?;
            Ok(id)
        }
        .await;
        match res {
            Ok(0) => {}
            Ok(invoice_id) => {
                tracing::info!("facture de renouvellement {invoice_id} créée pour le service {}", svc.id);
                if svc.price <= Decimal::ZERO {
                    if let Err(e) = super::mark_invoice_paid(state, invoice_id, "manual", "", Decimal::ZERO).await {
                        tracing::error!("renouvellement gratuit du service {} : {e:#}", svc.id);
                    }
                } else {
                    super::send_invoice_email(state, invoice_id, "invoice_created", json!({})).await;
                }
            }
            Err(e) => tracing::error!("renouvellement du service {} : {e:#}", svc.id),
        }
    }
    Ok(())
}

/// 2. Relances (une seule fois par type et par facture).
pub(super) async fn reminders(state: &AppState, today: NaiveDate, suspend_after: i64) -> anyhow::Result<()> {
    let rows: Vec<(i64, NaiveDate, NaiveDate)> = sqlx::query_as(
        "SELECT id, due_date, (created_at AT TIME ZONE 'UTC')::date FROM invoices \
         WHERE status='unpaid' AND total > 0 AND due_date <= $1 AND due_date >= $2 ORDER BY id LIMIT 1000",
    )
    .bind(today + chrono::Duration::days(3))
    .bind(today - chrono::Duration::days(60))
    .fetch_all(&state.db)
    .await?;
    for (id, due, created) in rows {
        let days = (due - today).num_days();
        let (kind, key) = if days > 0 {
            ("before", "invoice_reminder")
        } else if days == 0 {
            ("due", "invoice_reminder")
        } else {
            ("overdue", "invoice_overdue")
        };
        // Pas de rappel le jour même de l'émission (l'e-mail « nouvelle facture » vient de partir).
        if kind != "overdue" && created >= today {
            continue;
        }
        let inserted = sqlx::query("INSERT INTO invoice_reminders (invoice_id, kind) VALUES ($1,$2) ON CONFLICT DO NOTHING")
            .bind(id)
            .bind(kind)
            .execute(&state.db)
            .await?
            .rows_affected();
        if inserted == 0 {
            continue;
        }
        // Une relance « avant » envoyée implique de ne pas renvoyer « avant » ; idem pour les autres.
        let suspend_date = (due + chrono::Duration::days(suspend_after + 1)).format("%d/%m/%Y").to_string();
        let has_service: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM invoice_items ii JOIN services s ON s.id=ii.service_id \
             WHERE ii.invoice_id=$1 AND s.status IN ('active','suspended'))",
        )
        .bind(id)
        .fetch_one(&state.db)
        .await
        .unwrap_or(false);
        super::send_invoice_email(
            state,
            id,
            key,
            json!({
                "days": days.max(0),
                "days_late": (-days).max(0),
                "suspend_date": if has_service && kind == "overdue" { json!(suspend_date) } else { json!(null) },
            }),
        )
        .await;
    }
    Ok(())
}

/// Services actifs liés à une facture impayée dont l'échéance est dépassée de plus de `days` jours.
async fn overdue_services(state: &AppState, today: NaiveDate, days: i64, statuses: &[&str]) -> anyhow::Result<Vec<(i64, i64)>> {
    let limit = today - chrono::Duration::days(days);
    let statuses: Vec<String> = statuses.iter().map(|s| s.to_string()).collect();
    Ok(sqlx::query_as(
        "SELECT DISTINCT s.id, i.id FROM services s \
         JOIN invoice_items ii ON ii.service_id = s.id \
         JOIN invoices i ON i.id = ii.invoice_id \
         WHERE i.status='unpaid' AND i.total > 0 AND i.due_date < $1 AND s.status = ANY($2) \
           AND ii.kind IN ('service','renewal')",
    )
    .bind(limit)
    .bind(&statuses)
    .fetch_all(&state.db)
    .await?)
}

/// 3. Suspension pour impayé.
pub(super) async fn suspensions(state: &AppState, today: NaiveDate, suspend_after: i64) -> anyhow::Result<()> {
    let mut done = vec![];
    for (sid, invoice_id) in overdue_services(state, today, suspend_after, &["active"]).await? {
        if done.contains(&sid) {
            continue;
        }
        done.push(sid);
        tracing::info!("suspension du service {sid} (facture {invoice_id} impayée)");
        if let Err(e) = crate::provisioning::suspend(state, sid, SUSPEND_REASON_UNPAID).await {
            tracing::error!("suspension du service {sid} : {e:#}");
        }
    }
    Ok(())
}

/// 4. Résiliation pour impayé + annulation des commandes jamais payées.
pub(super) async fn terminations(state: &AppState, today: NaiveDate, terminate_after: i64) -> anyhow::Result<()> {
    let mut done = vec![];
    for (sid, invoice_id) in overdue_services(state, today, terminate_after, &["suspended", "active"]).await? {
        if done.contains(&sid) {
            continue;
        }
        done.push(sid);
        // Ne résilie que les services suspendus pour impayé (pas ceux suspendus manuellement par l'équipe).
        let reason: Option<(String, String)> = sqlx::query_as("SELECT status, suspend_reason FROM services WHERE id=$1")
            .bind(sid)
            .fetch_optional(&state.db)
            .await?;
        match reason {
            Some((st, r)) if st == "suspended" && r == SUSPEND_REASON_UNPAID => {}
            _ => continue,
        }
        tracing::info!("résiliation du service {sid} (facture {invoice_id} impayée)");
        match crate::provisioning::terminate(state, sid).await {
            Ok(()) => {
                crate::provisioning::event(state, sid, None, "terminate", "Résilié automatiquement : facture impayée").await;
                cancel_unpaid_invoices_of(state, sid, "Annulée : service résilié pour impayé").await;
            }
            Err(e) => tracing::error!("résiliation du service {sid} : {e:#}"),
        }
    }

    // Commandes jamais payées : services `pending` dont la facture initiale est en retard.
    let pending = overdue_services(state, today, terminate_after, &["pending"]).await?;
    for (sid, invoice_id) in pending {
        let res: anyhow::Result<bool> = async {
            let mut tx = state.db.begin().await?;
            // Verrou de la facture : un paiement concurrent attend, puis voit la facture annulée (crédit).
            let st: Option<String> = sqlx::query_scalar("SELECT status FROM invoices WHERE id=$1 FOR UPDATE")
                .bind(invoice_id)
                .fetch_optional(&mut *tx)
                .await?;
            let paid = super::invoice_paid_amount(&mut tx, invoice_id).await?;
            if st.as_deref() != Some("unpaid") || paid > Decimal::ZERO {
                // Payée entre-temps ou acompte reçu : on laisse l'équipe décider.
                return Ok(false);
            }
            let r = sqlx::query("UPDATE services SET status='cancelled', cancel_reason='Commande non payée', updated_at=now() WHERE id=$1 AND status='pending'")
                .bind(sid)
                .execute(&mut *tx)
                .await?;
            if r.rows_affected() == 0 {
                return Ok(false);
            }
            sqlx::query("UPDATE invoices SET status='cancelled', notes = trim(notes || E'\\nAnnulée automatiquement : commande non payée') WHERE id=$1 AND status='unpaid'")
                .bind(invoice_id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("UPDATE orders SET status='cancelled' WHERE status='pending' AND id = (SELECT order_id FROM services WHERE id=$1)")
                .bind(sid)
                .execute(&mut *tx)
                .await?;
            // Remise en stock
            sqlx::query("UPDATE products SET stock = stock + 1 WHERE stock IS NOT NULL AND id = (SELECT product_id FROM services WHERE id=$1)")
                .bind(sid)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(true)
        }
        .await;
        match res {
            Ok(false) => {}
            Ok(true) => {
                crate::provisioning::event(state, sid, None, "cancel", "Commande annulée : facture non payée").await;
                tracing::info!("commande du service {sid} annulée (facture {invoice_id} non payée)");
            }
            Err(e) => tracing::error!("annulation du service {sid} : {e:#}"),
        }
    }
    Ok(())
}

/// Annule les factures impayées propres à ce service (une facture qui concerne aussi un autre
/// service n'est pas touchée). Un éventuel acompte déjà reçu est reversé au crédit du client.
async fn cancel_unpaid_invoices_of(state: &AppState, service_id: i64, note: &str) {
    let r: anyhow::Result<()> = async {
        let ids: Vec<i64> = sqlx::query_scalar(
            "SELECT i.id FROM invoices i WHERE i.status='unpaid' \
               AND EXISTS (SELECT 1 FROM invoice_items ii WHERE ii.invoice_id=i.id AND ii.service_id=$1) \
               AND NOT EXISTS (SELECT 1 FROM invoice_items ii WHERE ii.invoice_id=i.id AND ii.service_id IS NOT NULL AND ii.service_id <> $1) \
             ORDER BY i.id",
        )
        .bind(service_id)
        .fetch_all(&state.db)
        .await?;
        for id in ids {
            let mut tx = state.db.begin().await?;
            let row: Option<(i64, String, String)> = sqlx::query_as("SELECT user_id, number, status FROM invoices WHERE id=$1 FOR UPDATE")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
            let Some((user_id, number, status)) = row else { continue };
            if status != "unpaid" {
                continue;
            }
            sqlx::query("UPDATE invoices SET status='cancelled', notes = trim(notes || E'\\n' || $2) WHERE id=$1")
                .bind(id)
                .bind(note)
                .execute(&mut *tx)
                .await?;
            let paid = super::invoice_paid_amount(&mut tx, id).await?;
            if paid > Decimal::ZERO {
                super::adjust_credit(&mut tx, user_id, paid, &format!("Acompte de la facture annulée {number}"), Some(id), None).await?;
            }
            tx.commit().await?;
        }
        Ok(())
    }
    .await;
    if let Err(e) = r {
        tracing::error!("annulation des factures du service {service_id} : {e:#}");
    }
}

/// 5. Résiliations demandées par le client, à l'échéance.
pub(super) async fn cancellations(state: &AppState, today: NaiveDate) -> anyhow::Result<()> {
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM services WHERE cancel_requested AND status IN ('active','suspended','failed') \
         AND (next_due IS NULL OR next_due <= $1) ORDER BY id LIMIT 200",
    )
    .bind(today)
    .fetch_all(&state.db)
    .await?;
    for sid in ids {
        tracing::info!("résiliation demandée du service {sid} (échéance atteinte)");
        match crate::provisioning::terminate(state, sid).await {
            Ok(()) => {
                crate::provisioning::event(state, sid, None, "terminate", "Résiliation à l'échéance (demandée par le client)").await;
                cancel_unpaid_invoices_of(state, sid, "Annulée : résiliation demandée par le client").await;
            }
            Err(e) => tracing::error!("résiliation du service {sid} : {e:#}"),
        }
    }
    Ok(())
}

/// 6. Nettoyage.
async fn cleanup(state: &AppState) -> anyhow::Result<()> {
    let s = sqlx::query("DELETE FROM sessions WHERE expires_at < now()").execute(&state.db).await?.rows_affected();
    let t = sqlx::query("DELETE FROM tokens WHERE expires_at < now()").execute(&state.db).await?.rows_affected();
    if s + t > 0 {
        tracing::debug!("nettoyage : {s} session(s), {t} jeton(s) expirés supprimés");
    }
    Ok(())
}

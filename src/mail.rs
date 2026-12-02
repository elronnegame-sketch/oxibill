//! Envoi d'e-mails (agent billing). Modèles dans `email_templates` (Tera), SMTP dans settings `mail`.
//!
//! Réglages `mail` : enabled, host, port, username, password, tls (`starttls` | `tls` | `none`), from, from_name.
//! Les modèles reçoivent toujours `site` (réglages généraux) et `app_url` en plus des variables fournies,
//! puis sont enveloppés dans `templates/emails/layout.html`.
use std::time::Duration;

use lettre::message::header::ContentType;
use lettre::message::{Mailbox, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use serde_json::{json, Value};

use crate::models::{cfg_bool, cfg_i64, cfg_str};
use crate::settings;
use crate::state::AppState;

/// Envoie le modèle `key` à `to` avec le contexte `vars`. N'échoue jamais bruyamment (log seulement)
/// pour ne pas bloquer le flux métier ; spawn en tâche de fond.
pub fn send_template(state: &AppState, to: &str, key: &str, vars: Value) {
    let state = state.clone();
    let to = to.trim().to_string();
    let key = key.to_string();
    tokio::spawn(async move {
        if let Err(e) = send_template_now(&state, &to, &key, vars).await {
            tracing::error!("e-mail « {key} » vers {to} : {e:#}");
        }
    });
}

/// Version synchrone (attend l'envoi) de `send_template`, renvoie l'erreur éventuelle.
pub async fn send_template_now(state: &AppState, to: &str, key: &str, vars: Value) -> anyhow::Result<()> {
    if to.is_empty() {
        anyhow::bail!("destinataire vide");
    }
    let row: Option<(String, String)> = sqlx::query_as("SELECT subject, body FROM email_templates WHERE key=$1")
        .bind(key)
        .fetch_optional(&state.db)
        .await?;
    let Some((subject_src, body_src)) = row else {
        tracing::warn!("modèle d'e-mail « {key} » introuvable, e-mail non envoyé à {to}");
        return Ok(());
    };
    let (subject, body) = match render_source(state, &subject_src, &body_src, vars.clone()).await {
        Ok(r) => r,
        Err(e) => {
            // Modèle personnalisé cassé (variable inconnue, syntaxe…) : on se rabat sur le modèle
            // par défaut plutôt que de ne rien envoyer.
            let Some((ds, db)) = default_template(key) else { return Err(e) };
            tracing::error!("modèle d'e-mail « {key} » : {e:#} — modèle par défaut utilisé");
            render_source(state, &ds, &db, vars).await?
        }
    };
    let html = wrap_layout(state, &subject, &body).await?;
    let cfg = settings::get(&state.db, "mail").await;
    if !cfg_bool(&cfg, "enabled") {
        tracing::info!("[mail désactivé] « {subject} » -> {to} (modèle {key})");
        return Ok(());
    }
    deliver(&cfg, to, &subject, &html).await
}

/// Modèle par défaut (sujet, corps) livré dans la migration 0002.
pub fn default_template(key: &str) -> Option<(String, String)> {
    static RE: once_cell::sync::Lazy<regex::Regex> =
        once_cell::sync::Lazy::new(|| regex::Regex::new(r"(?s)\('(\w+)', \$s\$(.*?)\$s\$, \$b\$(.*?)\$b\$\)").unwrap());
    RE.captures_iter(include_str!("../migrations/0002_email_templates.sql"))
        .find(|c| &c[1] == key)
        .map(|c| (c[2].to_string(), c[3].to_string()))
}

/// Rend sujet + corps d'un modèle source avec les variables (+ `site`, `app_url`).
pub async fn render_source(state: &AppState, subject_src: &str, body_src: &str, vars: Value) -> anyhow::Result<(String, String)> {
    let vars = normalize_vars(vars);
    let mut ctx = tera::Context::from_value(vars)
        .map_err(|e| anyhow::anyhow!("variables invalides : {e}"))?;
    let general = settings::get(&state.db, "general").await;
    ctx.insert("site", &general);
    ctx.insert("app_url", &state.cfg.app_url);
    let subject = tera::Tera::one_off(subject_src, &ctx, false).map_err(|e| anyhow::anyhow!("sujet : {}", tera_err(&e)))?;
    let body = tera::Tera::one_off(body_src, &ctx, true).map_err(|e| anyhow::anyhow!("corps : {}", tera_err(&e)))?;
    Ok((subject.replace(['\r', '\n'], " ").trim().to_string(), body))
}

/// Harmonise les variables fournies par les différents appelants :
/// `url` (alias `verify_url`, `verification_url`, `reset_url`), `service_name` (défaut : libellé du service),
/// `user.first_name` / `client_name`.
pub fn normalize_vars(vars: Value) -> Value {
    let mut v = if vars.is_object() { vars } else { json!({}) };
    let o = v.as_object_mut().expect("objet");
    if !o.contains_key("url") {
        for alias in ["verify_url", "verification_url", "reset_url", "ticket_url", "link"] {
            if let Some(u) = o.get(alias).cloned() {
                o.insert("url".into(), u);
                break;
            }
        }
    }
    if !o.contains_key("url") {
        if let Some(u) = o.get("ticket").and_then(|t| t.get("url")).cloned() {
            o.insert("url".into(), u);
        }
    }
    if !o.contains_key("service_name") {
        if let Some(l) = o.get("service").and_then(|s| s.get("label")).cloned() {
            o.insert("service_name".into(), l);
        }
    }
    if !o.contains_key("client_name") {
        if let Some(u) = o.get("user") {
            let n = format!(
                "{} {}",
                u.get("first_name").and_then(|x| x.as_str()).unwrap_or(""),
                u.get("last_name").and_then(|x| x.as_str()).unwrap_or("")
            );
            let n = n.trim();
            let n = if n.is_empty() { u.get("email").and_then(|x| x.as_str()).unwrap_or("").to_string() } else { n.to_string() };
            o.insert("client_name".into(), json!(n));
        }
    }
    v
}

/// Message d'erreur Tera complet (avec les causes).
pub fn tera_err(e: &tera::Error) -> String {
    use std::error::Error;
    let mut s = e.to_string();
    let mut src = e.source();
    while let Some(c) = src {
        s.push_str(" : ");
        s.push_str(&c.to_string());
        src = c.source();
    }
    s
}

/// Enveloppe un corps HTML dans la mise en page des e-mails (couleurs du thème).
pub async fn wrap_layout(state: &AppState, subject: &str, body_html: &str) -> anyhow::Result<String> {
    let general = settings::get(&state.db, "general").await;
    let theme = settings::get(&state.db, "theme").await;
    let mut c = tera::Context::new();
    c.insert("subject", subject);
    c.insert("body", body_html);
    c.insert("site", &general);
    c.insert("theme", &theme);
    c.insert("app_url", &state.cfg.app_url);
    c.insert("year", &chrono::Utc::now().format("%Y").to_string());
    let tera = state.tera.read().await;
    if tera.get_template_names().any(|n| n == "emails/layout.html") {
        Ok(tera.render("emails/layout.html", &c)?)
    } else {
        Ok(format!("<!doctype html><html><body>{body_html}</body></html>"))
    }
}

/// Rend un modèle enregistré, enveloppé dans la mise en page (aperçu admin).
pub async fn render_template(state: &AppState, key: &str, vars: Value) -> anyhow::Result<(String, String)> {
    let (subject_src, body_src): (String, String) = sqlx::query_as("SELECT subject, body FROM email_templates WHERE key=$1")
        .bind(key)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| anyhow::anyhow!("modèle « {key} » introuvable"))?;
    let (subject, body) = render_source(state, &subject_src, &body_src, vars).await?;
    let html = wrap_layout(state, &subject, &body).await?;
    Ok((subject, html))
}

/// Envoi direct (utilisé par le test SMTP de l'admin).
/// Envoie même si `mail.enabled` est faux (c'est un envoi explicite), à condition qu'un hôte soit configuré.
pub async fn send_raw(state: &AppState, to: &str, subject: &str, html: &str) -> anyhow::Result<()> {
    let cfg = settings::get(&state.db, "mail").await;
    deliver(&cfg, to.trim(), subject, html).await
}

/// Texte brut approximatif à partir du HTML (partie alternative text/plain).
fn html_to_text(html: &str) -> String {
    static TAGS: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| regex::Regex::new(r"(?s)<[^>]*>").unwrap());
    static STYLE: once_cell::sync::Lazy<regex::Regex> =
        once_cell::sync::Lazy::new(|| regex::Regex::new(r"(?is)<(style|head|script)[^>]*>.*?</(style|head|script)>").unwrap());
    static BR: once_cell::sync::Lazy<regex::Regex> =
        once_cell::sync::Lazy::new(|| regex::Regex::new(r"(?i)<br\s*/?>|</p>|</h[1-6]>|</tr>|</div>|</li>").unwrap());
    static HREF: once_cell::sync::Lazy<regex::Regex> =
        once_cell::sync::Lazy::new(|| regex::Regex::new(r#"(?is)<a[^>]*href="([^"]+)"[^>]*>(.*?)</a>"#).unwrap());
    let s = STYLE.replace_all(html, "");
    let s = HREF.replace_all(&s, "$2 ($1)");
    let s = BR.replace_all(&s, "\n");
    let s = TAGS.replace_all(&s, "");
    let s = s
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#x27;", "'")
        .replace("&#39;", "'");
    let mut out = String::new();
    let mut blank = 0;
    for line in s.lines().map(str::trim) {
        if line.is_empty() {
            blank += 1;
            if blank > 1 {
                continue;
            }
        } else {
            blank = 0;
        }
        out.push_str(line);
        out.push('\n');
    }
    out.trim().to_string()
}

async fn deliver(cfg: &Value, to: &str, subject: &str, html: &str) -> anyhow::Result<()> {
    let host = cfg_str(cfg, "host").ok_or_else(|| anyhow::anyhow!("serveur SMTP non configuré"))?;
    let tls = cfg_str(cfg, "tls").unwrap_or_else(|| "starttls".into());
    let port = cfg_i64(cfg, "port").map(|p| p as u16).unwrap_or(match tls.as_str() {
        "tls" => 465,
        "none" => 25,
        _ => 587,
    });
    let from_addr = cfg_str(cfg, "from").ok_or_else(|| anyhow::anyhow!("adresse d'expédition non configurée"))?;
    let from_name = cfg_str(cfg, "from_name");
    let from = Mailbox::new(from_name, from_addr.parse().map_err(|e| anyhow::anyhow!("adresse d'expédition invalide : {e}"))?);
    let to_mb: Mailbox = to.parse().map_err(|e| anyhow::anyhow!("destinataire invalide « {to} » : {e}"))?;

    let msg = Message::builder()
        .from(from.clone())
        .reply_to(from)
        .to(to_mb)
        .subject(subject)
        .multipart(
            MultiPart::alternative()
                .singlepart(SinglePart::builder().header(ContentType::TEXT_PLAIN).body(html_to_text(html)))
                .singlepart(SinglePart::builder().header(ContentType::TEXT_HTML).body(html.to_string())),
        )?;

    let builder = match tls.as_str() {
        "tls" => AsyncSmtpTransport::<Tokio1Executor>::relay(&host)?,
        "none" => AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&host),
        _ => AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&host)?,
    };
    let mut builder = builder.port(port).timeout(Some(Duration::from_secs(20)));
    if let Some(user) = cfg_str(cfg, "username") {
        builder = builder.credentials(Credentials::new(user, cfg_str(cfg, "password").unwrap_or_default()));
    }
    let transport = builder.build();
    transport.send(msg).await.map_err(|e| anyhow::anyhow!("envoi SMTP : {e}"))?;
    tracing::info!("e-mail « {subject} » envoyé à {to}");
    Ok(())
}

/// Modèles connus : (clé, description, variables disponibles).
pub const TEMPLATE_KEYS: &[(&str, &str, &str)] = &[
    ("welcome", "Bienvenue (création de compte)", "user, client_name, url"),
    ("email_verify", "Vérification de l'adresse e-mail", "user, url (verify_url)"),
    ("password_reset", "Réinitialisation du mot de passe", "user, url (reset_url), expires_minutes"),
    ("invoice_created", "Nouvelle facture", "user, invoice (number, total_fmt, due_date_fmt, balance_fmt…), items, url"),
    ("invoice_paid", "Facture payée", "user, invoice, items, url"),
    ("invoice_reminder", "Rappel avant échéance / jour J", "user, invoice, items, url, days"),
    ("invoice_overdue", "Facture en retard", "user, invoice, items, url, days_late, suspend_date"),
    ("service_active", "Service activé (identifiants)", "user, service, service_name, product, ip, ips, username, password, panel_url, url"),
    ("service_suspended", "Service suspendu", "user, service, service_name, reason"),
    ("service_unsuspended", "Service réactivé", "user, service, service_name"),
    ("service_terminated", "Service résilié", "user, service, service_name, reason"),
    ("ticket_reply", "Réponse à un ticket", "user, ticket (id, subject, url), message, staff_name, url"),
    ("credit_added", "Crédit ajouté", "user, amount_fmt, balance_fmt, reason"),
];

/// Variables d'exemple pour l'aperçu et le test d'envoi d'un modèle.
pub fn sample_vars(key: &str, app_url: &str) -> Value {
    let user = json!({"id": 1, "email": "client@example.com", "first_name": "Camille", "last_name": "Martin", "company": "", "credit": "12.50"});
    let invoice = json!({
        "id": 42, "number": "INV-2026-0042", "status": "unpaid", "total": "23.88", "total_fmt": "23,88 €",
        "subtotal_fmt": "19,90 €", "tax_fmt": "3,98 €", "balance": "23.88", "balance_fmt": "23,88 €",
        "due_date": "2026-12-08", "due_date_fmt": "08/12/2026", "currency": "EUR"
    });
    let items = json!([
        {"description": "VPS S (Mensuel) — vps1.example.com", "amount": "14.90", "amount_fmt": "14,90 €", "kind": "renewal"},
        {"description": "Option : IPv4 supplémentaire", "amount": "5.00", "amount_fmt": "5,00 €", "kind": "renewal"}
    ]);
    let service = json!({"id": 7, "label": "VPS S", "hostname": "vps1.example.com", "status": "active", "billing_cycle": "monthly"});
    let mut v = json!({ "user": user, "client_name": "Camille Martin", "url": format!("{app_url}/client") });
    let o = v.as_object_mut().expect("objet");
    match key {
        "email_verify" => {
            o.insert("url".into(), json!(format!("{app_url}/verify/exemple-jeton")));
        }
        "password_reset" => {
            o.insert("url".into(), json!(format!("{app_url}/reset/exemple-jeton")));
            o.insert("expires_minutes".into(), json!(60));
        }
        k if k.starts_with("invoice_") => {
            o.insert("invoice".into(), invoice);
            o.insert("items".into(), items);
            o.insert("url".into(), json!(format!("{app_url}/client/invoices/42")));
            o.insert("days".into(), json!(3));
            o.insert("days_late".into(), json!(2));
            o.insert("suspend_date".into(), json!("11/12/2026"));
        }
        k if k.starts_with("service_") => {
            o.insert("service".into(), service);
            o.insert("service_name".into(), json!("VPS S"));
            o.insert("ip".into(), json!("203.0.113.10"));
            o.insert("ips".into(), json!(["203.0.113.10"]));
            o.insert("username".into(), json!("root"));
            o.insert("password".into(), json!("Exemple-Mot2Passe"));
            o.insert("panel_url".into(), json!("https://panel.example.com"));
            o.insert("reason".into(), json!("Facture impayée"));
            o.insert("url".into(), json!(format!("{app_url}/client/services/7")));
        }
        "ticket_reply" => {
            o.insert("ticket".into(), json!({"id": 12, "subject": "Problème de connexion SSH"}));
            o.insert("message".into(), json!("Bonjour,\nLe port 22 est de nouveau ouvert.\nCordialement"));
            o.insert("staff_name".into(), json!("Support"));
            o.insert("url".into(), json!(format!("{app_url}/client/tickets/12")));
        }
        "credit_added" => {
            o.insert("amount".into(), json!("20.00"));
            o.insert("amount_fmt".into(), json!("20,00 €"));
            o.insert("balance".into(), json!("32.50"));
            o.insert("balance_fmt".into(), json!("32,50 €"));
            o.insert("reason".into(), json!("Geste commercial"));
        }
        _ => {}
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tous les modèles par défaut doivent se rendre avec les variables d'exemple
    /// et avec des variables minimales (appelants qui n'envoient pas tout).
    #[test]
    fn default_templates_render() {
        let sql = include_str!("../migrations/0002_email_templates.sql");
        let re = regex::Regex::new(r"(?s)\('(\w+)', \$s\$(.*?)\$s\$, \$b\$(.*?)\$b\$\)").unwrap();
        let mut n = 0;
        for c in re.captures_iter(sql) {
            let key = &c[1];
            n += 1;
            assert!(TEMPLATE_KEYS.iter().any(|(k, _, _)| *k == key), "clé inconnue {key}");
            for vars in [sample_vars(key, "https://x.test"), json!({"user": {"email": "a@b.c"}, "service": {"label": "S"}, "invoice": {"number": "X", "total_fmt": "1", "due_date_fmt": "d"}, "ticket": {"id": 1, "subject": "s"}, "message": "m", "amount_fmt": "1", "balance_fmt": "1"})] {
                let mut ctx = tera::Context::from_value(normalize_vars(vars)).unwrap();
                ctx.insert("site", &json!({"site_name": "Oxi", "company_name": "Oxi SAS"}));
                ctx.insert("app_url", "https://x.test");
                tera::Tera::one_off(&c[2], &ctx, false).unwrap_or_else(|e| panic!("sujet {key}: {}", tera_err(&e)));
                tera::Tera::one_off(&c[3], &ctx, true).unwrap_or_else(|e| panic!("corps {key}: {}", tera_err(&e)));
            }
        }
        assert_eq!(n, TEMPLATE_KEYS.len());
    }

    #[test]
    fn defaults_available_and_escaped() {
        for (k, _, _) in TEMPLATE_KEYS {
            assert!(default_template(k).is_some(), "modèle par défaut {k}");
        }
        // Données client injectées : échappées dans le corps HTML.
        let (_, body) = default_template("invoice_created").unwrap();
        let mut ctx = tera::Context::from_value(normalize_vars(json!({
            "user": {"first_name": "<script>alert(1)</script>", "email": "a@b.c"},
            "invoice": {"number": "X", "total_fmt": "1", "due_date_fmt": "d"},
            "items": [{"description": "vps <img src=x onerror=alert(1)>", "amount_fmt": "1"}],
            "url": "https://x.test/\"><b>"
        })))
        .unwrap();
        ctx.insert("site", &json!({"site_name": "Oxi"}));
        ctx.insert("app_url", "https://x.test");
        let html = tera::Tera::one_off(&body, &ctx, true).unwrap();
        assert!(!html.contains("<script>") && !html.contains("<img") && !html.contains("\"><b>"), "{html}");
        assert!(html.contains("&lt;script&gt;"));
    }

    #[test]
    fn aliases() {
        let v = normalize_vars(json!({"reset_url": "u", "service": {"label": "L"}, "user": {"first_name": "A", "last_name": "B"}}));
        assert_eq!(v["url"], "u");
        assert_eq!(v["service_name"], "L");
        assert_eq!(v["client_name"], "A B");
    }

    #[test]
    fn text_alternative() {
        let t = html_to_text("<style>p{}</style><h1>Bonjour</h1><p>Voir <a href=\"https://x.y/z\">la facture</a> &amp; payer</p>");
        assert!(t.contains("Bonjour"));
        assert!(t.contains("la facture (https://x.y/z) & payer"));
        assert!(!t.contains("p{}"));
    }
}

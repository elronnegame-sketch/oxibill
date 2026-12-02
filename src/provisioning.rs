//! Orchestration du cycle de vie des services (agent provisioning).
//! Toutes ces fonctions mettent à jour `services.status`, écrivent dans `service_events`,
//! envoient les e-mails adéquats, et sont appelées par la facturation, l'admin et l'espace client.
//!
//! Concurrence : chaque opération de cycle de vie prend un verrou consultatif Postgres
//! (`pg_try_advisory_lock(NS, service_id)`) sur une connexion dédiée ; une seconde opération
//! simultanée sur le même service échoue immédiatement avec un message clair.
use anyhow::{anyhow, bail};
use serde_json::{json, Map, Value};
use sqlx::pool::PoolConnection;
use sqlx::Postgres;

use crate::crypto;
use crate::ippool;
use crate::mail;
use crate::models::{cfg_i64, IpAddress, IpPool, OsTemplate, Product, Server, Service, User};
use crate::modules::{self, ProvisionCtx, Provisioner};
use crate::settings;
use crate::state::AppState;

/// Espace de noms des verrous consultatifs (forme à deux clés `int4, int4`).
const LOCK_NS: i32 = 0x0B1_5E7;

// ---------------------------------------------------------------------------
// Verrou par service
// ---------------------------------------------------------------------------

struct ServiceLock {
    conn: Option<PoolConnection<Postgres>>,
    key: i32,
}

impl ServiceLock {
    async fn acquire(state: &AppState, service_id: i64) -> anyhow::Result<Self> {
        let mut conn = state.db.acquire().await?;
        let key = service_id as i32;
        let got: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1, $2)")
            .bind(LOCK_NS)
            .bind(key)
            .fetch_one(&mut *conn)
            .await?;
        if !got {
            bail!("Une opération est déjà en cours sur le service #{service_id}, réessayez dans quelques instants");
        }
        Ok(Self { conn: Some(conn), key })
    }

    async fn release(mut self) {
        if let Some(mut conn) = self.conn.take() {
            let ok = sqlx::query_scalar::<_, bool>("SELECT pg_advisory_unlock($1, $2)")
                .bind(LOCK_NS)
                .bind(self.key)
                .fetch_one(&mut *conn)
                .await
                .is_ok();
            if !ok {
                // Ne jamais rendre au pool une connexion qui détient peut-être encore le verrou.
                drop(conn.detach());
            }
        }
    }
}

impl Drop for ServiceLock {
    fn drop(&mut self) {
        // Future annulée ou panique : on ferme la connexion, Postgres libère le verrou de session.
        if let Some(conn) = self.conn.take() {
            drop(conn.detach());
        }
    }
}

/// Exécute `f` sous le verrou du service.
async fn with_lock<T, F>(state: &AppState, service_id: i64, f: F) -> anyhow::Result<T>
where
    F: std::future::Future<Output = anyhow::Result<T>>,
{
    let lock = ServiceLock::acquire(state, service_id).await?;
    let r = f.await;
    lock.release().await;
    r
}

// ---------------------------------------------------------------------------
// Chargement
// ---------------------------------------------------------------------------

async fn get_service(state: &AppState, id: i64) -> anyhow::Result<Service> {
    sqlx::query_as::<_, Service>("SELECT * FROM services WHERE id=$1")
        .bind(id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| anyhow!("Service #{id} introuvable"))
}

async fn get_product(state: &AppState, svc: &Service) -> anyhow::Result<Product> {
    let pid = svc.product_id.ok_or_else(|| anyhow!("Le service #{} n'est rattaché à aucun produit", svc.id))?;
    sqlx::query_as::<_, Product>("SELECT * FROM products WHERE id=$1")
        .bind(pid)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| anyhow!("Produit #{pid} introuvable"))
}

async fn get_user(state: &AppState, id: i64) -> anyhow::Result<User> {
    sqlx::query_as::<_, User>("SELECT * FROM users WHERE id=$1")
        .bind(id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| anyhow!("Client #{id} introuvable"))
}

async fn get_server(state: &AppState, id: i64) -> anyhow::Result<Option<Server>> {
    Ok(sqlx::query_as::<_, Server>("SELECT * FROM servers WHERE id=$1").bind(id).fetch_optional(&state.db).await?)
}

async fn get_template(state: &AppState, id: i64) -> anyhow::Result<Option<OsTemplate>> {
    Ok(sqlx::query_as::<_, OsTemplate>("SELECT * FROM os_templates WHERE id=$1")
        .bind(id)
        .fetch_optional(&state.db)
        .await?)
}

async fn get_pool(state: &AppState, id: Option<i64>) -> anyhow::Result<Option<IpPool>> {
    match id {
        Some(id) => Ok(sqlx::query_as::<_, IpPool>("SELECT * FROM ip_pools WHERE id=$1")
            .bind(id)
            .fetch_optional(&state.db)
            .await?),
        None => Ok(None),
    }
}

/// Module « sans panel » : le service n'existe que dans Oxibill.
fn is_manual(product: &Product) -> bool {
    product.module.is_empty() || product.module == "none"
}

/// Serveur + module d'un service déjà provisionné.
async fn module_for(state: &AppState, svc: &Service) -> anyhow::Result<(Server, Box<dyn Provisioner>)> {
    let sid = svc.server_id.ok_or_else(|| anyhow!("Aucun serveur n'est associé au service #{}", svc.id))?;
    let server = get_server(state, sid).await?.ok_or_else(|| anyhow!("Serveur #{sid} introuvable"))?;
    let module = modules::for_server(&server)?;
    Ok((server, module))
}

/// `product.module_config` fusionné avec `service.options` (les options écrasent).
fn merge_config(product: &Product, svc: &Service) -> Value {
    let mut cfg = match &product.module_config {
        Value::Object(m) => m.clone(),
        _ => Map::new(),
    };
    if let Value::Object(opts) = &svc.options {
        for (k, v) in opts {
            cfg.insert(k.clone(), v.clone());
        }
    }
    Value::Object(cfg)
}

fn ssh_keys(svc: &Service) -> Vec<String> {
    let mut keys = vec![];
    for k in ["ssh_keys", "ssh_key"] {
        match svc.options.get(k) {
            Some(Value::String(s)) => keys.extend(s.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from)),
            Some(Value::Array(a)) => keys.extend(a.iter().filter_map(|v| v.as_str()).map(|s| s.trim().to_string())),
            _ => {}
        }
    }
    keys.retain(|k| !k.is_empty());
    keys.dedup();
    keys
}

/// Hostname par défaut : `srv{id}.<domaine de site_url>`.
async fn default_hostname(state: &AppState, svc: &Service) -> String {
    // Le nom d'hôte vient du panier (saisie client) : on ne transmet aux panels qu'un FQDN valide.
    let h = svc.hostname.trim().trim_end_matches('.').to_ascii_lowercase();
    if valid_fqdn(&h) {
        return h;
    }
    let site_url = settings::general_str(&state.db, "site_url", &state.cfg.app_url).await;
    let domain = reqwest::Url::parse(&site_url)
        .ok()
        .and_then(|u| u.host_str().map(String::from))
        .filter(|h| h.parse::<std::net::IpAddr>().is_err() && h.contains('.'))
        .unwrap_or_else(|| "localdomain".to_string());
    let domain = domain.strip_prefix("www.").unwrap_or(&domain).to_string();
    format!("srv{}.{}", svc.id, domain)
}

/// Nom d'hôte acceptable (labels alphanumériques/tirets, 253 caractères max).
fn valid_fqdn(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 253
        && h.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

/// Pools IPv4/IPv6 effectifs : celui des adresses déjà attribuées, sinon celui du produit,
/// sinon le pool rattaché au serveur.
async fn resolve_pools(
    state: &AppState,
    product: &Product,
    server_id: Option<i64>,
    ips: &[IpAddress],
) -> anyhow::Result<(Option<IpPool>, Option<IpPool>)> {
    let mut out = (None, None);
    for fam in [4, 6] {
        let from_ip = ips.iter().find(|i| ippool::address_family(&i.address) == fam).map(|i| i.pool_id);
        let configured = if fam == 4 { product.ip_pool_id } else { product.ip_pool6_id };
        let mut pool = get_pool(state, from_ip.or(configured)).await?;
        if pool.is_none() {
            if let Some(sid) = server_id {
                pool = ippool::pool_for_server(&state.db, sid, fam).await?;
            }
        }
        if fam == 4 { out.0 = pool } else { out.1 = pool }
    }
    Ok(out)
}

/// Sélection du serveur pour un nouveau service.
/// Ordre : serveur déjà affecté au service, serveur du template choisi, serveur du produit,
/// puis le serveur actif du bon type le moins chargé respectant `max_services`.
async fn pick_server(state: &AppState, svc: &Service, product: &Product, template: Option<&OsTemplate>) -> anyhow::Result<Server> {
    let usable = |s: &Server| s.active && s.kind == product.module;
    for candidate in [svc.server_id, template.map(|t| t.server_id), product.server_id].into_iter().flatten() {
        if let Some(s) = get_server(state, candidate).await? {
            if usable(&s) {
                return Ok(s);
            }
        }
    }
    sqlx::query_as::<_, Server>(
        "SELECT s.* FROM servers s \
         LEFT JOIN LATERAL (SELECT COUNT(*) AS n FROM services x WHERE x.server_id=s.id \
                            AND x.status NOT IN ('terminated','cancelled')) c ON TRUE \
         WHERE s.active AND s.kind=$1 AND (s.max_services IS NULL OR c.n < s.max_services) \
         ORDER BY c.n ASC, s.id LIMIT 1",
    )
    .bind(&product.module)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| anyhow!("Aucun serveur « {} » actif et disponible (capacité atteinte ?)", product.module))
}

fn mail_vars(user: &User, svc: &Service, product: Option<&Product>, extra: Value) -> Value {
    let mut v = json!({
        "user": user,
        "service": svc,
        "product": product,
        "client_name": user.full_name(),
    });
    if let (Some(o), Value::Object(e)) = (v.as_object_mut(), extra) {
        o.extend(e);
    }
    v
}

fn service_name(svc: &Service, product: Option<&Product>) -> String {
    if !svc.label.is_empty() {
        svc.label.clone()
    } else if let Some(p) = product {
        p.name.clone()
    } else {
        format!("Service #{}", svc.id)
    }
}

/// L'erreur indique-t-elle que la ressource n'existe plus côté panel ?
fn is_not_found(e: &anyhow::Error) -> bool {
    let m = format!("{e:#}").to_lowercase();
    // « 404 » seul est trop large (une IP ou un port peut le contenir) : on exige « http 404 ».
    ["introuvable", "not found", "http 404", "does not exist", "n'existe pas", "no such", "not exist"]
        .iter()
        .any(|k| m.contains(k))
}

fn short_err(e: &anyhow::Error) -> String {
    format!("{e:#}").chars().take(2000).collect()
}

// ---------------------------------------------------------------------------
// Provisioning
// ---------------------------------------------------------------------------

/// Crée le service sur le panel (IP du pool, mot de passe, template), passe à `active` ou `failed`.
/// Idempotent : un service qui a déjà un `external_id` n'est pas recréé.
pub async fn provision(state: &AppState, service_id: i64) -> anyhow::Result<()> {
    with_lock(state, service_id, provision_locked(state, service_id)).await
}

async fn provision_locked(state: &AppState, service_id: i64) -> anyhow::Result<()> {
    let svc = get_service(state, service_id).await?;
    if svc.external_id.as_deref().is_some_and(|e| !e.is_empty()) {
        return Ok(());
    }
    match svc.status.as_str() {
        "terminated" | "cancelled" => bail!("Le service #{service_id} est résilié ou annulé"),
        "suspended" => bail!("Le service #{service_id} est suspendu"),
        "active" if svc.product_id.is_none() => return Ok(()),
        _ => {}
    }
    let user = get_user(state, svc.user_id).await?;
    let product = match get_product(state, &svc).await {
        Ok(p) => p,
        Err(e) => {
            fail(state, &svc, &[], &e).await;
            return Err(e);
        }
    };

    if is_manual(&product) {
        if svc.status != "active" {
            sqlx::query("UPDATE services SET status='active', last_error='', updated_at=now() WHERE id=$1")
                .bind(service_id)
                .execute(&state.db)
                .await?;
            event(state, service_id, None, "provision", "Service activé (sans module)").await;
            let svc = get_service(state, service_id).await?;
            mail::send_template(
                state,
                &user.email,
                "service_active",
                mail_vars(&user, &svc, Some(&product), json!({
                    "ip": "", "username": "", "password": "", "panel_url": "",
                    "service_name": service_name(&svc, Some(&product)),
                })),
            );
        }
        return Ok(());
    }

    let mut allocated: Vec<i64> = vec![];
    match provision_remote(state, &svc, &product, &user, &mut allocated).await {
        Ok(()) => Ok(()),
        Err(e) => {
            fail(state, &svc, &allocated, &e).await;
            Err(e)
        }
    }
}

/// Échec de provisioning : statut `failed`, `last_error`, libération des IP attribuées pendant
/// cette tentative, évènement et log.
async fn fail(state: &AppState, svc: &Service, allocated: &[i64], e: &anyhow::Error) {
    let msg = short_err(e);
    tracing::error!("provisioning du service #{} échoué : {msg}", svc.id);
    for id in allocated {
        if let Err(err) = ippool::release(&state.db, *id).await {
            tracing::error!("libération de l'IP #{id} (service #{}) : {err:#}", svc.id);
        }
    }
    let _ = sqlx::query("UPDATE services SET status='failed', last_error=$2, updated_at=now() WHERE id=$1")
        .bind(svc.id)
        .bind(&msg)
        .execute(&state.db)
        .await;
    event(state, svc.id, None, "provision.failed", &msg).await;
}

async fn provision_remote(
    state: &AppState,
    svc: &Service,
    product: &Product,
    user: &User,
    allocated: &mut Vec<i64>,
) -> anyhow::Result<()> {
    let template = match svc.template_id {
        Some(tid) => Some(get_template(state, tid).await?.ok_or_else(|| anyhow!("Modèle d'OS #{tid} introuvable"))?),
        None => None,
    };
    let server = pick_server(state, svc, product, template.as_ref()).await?;
    if let Some(t) = &template {
        if t.server_id != server.id {
            bail!("Le modèle « {} » n'appartient pas au serveur « {} »", t.name, server.name);
        }
    }
    sqlx::query("UPDATE services SET server_id=$2, status='provisioning', last_error='', updated_at=now() WHERE id=$1")
        .bind(svc.id)
        .bind(server.id)
        .execute(&state.db)
        .await?;
    event(state, svc.id, None, "provision.start", &format!("Installation sur « {} »", server.name)).await;

    let module = modules::for_server(&server)?;
    let config = merge_config(product, svc);

    // --- IP ---
    let mut ips = ippool::for_service(&state.db, svc.id).await?;
    let uses_pool = module.capabilities().uses_ip_pool;
    if uses_pool {
        let want4 = product.ipv4_count.max(0) as i64 + cfg_i64(&config, "extra_ipv4").unwrap_or(0).max(0);
        let want6 = product.ipv6_count.max(0) as i64 + cfg_i64(&config, "extra_ipv6").unwrap_or(0).max(0);
        for (fam, want) in [(4, want4), (6, want6)] {
            let have = ips.iter().filter(|i| ippool::address_family(&i.address) == fam).count() as i64;
            let missing = want - have;
            if missing <= 0 {
                continue;
            }
            let configured = if fam == 4 { product.ip_pool_id } else { product.ip_pool6_id };
            let pool_id = match configured {
                Some(id) => id,
                None => ippool::pool_for_server(&state.db, server.id, fam)
                    .await?
                    .map(|p| p.id)
                    .ok_or_else(|| anyhow!("Aucun pool IPv{fam} configuré pour ce produit ni rattaché au serveur « {} »", server.name))?,
            };
            let got = ippool::allocate(&state.db, pool_id, svc.id, missing as i32).await?;
            allocated.extend(got.iter().map(|i| i.id));
        }
        ips = ippool::for_service(&state.db, svc.id).await?;
    }
    let (pool4, pool6) = resolve_pools(state, product, Some(server.id), &ips).await?;

    // --- identité ---
    let password = crypto::random_password(16);
    let hostname = default_hostname(state, svc).await;
    if svc.hostname.trim() != hostname {
        sqlx::query("UPDATE services SET hostname=$2 WHERE id=$1").bind(svc.id).bind(&hostname).execute(&state.db).await?;
    }
    let mut service = get_service(state, svc.id).await?;
    service.hostname = hostname.clone();

    let ctx = ProvisionCtx {
        service,
        product: product.clone(),
        user: user.clone(),
        config,
        template,
        ips: ips.clone(),
        pool4,
        pool6,
        hostname,
        password: password.clone(),
        ssh_keys: ssh_keys(svc),
    };

    let result = module.create(&ctx).await?;
    if result.external_id.trim().is_empty() {
        bail!("Le module n'a renvoyé aucun identifiant distant");
    }

    // --- credentials (jamais de mot de passe en clair en base) ---
    let mut creds = match result.credentials {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    // Mot de passe : celui renvoyé par le module, sinon (VPS) le mot de passe root généré ;
    // un module de panel qui n'a pas changé le mot de passe (compte existant) n'en renvoie pas.
    let module_pw = creds.remove("password").and_then(|v| v.as_str().map(String::from)).filter(|s| !s.is_empty());
    let final_pw = match module_pw {
        Some(p) => p,
        None if uses_pool => password,
        None => String::new(),
    };
    if !final_pw.is_empty() {
        creds.insert("password_enc".into(), Value::String(crypto::encrypt(&state.cfg.app_key, &final_pw)));
    }
    let primary_ip = ips.first().map(|i| i.address.clone()).unwrap_or_default();
    if !creds.contains_key("ip") && !primary_ip.is_empty() {
        creds.insert("ip".into(), Value::String(primary_ip.clone()));
    }
    let username = creds.get("username").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let panel_url = creds.get("panel_url").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let ip_shown = creds.get("ip").and_then(|v| v.as_str()).unwrap_or(&primary_ip).to_string();

    sqlx::query(
        "UPDATE services SET external_id=$2, external_ref=$3, credentials=$4, status='active', last_error='', \
         updated_at=now() WHERE id=$1",
    )
    .bind(svc.id)
    .bind(result.external_id.trim())
    .bind(result.external_ref)
    .bind(Value::Object(creds))
    .execute(&state.db)
    .await?;
    event(state, svc.id, None, "provision", &format!("Service créé (identifiant distant {})", result.external_id.trim())).await;
    tracing::info!("service #{} provisionné sur « {} »", svc.id, server.name);

    let svc = get_service(state, svc.id).await?;
    mail::send_template(
        state,
        &user.email,
        "service_active",
        mail_vars(user, &svc, Some(product), json!({
            "ip": ip_shown,
            "ips": ips.iter().map(|i| i.address.clone()).collect::<Vec<_>>(),
            "username": username,
            "password": final_pw,
            "panel_url": panel_url,
            "hostname": svc.hostname,
            "service_name": service_name(&svc, Some(product)),
        })),
    );
    Ok(())
}

/// Lance `provision` en tâche de fond (ne bloque pas la requête).
pub fn spawn_provision(state: AppState, service_id: i64) {
    tokio::spawn(async move {
        if let Err(e) = provision(&state, service_id).await {
            tracing::error!("provisioning service {service_id}: {e:#}");
        }
    });
}

fn has_remote(svc: &Service) -> bool {
    svc.external_id.as_deref().is_some_and(|e| !e.is_empty())
}

pub async fn suspend(state: &AppState, service_id: i64, reason: &str) -> anyhow::Result<()> {
    with_lock(state, service_id, async {
        let svc = get_service(state, service_id).await?;
        match svc.status.as_str() {
            "terminated" | "cancelled" => bail!("Impossible de suspendre un service résilié"),
            "suspended" => {
                if !reason.is_empty() && reason != svc.suspend_reason {
                    sqlx::query("UPDATE services SET suspend_reason=$2, updated_at=now() WHERE id=$1")
                        .bind(service_id)
                        .bind(reason)
                        .execute(&state.db)
                        .await?;
                }
                return Ok(());
            }
            "active" => {}
            // pending / provisioning / failed : rien n'existe côté panel ; « suspendre » puis « réactiver »
            // un tel service le ferait passer `active` sans jamais avoir été créé.
            other => bail!("Seul un service actif peut être suspendu (statut actuel : {other})"),
        }
        let product = get_product(state, &svc).await.ok();
        if has_remote(&svc) && !product.as_ref().is_some_and(is_manual) {
            let (_, module) = module_for(state, &svc).await?;
            // Le module transmet le motif au panel : on lui passe le motif de cette suspension.
            let mut svc_for_module = svc.clone();
            svc_for_module.suspend_reason = reason.to_string();
            if let Err(e) = module.suspend(&svc_for_module).await {
                let msg = short_err(&e);
                sqlx::query("UPDATE services SET last_error=$2, updated_at=now() WHERE id=$1")
                    .bind(service_id)
                    .bind(&msg)
                    .execute(&state.db)
                    .await?;
                event(state, service_id, None, "suspend.failed", &msg).await;
                tracing::error!("suspension du service #{service_id} : {msg}");
                return Err(e);
            }
        }
        sqlx::query("UPDATE services SET status='suspended', suspend_reason=$2, last_error='', updated_at=now() WHERE id=$1")
            .bind(service_id)
            .bind(reason)
            .execute(&state.db)
            .await?;
        let label = if reason.is_empty() { "Service suspendu".to_string() } else { format!("Service suspendu : {reason}") };
        event(state, service_id, None, "suspend", &label).await;
        if let Ok(user) = get_user(state, svc.user_id).await {
            let svc = get_service(state, service_id).await?;
            mail::send_template(
                state,
                &user.email,
                "service_suspended",
                mail_vars(&user, &svc, product.as_ref(), json!({
                    "reason": reason,
                    "service_name": service_name(&svc, product.as_ref()),
                })),
            );
        }
        Ok(())
    })
    .await
}

pub async fn unsuspend(state: &AppState, service_id: i64) -> anyhow::Result<()> {
    with_lock(state, service_id, async {
        let svc = get_service(state, service_id).await?;
        if svc.status != "suspended" {
            if svc.status == "active" {
                return Ok(());
            }
            bail!("Le service #{service_id} n'est pas suspendu");
        }
        let product = get_product(state, &svc).await.ok();
        if has_remote(&svc) && !product.as_ref().is_some_and(is_manual) {
            let (_, module) = module_for(state, &svc).await?;
            if let Err(e) = module.unsuspend(&svc).await {
                let msg = short_err(&e);
                sqlx::query("UPDATE services SET last_error=$2, updated_at=now() WHERE id=$1")
                    .bind(service_id)
                    .bind(&msg)
                    .execute(&state.db)
                    .await?;
                event(state, service_id, None, "unsuspend.failed", &msg).await;
                tracing::error!("réactivation du service #{service_id} : {msg}");
                return Err(e);
            }
        }
        sqlx::query("UPDATE services SET status='active', suspend_reason='', last_error='', updated_at=now() WHERE id=$1")
            .bind(service_id)
            .execute(&state.db)
            .await?;
        event(state, service_id, None, "unsuspend", "Service réactivé").await;
        if let Ok(user) = get_user(state, svc.user_id).await {
            let svc = get_service(state, service_id).await?;
            mail::send_template(
                state,
                &user.email,
                "service_unsuspended",
                mail_vars(&user, &svc, product.as_ref(), json!({ "service_name": service_name(&svc, product.as_ref()) })),
            );
        }
        Ok(())
    })
    .await
}

/// Supprime sur le panel, libère les IP, status=terminated.
/// Un service déjà supprimé côté panel (« introuvable ») est résilié quand même.
pub async fn terminate(state: &AppState, service_id: i64) -> anyhow::Result<()> {
    with_lock(state, service_id, async {
        let svc = get_service(state, service_id).await?;
        if svc.status == "terminated" {
            return Ok(());
        }
        let product = get_product(state, &svc).await.ok();
        if has_remote(&svc) && !product.as_ref().is_some_and(is_manual) {
            match module_for(state, &svc).await {
                Ok((_, module)) => {
                    if let Err(e) = module.terminate(&svc).await {
                        if is_not_found(&e) {
                            tracing::warn!("service #{service_id} déjà absent du panel, résiliation locale : {e:#}");
                            event(state, service_id, None, "terminate.warning", &format!("Déjà supprimé côté panel : {}", short_err(&e))).await;
                        } else {
                            let msg = short_err(&e);
                            sqlx::query("UPDATE services SET last_error=$2, updated_at=now() WHERE id=$1")
                                .bind(service_id)
                                .bind(&msg)
                                .execute(&state.db)
                                .await?;
                            event(state, service_id, None, "terminate.failed", &msg).await;
                            tracing::error!("résiliation du service #{service_id} : {msg}");
                            return Err(e);
                        }
                    }
                }
                Err(e) if svc.server_id.is_none() || is_not_found(&e) => {
                    tracing::warn!("service #{service_id} : serveur absent, résiliation locale : {e:#}");
                    event(state, service_id, None, "terminate.warning", &short_err(&e)).await;
                }
                Err(e) => return Err(e),
            }
        }
        ippool::release_service(&state.db, service_id).await?;
        sqlx::query(
            "UPDATE services SET status='terminated', credentials='{}'::jsonb, last_error='', updated_at=now() WHERE id=$1",
        )
        .bind(service_id)
        .execute(&state.db)
        .await?;
        event(state, service_id, None, "terminate", "Service résilié").await;
        if let Ok(user) = get_user(state, svc.user_id).await {
            let svc = get_service(state, service_id).await?;
            mail::send_template(
                state,
                &user.email,
                "service_terminated",
                mail_vars(&user, &svc, product.as_ref(), json!({ "service_name": service_name(&svc, product.as_ref()) })),
            );
        }
        Ok(())
    })
    .await
}

/// Charge le module + le contexte complet d'un service (utilisé par l'espace client et l'admin).
pub async fn load(state: &AppState, service_id: i64) -> anyhow::Result<(Box<dyn Provisioner>, ProvisionCtx)> {
    let svc = get_service(state, service_id).await?;
    let product = get_product(state, &svc).await?;
    if is_manual(&product) {
        bail!("Ce service n'est géré par aucun module");
    }
    let user = get_user(state, svc.user_id).await?;
    let (server, module) = module_for(state, &svc).await?;
    let template = match svc.template_id {
        Some(tid) => get_template(state, tid).await?,
        None => None,
    };
    let ips = ippool::for_service(&state.db, svc.id).await?;
    let (pool4, pool6) = resolve_pools(state, &product, Some(server.id), &ips).await?;
    let ctx = ProvisionCtx {
        config: merge_config(&product, &svc),
        hostname: default_hostname(state, &svc).await,
        password: decrypt_password(state, &svc).unwrap_or_default(),
        ssh_keys: ssh_keys(&svc),
        service: svc,
        product,
        user,
        template,
        ips,
        pool4,
        pool6,
    };
    Ok((module, ctx))
}

/// Enregistre un évènement dans l'historique du service.
pub async fn event(state: &AppState, service_id: i64, user_id: Option<i64>, action: &str, message: &str) {
    let _ = sqlx::query("INSERT INTO service_events (service_id, user_id, action, message) VALUES ($1,$2,$3,$4)")
        .bind(service_id)
        .bind(user_id)
        .bind(action)
        .bind(message)
        .execute(&state.db)
        .await;
}

/// Réinstalle le service (nouveau template optionnel, nouveau mot de passe généré, mêmes IP).
/// Retourne le nouveau mot de passe en clair (déjà stocké chiffré dans credentials).
pub async fn reinstall(state: &AppState, service_id: i64, template_id: Option<i64>, by_user: Option<i64>) -> anyhow::Result<String> {
    reinstall_as(state, service_id, template_id, by_user, false).await
}

/// Variante de `reinstall` : `allow_hidden` autorise un modèle masqué (réservé à l'administration).
pub async fn reinstall_as(
    state: &AppState,
    service_id: i64,
    template_id: Option<i64>,
    by_user: Option<i64>,
    allow_hidden: bool,
) -> anyhow::Result<String> {
    with_lock(state, service_id, async {
        let (module, mut ctx) = load(state, service_id).await?;
        if ctx.service.status != "active" {
            bail!("Seul un service actif peut être réinstallé");
        }
        if !has_remote(&ctx.service) {
            bail!("Ce service n'a pas encore été créé sur le panel");
        }
        if let Some(tid) = template_id {
            let server_id = ctx.service.server_id.unwrap_or_default();
            let t = sqlx::query_as::<_, OsTemplate>("SELECT * FROM os_templates WHERE id=$1 AND server_id=$2 AND (visible OR $3)")
                .bind(tid)
                .bind(server_id)
                .bind(allow_hidden)
                .fetch_optional(&state.db)
                .await?
                .ok_or_else(|| anyhow!("Modèle d'OS invalide pour ce service"))?;
            ctx.template = Some(t);
        }
        let password = crypto::random_password(16);
        ctx.password = password.clone();
        if let Err(e) = module.reinstall(&ctx).await {
            let msg = short_err(&e);
            event(state, service_id, by_user, "reinstall.failed", &msg).await;
            tracing::error!("réinstallation du service #{service_id} : {msg}");
            return Err(e);
        }
        let mut creds = match ctx.service.credentials.clone() {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        creds.remove("password");
        creds.insert("password_enc".into(), Value::String(crypto::encrypt(&state.cfg.app_key, &password)));
        sqlx::query("UPDATE services SET template_id=$2, credentials=$3, last_error='', updated_at=now() WHERE id=$1")
            .bind(service_id)
            .bind(ctx.template.as_ref().map(|t| t.id))
            .bind(Value::Object(creds))
            .execute(&state.db)
            .await?;
        let tname = ctx.template.as_ref().map(|t| t.name.clone()).unwrap_or_else(|| "modèle actuel".into());
        event(state, service_id, by_user, "reinstall", &format!("Réinstallation lancée ({tname})")).await;
        Ok(password)
    })
    .await
}

/// Applique les ressources actuelles du produit/options au service distant (upgrade/downgrade).
pub async fn change_package(state: &AppState, service_id: i64) -> anyhow::Result<()> {
    with_lock(state, service_id, async {
        let svc = get_service(state, service_id).await?;
        if !matches!(svc.status.as_str(), "active" | "suspended") {
            bail!("Seul un service actif ou suspendu peut changer d'offre (statut actuel : {})", svc.status);
        }
        let product = get_product(state, &svc).await?;
        if is_manual(&product) || !has_remote(&svc) {
            event(state, service_id, None, "change_package", &format!("Offre modifiée : {}", product.name)).await;
            return Ok(());
        }
        let (module, ctx) = load(state, service_id).await?;
        if let Err(e) = module.change_package(&ctx).await {
            let msg = short_err(&e);
            sqlx::query("UPDATE services SET last_error=$2, updated_at=now() WHERE id=$1")
                .bind(service_id)
                .bind(&msg)
                .execute(&state.db)
                .await?;
            event(state, service_id, None, "change_package.failed", &msg).await;
            tracing::error!("changement d'offre du service #{service_id} : {msg}");
            return Err(e);
        }
        event(state, service_id, None, "change_package", &format!("Ressources mises à jour : {}", product.name)).await;
        Ok(())
    })
    .await
}

/// Mot de passe du service en clair (credentials.password_enc déchiffré).
pub fn decrypt_password(state: &AppState, svc: &crate::models::Service) -> Option<String> {
    svc.credentials
        .get("password_enc")
        .and_then(|v| v.as_str())
        .and_then(|e| crate::crypto::decrypt(&state.cfg.app_key, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detection_introuvable() {
        assert!(is_not_found(&anyhow!("Proxmox: 404 Not Found")));
        assert!(is_not_found(&anyhow!("VPS introuvable")));
        assert!(!is_not_found(&anyhow!("connexion refusée")));
        assert!(is_not_found(&anyhow!("Pterodactyl : échec (HTTP 404) : x")));
        assert!(!is_not_found(&anyhow!("HTTP 500 : bridge 10.0.40.4 indisponible")));
    }

    #[test]
    fn hostname_client_valide() {
        assert!(valid_fqdn("srv1.example.com"));
        assert!(valid_fqdn("vps"));
        assert!(!valid_fqdn("a b.example.com"));
        assert!(!valid_fqdn("x;rm -rf.example.com"));
        assert!(!valid_fqdn("-a.example.com"));
        assert!(!valid_fqdn("a..b"));
        assert!(!valid_fqdn(&"a".repeat(64)));
    }
}

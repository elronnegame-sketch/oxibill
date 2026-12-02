//! Module FeatherPanel (MythicalSystems).
//!
//! Toutes les routes utilisées existent dans `backend/app/routes/**` de FeatherPanel :
//! - admin : `/api/admin/{users,servers,realms,spells,nodes,allocations,vm-nodes,vm-instances}` ;
//! - utilisateur : `/api/user/servers/{uuidShort}/...` (power, command, jwt, resources,
//!   reinstall, fichiers, sauvegardes).
//!
//! Authentification : `Authorization: Bearer <clé privée du client API>` (AuthMiddleware).
//! Une clé appartenant à un compte qui a `admin.root` ou `admin.servers.*` passe le
//! `ServerMiddleware` (ServerGateway::canUserAccessServer) : la clé admin suffit donc pour les
//! routes `/api/user/servers/...`. `secret2` (optionnel) est utilisée à sa place pour ces routes.
//!
//! Réponses : `{"success":bool,"message":..,"data":..,"error_message":..,"error_code":..}`.
//!
//! Deux types de services :
//! - `game` : serveur Wings. external_id = id numérique, external_ref = uuidShort (8 car.).
//! - `vds`  : instance Proxmox (`vm-instances`). external_id = id d'instance,
//!   external_ref = `vds:<vmid>`.
use std::time::Duration;

use async_trait::async_trait;
use reqwest::Method;
use serde_json::{json, Value};

use super::{
    Backup, Capabilities, ConsoleInfo, Field, FileEntry, PowerAction, ProvisionCtx, ProvisionResult, Provisioner,
    RemoteTemplate, ServiceStatus,
};
use crate::models::{cfg_bool, cfg_i64, cfg_str, Server, Service, User};

/// Préfixe des external_ref de services VDS.
const VDS_PREFIX: &str = "vds:";
/// Préfixe des external_ref de templates VDS (os_templates).
const VM_TPL_PREFIX: &str = "vm:";

pub struct FeatherPanel {
    pub server: Server,
    pub http: reqwest::Client,
}

/// Erreur renvoyée par l'API FeatherPanel (`ApiResponse::error`).
#[derive(Debug, Clone)]
pub struct FpError {
    pub status: u16,
    pub code: String,
    pub message: String,
    pub data: Value,
}

impl std::fmt::Display for FpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.code.is_empty() {
            write!(f, "FeatherPanel HTTP {} : {}", self.status, self.message)
        } else {
            write!(f, "FeatherPanel HTTP {} [{}] : {}", self.status, self.code, self.message)
        }
    }
}
impl std::error::Error for FpError {}

/// Analyse une réponse JSON FeatherPanel ; renvoie `data` si `success`.
pub fn parse_envelope(status: u16, body: &str) -> Result<Value, FpError> {
    let v: Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(_) => {
            let snippet: String = body.chars().take(200).collect();
            return Err(FpError {
                status,
                code: String::new(),
                message: format!("réponse non JSON : {snippet}"),
                data: Value::Null,
            });
        }
    };
    let ok = v.get("success").and_then(|s| s.as_bool()).unwrap_or((200..300).contains(&status));
    if ok && (200..300).contains(&status) {
        return Ok(v.get("data").cloned().unwrap_or(Value::Null));
    }
    let message = v
        .get("error_message")
        .and_then(|m| m.as_str())
        .or_else(|| v.get("message").and_then(|m| m.as_str()))
        .unwrap_or("erreur inconnue")
        .to_string();
    let code = v.get("error_code").and_then(|c| c.as_str()).unwrap_or("").to_string();
    Err(FpError { status, code, message, data: v.get("data").cloned().unwrap_or(Value::Null) })
}

/// Code d'erreur FeatherPanel contenu dans une `anyhow::Error`, s'il y en a un.
fn fp_code(e: &anyhow::Error) -> Option<(u16, String)> {
    e.downcast_ref::<FpError>().map(|f| (f.status, f.code.clone()))
}

fn v_i64(v: &Value, key: &str) -> Option<i64> {
    cfg_i64(v, key)
}
fn v_str(v: &Value, key: &str) -> String {
    cfg_str(v, key).unwrap_or_default()
}
fn v_u64(v: &Value, key: &str) -> u64 {
    match v.get(key) {
        Some(Value::Number(n)) => n.as_u64().or_else(|| n.as_f64().map(|f| f.max(0.0) as u64)).unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<f64>().map(|f| f.max(0.0) as u64).unwrap_or(0),
        _ => 0,
    }
}
fn v_truthy(v: &Value, key: &str) -> bool {
    match v.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        Some(Value::String(s)) => matches!(s.as_str(), "1" | "true" | "on" | "yes"),
        _ => false,
    }
}

/// `docker_images` d'un spell : chaîne JSON (liste ou objet {label: image}) ou valeur JSON.
pub fn spell_docker_images(spell: &Value) -> Vec<String> {
    let raw = match spell.get("docker_images") {
        Some(Value::String(s)) => serde_json::from_str::<Value>(s).unwrap_or(Value::Null),
        Some(v) => v.clone(),
        None => Value::Null,
    };
    let vals: Vec<Value> = match raw {
        Value::Array(a) => a,
        Value::Object(o) => o.into_iter().map(|(_, v)| v).collect(),
        _ => vec![],
    };
    vals.into_iter()
        .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
        .filter(|s| !s.is_empty())
        .collect()
}

/// Équivalent de `Spell::resolveDefaultDockerImage`.
pub fn spell_default_image(spell: &Value) -> Option<String> {
    let images = spell_docker_images(spell);
    let def = v_str(spell, "default_docker_image");
    let def = def.trim();
    if !def.is_empty() && (images.is_empty() || images.iter().any(|i| i == def)) {
        return Some(def.to_string());
    }
    images.into_iter().next()
}

/// Nom d'utilisateur FeatherPanel valide (`^[a-zA-Z0-9_]+$`, 3 à 32 caractères).
pub fn make_username(email: &str, user_id: i64, suffix: &str) -> String {
    let local = email.split('@').next().unwrap_or("");
    let mut base: String = local
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' })
        .collect();
    base = base.trim_matches('_').to_string();
    if base.is_empty() {
        base = "client".into();
    }
    let tail = if suffix.is_empty() { format!("_{user_id}") } else { format!("_{user_id}{suffix}") };
    let max_base = 32usize.saturating_sub(tail.len()).max(1);
    base.truncate(max_base);
    let mut out = format!("{base}{tail}");
    while out.len() < 3 {
        out.push('0');
    }
    out.truncate(32);
    out
}

/// Payload `PUT /api/admin/users` (UsersController::create).
pub fn build_user_payload(user: &User, password: &str, username: &str) -> Value {
    let first = if user.first_name.trim().is_empty() { "Client".to_string() } else { user.first_name.trim().chars().take(64).collect() };
    let last = if user.last_name.trim().is_empty() { "Oxibill".to_string() } else { user.last_name.trim().chars().take(64).collect() };
    json!({
        "username": username,
        "first_name": first,
        "last_name": last,
        "email": user.email,
        "password": password,
        "external_id": format!("oxibill-user-{}", user.id),
    })
}

/// Valeurs des variables d'un spell : défauts du spell écrasés par l'objet `environment` du produit.
pub fn merge_variables(spell_vars: &[Value], overrides: &Value) -> serde_json::Map<String, Value> {
    let mut out = serde_json::Map::new();
    for sv in spell_vars {
        let env = v_str(sv, "env_variable");
        if env.is_empty() {
            continue;
        }
        let def = sv.get("default_value").and_then(|d| d.as_str()).unwrap_or("").to_string();
        out.insert(env, Value::String(def));
    }
    if let Some(o) = overrides.as_object() {
        for (k, v) in o {
            let s = match v {
                Value::String(s) => s.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            };
            out.insert(k.clone(), Value::String(s));
        }
    }
    out
}

/// `environment` du produit : objet JSON ou chaîne JSON.
fn env_overrides(config: &Value) -> Value {
    match config.get("environment") {
        Some(Value::Object(o)) => Value::Object(o.clone()),
        Some(Value::String(s)) if !s.trim().is_empty() => serde_json::from_str(s).unwrap_or(Value::Null),
        _ => Value::Null,
    }
}

/// Limites de ressources d'un serveur Wings (utilisées à la création et au changement d'offre).
pub fn build_limits(config: &Value) -> serde_json::Map<String, Value> {
    let mut m = serde_json::Map::new();
    m.insert("memory".into(), json!(v_i64(config, "memory").unwrap_or(1024).max(0)));
    m.insert("swap".into(), json!(v_i64(config, "swap").unwrap_or(0).max(-1)));
    m.insert("disk".into(), json!(v_i64(config, "disk").unwrap_or(5120).max(0)));
    m.insert("io".into(), json!(v_i64(config, "io").unwrap_or(500).clamp(10, 1000)));
    m.insert("cpu".into(), json!(v_i64(config, "cpu").unwrap_or(100).max(0)));
    let threads = v_str(config, "threads");
    m.insert("threads".into(), if threads.trim().is_empty() { Value::Null } else { json!(threads.trim()) });
    m.insert("database_limit".into(), json!(v_i64(config, "database_limit").unwrap_or(0).max(0)));
    m.insert("allocation_limit".into(), json!(v_i64(config, "allocation_limit").unwrap_or(0).max(0)));
    m.insert("backup_limit".into(), json!(v_i64(config, "backup_limit").unwrap_or(0).max(0)));
    m
}

/// Payload `PUT /api/admin/servers` (ServersController::create).
#[allow(clippy::too_many_arguments)]
pub fn build_server_payload(
    name: &str,
    description: &str,
    owner_id: i64,
    node_id: i64,
    allocation_id: i64,
    realm_id: i64,
    spell_id: i64,
    image: &str,
    startup: &str,
    variables: serde_json::Map<String, Value>,
    config: &Value,
    external_id: &str,
) -> Value {
    let mut p = build_limits(config);
    let name: String = if name.trim().is_empty() { "Serveur".into() } else { name.trim().chars().take(191).collect() };
    p.insert("name".into(), json!(name));
    p.insert("description".into(), json!(description));
    p.insert("owner_id".into(), json!(owner_id));
    p.insert("node_id".into(), json!(node_id));
    p.insert("allocation_id".into(), json!(allocation_id));
    p.insert("realms_id".into(), json!(realm_id));
    p.insert("spell_id".into(), json!(spell_id));
    p.insert("image".into(), json!(image));
    p.insert("startup".into(), json!(startup));
    p.insert("variables".into(), Value::Object(variables));
    p.insert("skip_scripts".into(), json!(cfg_bool(config, "skip_scripts")));
    p.insert("oom_killer".into(), json!(config.get("oom_killer").map(|_| cfg_bool(config, "oom_killer")).unwrap_or(true)));
    p.insert("external_id".into(), json!(external_id));
    Value::Object(p)
}

/// Payload `PUT /api/admin/vm-instances` (VmInstancesController::create).
#[allow(clippy::too_many_arguments)]
pub fn build_vm_payload(
    vm_node_id: i64,
    template_id: i64,
    config: &Value,
    hostname: &str,
    user_uuid: &str,
    ci_password: &str,
    external_id: &str,
) -> Value {
    let mut p = serde_json::Map::new();
    p.insert("vm_node_id".into(), json!(vm_node_id));
    p.insert("template_id".into(), json!(template_id));
    p.insert("memory".into(), json!(v_i64(config, "vm_memory").unwrap_or(1024).max(128)));
    p.insert("cpus".into(), json!(v_i64(config, "vm_cpus").unwrap_or(1).max(1)));
    p.insert("cores".into(), json!(v_i64(config, "vm_cores").unwrap_or(1).max(1)));
    p.insert("disk".into(), json!(v_i64(config, "vm_disk").unwrap_or(10).max(1)));
    for (k, key) in [("storage", "vm_storage"), ("bridge", "vm_bridge"), ("pve_node", "vm_pve_node")] {
        if let Some(s) = cfg_str(config, key) {
            p.insert(k.into(), json!(s));
        }
    }
    p.insert("on_boot".into(), json!(true));
    p.insert("backup_limit".into(), json!(v_i64(config, "vm_backup_limit").unwrap_or(0).clamp(0, 100)));
    if !hostname.trim().is_empty() {
        p.insert("hostname".into(), json!(hostname.trim()));
    }
    p.insert("user_uuid".into(), json!(user_uuid));
    p.insert("ci_user".into(), json!(cfg_str(config, "vm_ci_user").unwrap_or_else(|| "root".into())));
    p.insert("ci_password".into(), json!(ci_password));
    p.insert("external_id".into(), json!(external_id));
    p.insert("notes".into(), json!("Créé par Oxibill"));
    Value::Object(p)
}

/// Convertit une entrée de listing Wings (`contents[]`) en `FileEntry`.
pub fn parse_file_entry(e: &Value) -> Option<FileEntry> {
    let mut name = v_str(e, "name");
    if name.is_empty() {
        let p = v_str(e, "path");
        name = p.rsplit('/').next().unwrap_or("").to_string();
    }
    if name.is_empty() {
        return None;
    }
    let is_dir = if e.get("directory").is_some() {
        v_truthy(e, "directory")
    } else if e.get("is_directory").is_some() {
        v_truthy(e, "is_directory")
    } else if e.get("file").is_some() || e.get("is_file").is_some() {
        !(v_truthy(e, "file") || v_truthy(e, "is_file"))
    } else {
        v_str(e, "mime") == "inode/directory"
    };
    Some(FileEntry {
        name,
        is_dir,
        size: v_u64(e, "size"),
        modified: v_str(e, "modified"),
        mime: v_str(e, "mime"),
    })
}

/// Extrait la liste `contents` (ou variantes) d'une réponse `GET /files`.
pub fn parse_file_list(data: &Value) -> Vec<FileEntry> {
    let arr = ["contents", "entries", "files"]
        .iter()
        .find_map(|k| data.get(*k).and_then(|v| v.as_array()))
        .or_else(|| data.as_array());
    let mut out: Vec<FileEntry> = arr.map(|a| a.iter().filter_map(parse_file_entry).collect()).unwrap_or_default();
    out.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    out
}

/// Liste de sauvegardes (`GET /backups` → `data.data[]`).
pub fn parse_backups(data: &Value) -> Vec<Backup> {
    let arr = data.get("data").and_then(|v| v.as_array()).or_else(|| data.as_array());
    arr.map(|a| {
        a.iter()
            .map(|b| Backup {
                id: v_str(b, "uuid"),
                name: v_str(b, "name"),
                size: v_u64(b, "bytes"),
                created_at: v_str(b, "created_at"),
                completed: v_truthy(b, "is_successful") || b.get("completed_at").map(|c| !c.is_null()).unwrap_or(false),
            })
            .filter(|b| !b.id.is_empty())
            .collect()
    })
    .unwrap_or_default()
}

/// État Wings → état Oxibill.
pub fn map_game_state(s: &str) -> String {
    match s {
        "running" => "running",
        "offline" | "stopped" => "stopped",
        "starting" => "starting",
        "stopping" => "stopping",
        "installing" => "installing",
        "suspended" => "suspended",
        "" => "unknown",
        _ => "unknown",
    }
    .to_string()
}

/// `GET /api/user/servers/{uuidShort}/resources` → ServiceStatus.
pub fn parse_game_resources(data: &Value) -> ServiceStatus {
    let limits = data.get("limits").cloned().unwrap_or(Value::Null);
    let mib = 1024 * 1024;
    let cpu_limit = v_u64(&limits, "cpu");
    ServiceStatus {
        state: map_game_state(&v_str(data, "state")),
        cpu_percent: data.get("cpu_absolute").and_then(|c| c.as_f64()).unwrap_or(0.0),
        cpu_cores: if cpu_limit > 0 { cpu_limit as f64 / 100.0 } else { 0.0 },
        mem_used: v_u64(data, "memory_bytes"),
        mem_total: v_u64(&limits, "memory_mb") * mib,
        disk_used: v_u64(data, "disk_bytes"),
        disk_total: v_u64(&limits, "disk_mb") * mib,
        net_in: 0,
        net_out: 0,
        uptime: 0,
        extra: Value::Null,
    }
}

/// Statut Proxmox (`GET /api/admin/vm-instances/{id}/status` → `data.status`).
pub fn parse_vm_status(st: &Value) -> ServiceStatus {
    let state = match v_str(st, "status").as_str() {
        "running" => "running",
        "stopped" => "stopped",
        _ => "unknown",
    };
    let cpus = st.get("cpus").and_then(|c| c.as_f64()).unwrap_or(0.0);
    ServiceStatus {
        state: state.into(),
        cpu_percent: st.get("cpu").and_then(|c| c.as_f64()).unwrap_or(0.0) * 100.0,
        cpu_cores: cpus,
        mem_used: v_u64(st, "mem"),
        mem_total: v_u64(st, "maxmem"),
        disk_used: v_u64(st, "disk"),
        disk_total: v_u64(st, "maxdisk"),
        net_in: v_u64(st, "netin"),
        net_out: v_u64(st, "netout"),
        uptime: v_u64(st, "uptime"),
        extra: Value::Null,
    }
}

/// Ticket VNC (`GET /api/admin/vm-instances/{id}/vnc-ticket`) → ConsoleInfo.
/// - mode « proxy via panel » (`/vnc-proxy/{token}`) : WebSocket utilisable directement ;
/// - `pve_redirect_url` : lien externe noVNC Proxmox ;
/// - sinon le WebSocket Proxmox direct exige un cookie PVEAuthCookie que l'API ne fournit pas.
pub fn parse_vnc_ticket(data: &Value, verify_tls: bool) -> anyhow::Result<ConsoleInfo> {
    let wss = v_str(data, "wss_url");
    let ticket = v_str(data, "ticket");
    if wss.contains("/vnc-proxy/") {
        return Ok(ConsoleInfo::Vnc {
            ws_url: wss,
            headers: vec![],
            password: if ticket.is_empty() { None } else { Some(ticket) },
            verify_tls,
        });
    }
    let redirect = v_str(data, "pve_redirect_url");
    if !redirect.is_empty() {
        return Ok(ConsoleInfo::External { url: redirect });
    }
    anyhow::bail!(
        "Console VNC indisponible : activez « VNC proxy via panel » (ou la redirection noVNC Proxmox) dans les réglages FeatherPanel"
    )
}

impl FeatherPanel {
    pub fn new(server: Server) -> Self {
        let http = super::http_client(server.verify_tls);
        Self { server, http }
    }

    fn api_url(&self, path: &str) -> String {
        format!("{}{}", self.server.base_url(), path)
    }

    /// Clé pour les routes `/api/user/...` : `secret2` si renseignée, sinon la clé admin.
    fn key(&self, user_scope: bool) -> &str {
        if user_scope && !self.server.secret2.trim().is_empty() {
            self.server.secret2.trim()
        } else {
            self.server.secret.trim()
        }
    }

    fn panel_origin(&self) -> String {
        self.server
            .cfg_str("panel_url")
            .map(|s| s.trim_end_matches('/').to_string())
            .unwrap_or_else(|| self.server.base_url())
    }

    /// Mode par défaut du panel (server config `mode`).
    fn default_kind(&self) -> &'static str {
        if self.server.cfg_str("mode").as_deref() == Some("vds") { "vds" } else { "game" }
    }

    async fn call(&self, method: Method, path: &str, body: Option<&Value>, user_scope: bool) -> anyhow::Result<Value> {
        let mut rb = self
            .http
            .request(method, self.api_url(path))
            .bearer_auth(self.key(user_scope))
            .header("Accept", "application/json");
        if let Some(b) = body {
            rb = rb.json(b);
        }
        let resp = rb.send().await?;
        let status = resp.status().as_u16();
        let text = resp.text().await?;
        parse_envelope(status, &text).map_err(anyhow::Error::new)
    }

    async fn get(&self, path: &str) -> anyhow::Result<Value> {
        self.call(Method::GET, path, None, false).await
    }
    async fn uget(&self, path: &str) -> anyhow::Result<Value> {
        self.call(Method::GET, path, None, true).await
    }

    fn game_ref(svc: &Service) -> anyhow::Result<&str> {
        match svc.external_ref.as_deref() {
            Some(r) if !r.is_empty() && !r.starts_with(VDS_PREFIX) => Ok(r),
            _ => anyhow::bail!("Service sans identifiant FeatherPanel (uuidShort)"),
        }
    }
    fn ext_id(svc: &Service) -> anyhow::Result<i64> {
        svc.external_id
            .as_deref()
            .and_then(|s| s.trim().parse().ok())
            .ok_or_else(|| anyhow::anyhow!("Service sans identifiant FeatherPanel"))
    }
    fn is_vds(svc: &Service) -> bool {
        svc.external_ref.as_deref().map(|r| r.starts_with(VDS_PREFIX)).unwrap_or(false)
    }
    fn user_path(svc: &Service, rest: &str) -> anyhow::Result<String> {
        Ok(format!("/api/user/servers/{}{}", urlencoding::encode(Self::game_ref(svc)?), rest))
    }

    fn service_kind(&self, ctx: &ProvisionCtx) -> &'static str {
        if let Some(t) = &ctx.template {
            if t.external_ref.starts_with(VM_TPL_PREFIX) {
                return "vds";
            }
        }
        match cfg_str(&ctx.config, "kind").as_deref() {
            Some("vds") => "vds",
            Some("game") => "game",
            _ => self.default_kind(),
        }
    }

    /// Cherche l'utilisateur par e-mail ou le crée. Renvoie (id, uuid, username, créé ?).
    async fn ensure_user(&self, user: &User, password: &str) -> anyhow::Result<(i64, String, String, bool)> {
        let q = format!("/api/admin/users?search={}&limit=50", urlencoding::encode(&user.email));
        let data = self.get(&q).await?;
        if let Some(arr) = data.get("users").and_then(|u| u.as_array()) {
            if let Some(u) = arr.iter().find(|u| v_str(u, "email").eq_ignore_ascii_case(&user.email)) {
                let id = v_i64(u, "id").unwrap_or(0);
                let uuid = v_str(u, "uuid");
                if id > 0 && !uuid.is_empty() {
                    return Ok((id, uuid, v_str(u, "username"), false));
                }
            }
        }
        let mut suffix = String::new();
        for attempt in 0..3 {
            let username = make_username(&user.email, user.id, &suffix);
            let payload = build_user_payload(user, password, &username);
            match self.call(Method::PUT, "/api/admin/users", Some(&payload), false).await {
                Ok(d) => {
                    let id = v_i64(&d, "user_id").unwrap_or(0);
                    let uuid = v_str(&d, "uuid");
                    anyhow::ensure!(id > 0 && !uuid.is_empty(), "Réponse de création d'utilisateur inattendue");
                    return Ok((id, uuid, username, true));
                }
                Err(e) => match fp_code(&e) {
                    Some((_, c)) if c == "USERNAME_ALREADY_EXISTS" && attempt < 2 => {
                        suffix = format!("{}", chrono::Utc::now().timestamp_subsec_micros() % 10000);
                    }
                    Some((_, c)) if c == "EXTERNAL_ID_IN_USE" || c == "EXTERNAL_ID_ALREADY_EXISTS" => {
                        let d = self
                            .get(&format!("/api/admin/users/external/{}", urlencoding::encode(&format!("oxibill-user-{}", user.id))))
                            .await?;
                        let u = d.get("user").cloned().unwrap_or(d);
                        return Ok((v_i64(&u, "id").unwrap_or(0), v_str(&u, "uuid"), v_str(&u, "username"), false));
                    }
                    _ => return Err(e),
                },
            }
        }
        anyhow::bail!("Impossible de créer l'utilisateur FeatherPanel")
    }

    async fn fetch_spell(&self, spell_id: i64) -> anyhow::Result<Value> {
        let d = self.get(&format!("/api/admin/spells/{spell_id}")).await?;
        Ok(d.get("spell").cloned().unwrap_or(d))
    }
    async fn fetch_spell_vars(&self, spell_id: i64) -> anyhow::Result<Vec<Value>> {
        let d = self.get(&format!("/api/admin/spells/{spell_id}/variables")).await?;
        Ok(d.get("variables").and_then(|v| v.as_array()).cloned().unwrap_or_default())
    }

    /// Spell, realm, image, startup effectifs (template > config produit > spell).
    async fn resolve_spell(&self, ctx: &ProvisionCtx) -> anyhow::Result<(i64, i64, String, String, serde_json::Map<String, Value>)> {
        let tpl_cfg = ctx.template.as_ref().map(|t| t.config.clone()).unwrap_or(Value::Null);
        let spell_id = ctx
            .template
            .as_ref()
            .and_then(|t| t.external_ref.trim().parse::<i64>().ok())
            .or_else(|| v_i64(&ctx.config, "spell_id"))
            .filter(|i| *i > 0)
            .ok_or_else(|| anyhow::anyhow!("Aucun spell configuré (template ou champ produit spell_id)"))?;
        let spell = self.fetch_spell(spell_id).await?;
        let realm_id = v_i64(&spell, "realm_id")
            .or_else(|| v_i64(&tpl_cfg, "realm_id"))
            .or_else(|| v_i64(&ctx.config, "realm_id"))
            .unwrap_or(0);
        // L'image / le startup du produit ne s'appliquent que si le spell n'a pas été changé via un template.
        let from_template = ctx.template.is_some();
        let image = (if from_template { None } else { cfg_str(&ctx.config, "docker_image") })
            .or_else(|| cfg_str(&tpl_cfg, "docker_image"))
            .or_else(|| spell_default_image(&spell))
            .unwrap_or_default();
        let startup = (if from_template { None } else { cfg_str(&ctx.config, "startup") })
            .or_else(|| cfg_str(&tpl_cfg, "startup"))
            .unwrap_or_else(|| v_str(&spell, "startup"));
        let vars = self.fetch_spell_vars(spell_id).await.unwrap_or_default();
        let variables = merge_variables(&vars, &env_overrides(&ctx.config));
        Ok((spell_id, realm_id, image, startup, variables))
    }

    async fn create_game(&self, ctx: &ProvisionCtx) -> anyhow::Result<ProvisionResult> {
        let node_id = v_i64(&ctx.config, "node_id").filter(|n| *n > 0).ok_or_else(|| anyhow::anyhow!("Champ produit node_id manquant"))?;
        let (owner_id, _owner_uuid, username, created) = self.ensure_user(&ctx.user, &ctx.password).await?;
        let (spell_id, realm_id, image, startup, variables) = self.resolve_spell(ctx).await?;
        anyhow::ensure!(realm_id > 0, "Realm introuvable pour le spell {spell_id}");
        anyhow::ensure!(!image.is_empty(), "Aucune image Docker pour le spell {spell_id}");
        let external_id = format!("oxibill-{}", ctx.service.id);
        let name = if !ctx.hostname.trim().is_empty() {
            ctx.hostname.clone()
        } else if !ctx.service.label.trim().is_empty() {
            ctx.service.label.clone()
        } else {
            format!("{} #{}", ctx.product.name, ctx.service.id)
        };

        let mut server_id: Option<i64> = None;
        let mut page = 1;
        for _ in 0..5 {
            let alloc = self
                .get(&format!("/api/admin/allocations/available?node_id={node_id}&limit=1&page={page}"))
                .await?;
            let a = alloc
                .get("allocations")
                .and_then(|a| a.as_array())
                .and_then(|a| a.first())
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("Aucune allocation libre sur le node {node_id}"))?;
            let allocation_id = v_i64(&a, "id").unwrap_or(0);
            let payload = build_server_payload(
                &name,
                &format!("Service Oxibill #{}", ctx.service.id),
                owner_id,
                node_id,
                allocation_id,
                realm_id,
                spell_id,
                &image,
                &startup,
                variables.clone(),
                &ctx.config,
                &external_id,
            );
            match self.call(Method::PUT, "/api/admin/servers", Some(&payload), false).await {
                Ok(d) => {
                    server_id = v_i64(&d, "server_id");
                    break;
                }
                Err(e) => match e.downcast_ref::<FpError>() {
                    Some(f) if f.code == "ALLOCATION_IN_USE" => {
                        page += 1;
                    }
                    Some(f) if f.code == "EXTERNAL_ID_IN_USE" => {
                        server_id = v_i64(&f.data, "server_id");
                        break;
                    }
                    _ => return Err(e),
                },
            }
        }
        let server_id = server_id.ok_or_else(|| anyhow::anyhow!("Création du serveur FeatherPanel échouée"))?;
        let srv = self.get(&format!("/api/admin/servers/{server_id}")).await?;
        let uuid_short = v_str(&srv, "uuidShort");
        anyhow::ensure!(!uuid_short.is_empty(), "uuidShort absent de la réponse FeatherPanel");
        let alloc = srv.get("allocation").cloned().unwrap_or(Value::Null);
        let ip = {
            let host = cfg_str(&alloc, "ip_alias").unwrap_or_else(|| v_str(&alloc, "ip"));
            let port = v_str(&alloc, "port");
            if host.is_empty() { String::new() } else { format!("{host}:{port}") }
        };
        let mut creds = json!({
            "username": username,
            "email": ctx.user.email,
            "panel_url": format!("{}/server/{}", self.panel_origin(), uuid_short),
            "ip": ip,
        });
        if let Some(sftp) = srv.get("sftp") {
            creds["sftp"] = json!(format!("{}:{}", v_str(sftp, "host"), v_str(sftp, "port")));
            creds["sftp_username"] = json!(v_str(sftp, "username"));
        }
        if created {
            creds["password"] = json!(ctx.password);
        } else {
            creds["note"] = json!("Compte FeatherPanel existant : utilisez votre mot de passe actuel");
        }
        Ok(ProvisionResult { external_id: server_id.to_string(), external_ref: Some(uuid_short), credentials: creds })
    }

    async fn create_vds(&self, ctx: &ProvisionCtx) -> anyhow::Result<ProvisionResult> {
        let tpl_cfg = ctx.template.as_ref().map(|t| t.config.clone()).unwrap_or(Value::Null);
        let template_id = ctx
            .template
            .as_ref()
            .and_then(|t| t.external_ref.strip_prefix(VM_TPL_PREFIX).and_then(|s| s.parse::<i64>().ok()))
            .or_else(|| v_i64(&ctx.config, "vm_template_id"))
            .filter(|i| *i > 0)
            .ok_or_else(|| anyhow::anyhow!("Aucun template VM (template ou champ produit vm_template_id)"))?;
        let vm_node_id = v_i64(&ctx.config, "vm_node_id")
            .or_else(|| v_i64(&tpl_cfg, "vm_node_id"))
            .filter(|i| *i > 0)
            .ok_or_else(|| anyhow::anyhow!("Champ produit vm_node_id manquant"))?;
        let (_uid, user_uuid, username, created) = self.ensure_user(&ctx.user, &ctx.password).await?;
        let external_id = format!("oxibill-{}", ctx.service.id);
        let payload = build_vm_payload(vm_node_id, template_id, &ctx.config, &ctx.hostname, &user_uuid, &ctx.password, &external_id);

        let mut creation_id: Option<String> = None;
        let mut instance: Option<Value> = None;
        match self.call(Method::PUT, "/api/admin/vm-instances", Some(&payload), false).await {
            Ok(d) => creation_id = Some(v_str(&d, "creation_id")),
            Err(e) => match e.downcast_ref::<FpError>() {
                Some(f) if f.code == "CREATION_IN_PROGRESS" => creation_id = Some(v_str(&f.data, "creation_id")),
                Some(f) if f.code == "EXTERNAL_ID_IN_USE" => {
                    let id = v_i64(&f.data, "instance_id").unwrap_or(0);
                    let d = self.get(&format!("/api/admin/vm-instances/{id}")).await?;
                    instance = d.get("instance").cloned();
                }
                _ => return Err(e),
            },
        }
        if instance.is_none() {
            let cid = creation_id.filter(|c| !c.is_empty()).ok_or_else(|| anyhow::anyhow!("creation_id absent"))?;
            // Création asynchrone (clone Proxmox) : on attend jusqu'à ~15 min.
            for _ in 0..180 {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let st = match self.get(&format!("/api/admin/vm-instances/creation-status/{}", urlencoding::encode(&cid))).await {
                    Ok(s) => s,
                    Err(e) => {
                        // Tâche purgée après succès : on retrouve l'instance par external_id.
                        if matches!(fp_code(&e), Some((404, _))) {
                            if let Ok(d) = self.get(&format!("/api/admin/vm-instances/external/{}", urlencoding::encode(&external_id))).await {
                                instance = d.get("instance").cloned().or(Some(d));
                                break;
                            }
                        }
                        continue;
                    }
                };
                match v_str(&st, "status").as_str() {
                    "active" => {
                        instance = st.get("instance").cloned();
                        break;
                    }
                    "failed" => anyhow::bail!("Création de la VM échouée : {}", v_str(&st, "error")),
                    _ => {}
                }
            }
        }
        let inst = instance.filter(|i| i.is_object()).ok_or_else(|| anyhow::anyhow!("Délai dépassé pour la création de la VM"))?;
        let id = v_i64(&inst, "id").unwrap_or(0);
        anyhow::ensure!(id > 0, "Identifiant d'instance VM absent");
        let mut creds = json!({
            "username": cfg_str(&ctx.config, "vm_ci_user").unwrap_or_else(|| "root".into()),
            "password": ctx.password,
            "ip": v_str(&inst, "ip_address"),
            "panel_url": format!("{}/vds/{}", self.panel_origin(), id),
            "panel_username": username,
        });
        if !created {
            creds["panel_note"] = json!("Compte FeatherPanel existant : utilisez votre mot de passe actuel");
        }
        Ok(ProvisionResult {
            external_id: id.to_string(),
            external_ref: Some(format!("{VDS_PREFIX}{}", v_str(&inst, "vmid"))),
            credentials: creds,
        })
    }

    async fn admin_server(&self, svc: &Service) -> anyhow::Result<Value> {
        self.get(&format!("/api/admin/servers/{}", Self::ext_id(svc)?)).await
    }

    fn suspension_reason(svc: &Service) -> String {
        let r = svc.suspend_reason.trim();
        if r.chars().count() >= 3 { r.chars().take(2000).collect() } else { "Suspendu par Oxibill (facturation)".into() }
    }
}

#[async_trait]
impl Provisioner for FeatherPanel {
    fn kind(&self) -> &'static str {
        "featherpanel"
    }

    fn capabilities(&self) -> Capabilities {
        if self.default_kind() == "vds" {
            Capabilities {
                power: true,
                console: "vnc",
                reinstall: true,
                templates: true,
                stats: true,
                files: false,
                command: false,
                backups: false,
                reset_password: false,
                hostname: false,
                rdns: false,
                uses_ip_pool: false,
            }
        } else {
            Capabilities {
                power: true,
                console: "terminal",
                reinstall: true,
                templates: true,
                stats: true,
                files: true,
                command: true,
                backups: true,
                reset_password: true,
                hostname: false,
                rdns: false,
                uses_ip_pool: false,
            }
        }
    }

    fn server_fields(&self) -> Vec<Field> {
        vec![
            Field::new("mode", "Type de services", "select")
                .default("game")
                .choices(vec![("game", "Serveurs de jeux (Wings)"), ("vds", "VDS (Proxmox via FeatherPanel)")])
                .help("Détermine les capacités affichées (console terminal ou VNC, fichiers, sauvegardes)."),
            Field::new("panel_url", "URL publique du panel", "text")
                .help("APP_URL de FeatherPanel, envoyée comme en-tête Origin à Wings. Vide = URL de connexion."),
        ]
    }

    fn product_fields(&self) -> Vec<Field> {
        vec![
            Field::new("kind", "Type", "select")
                .choices(vec![("", "Selon le serveur"), ("game", "Serveur de jeu (Wings)"), ("vds", "VDS (vm-instances)")]),
            // --- Jeux ---
            Field::new("node_id", "Node (ID)", "number").help("Jeux : node Wings où chercher une allocation libre."),
            Field::new("realm_id", "Realm (ID)", "number").help("Jeux : facultatif, déduit du spell."),
            Field::new("spell_id", "Spell (ID)", "number").help("Jeux : utilisé si aucun template n'est choisi."),
            Field::new("docker_image", "Image Docker", "text").help("Vide = image par défaut du spell."),
            Field::new("startup", "Commande de démarrage", "text").help("Vide = startup du spell."),
            Field::new("environment", "Variables d'environnement (JSON)", "textarea")
                .help("Ex. {\"SERVER_JARFILE\":\"server.jar\"} ; complète les valeurs par défaut du spell."),
            Field::new("memory", "Mémoire (Mio)", "number").default("1024").help("0 = illimité, sinon ≥ 128."),
            Field::new("swap", "Swap (Mio)", "number").default("0").help("-1 = illimité, 0 = désactivé."),
            Field::new("disk", "Disque (Mio)", "number").default("5120").help("0 = illimité, sinon ≥ 128."),
            Field::new("io", "Poids IO", "number").default("500").help("10 à 1000."),
            Field::new("cpu", "CPU (%)", "number").default("100").help("100 = 1 cœur, 0 = illimité."),
            Field::new("threads", "Threads CPU", "text").help("Ex. 0,1,3 ou 0-1,3 ; vide = tous."),
            Field::new("database_limit", "Bases de données max", "number").default("0"),
            Field::new("allocation_limit", "Allocations max", "number").default("0"),
            Field::new("backup_limit", "Sauvegardes max", "number").default("0"),
            Field::new("oom_killer", "OOM killer actif", "checkbox").default("true"),
            Field::new("skip_scripts", "Ignorer les scripts d'installation", "checkbox"),
            Field::new("reinstall_wipe", "Effacer les fichiers à la réinstallation", "checkbox"),
            // --- VDS ---
            Field::new("vm_node_id", "VM node (ID)", "number").help("VDS : connexion Proxmox FeatherPanel."),
            Field::new("vm_template_id", "Template VM (ID)", "number").help("VDS : utilisé si aucun template n'est choisi."),
            Field::new("vm_memory", "VDS mémoire (Mio)", "number").default("1024"),
            Field::new("vm_cpus", "VDS sockets", "number").default("1"),
            Field::new("vm_cores", "VDS cœurs", "number").default("1"),
            Field::new("vm_disk", "VDS disque (Go)", "number").default("10"),
            Field::new("vm_disk_key", "VDS disque à agrandir", "text").help("Vide = scsi0 (KVM) ou rootfs (LXC)."),
            Field::new("vm_storage", "VDS stockage Proxmox", "text").default("local"),
            Field::new("vm_bridge", "VDS bridge", "text").default("vmbr0"),
            Field::new("vm_pve_node", "VDS node Proxmox", "text").help("Vide = choisi par FeatherPanel."),
            Field::new("vm_ci_user", "VDS utilisateur cloud-init", "text").default("root"),
            Field::new("vm_backup_limit", "VDS sauvegardes max", "number").default("0"),
        ]
    }

    async fn test_connection(&self) -> anyhow::Result<String> {
        fn total(d: &Value, key: &str) -> usize {
            d.get("pagination")
                .and_then(|p| v_i64(p, "total_records").or_else(|| v_i64(p, "total")))
                .map(|t| t as usize)
                .unwrap_or_else(|| d.get(key).and_then(|a| a.as_array()).map(|a| a.len()).unwrap_or(0))
        }
        let realms = self.get("/api/admin/realms?limit=1").await?;
        let nodes = self.get("/api/admin/nodes?limit=1").await?;
        let mut msg = format!("FeatherPanel : {} node(s) Wings, {} realm(s)", total(&nodes, "nodes"), total(&realms, "realms"));
        if self.default_kind() == "vds" {
            let vm = self.get("/api/admin/vm-nodes?limit=1").await?;
            msg.push_str(&format!(", {} VM node(s)", total(&vm, "vm_nodes")));
        }
        Ok(msg)
    }

    async fn create(&self, ctx: &ProvisionCtx) -> anyhow::Result<ProvisionResult> {
        if self.service_kind(ctx) == "vds" { self.create_vds(ctx).await } else { self.create_game(ctx).await }
    }

    async fn suspend(&self, svc: &Service) -> anyhow::Result<()> {
        let id = Self::ext_id(svc)?;
        let reason = Self::suspension_reason(svc);
        let body = json!({ "reason": reason });
        let path = if Self::is_vds(svc) { format!("/api/admin/vm-instances/{id}/suspend") } else { format!("/api/admin/servers/{id}/suspend") };
        self.call(Method::POST, &path, Some(&body), false).await.map(|_| ())
    }

    async fn unsuspend(&self, svc: &Service) -> anyhow::Result<()> {
        let id = Self::ext_id(svc)?;
        let path = if Self::is_vds(svc) { format!("/api/admin/vm-instances/{id}/unsuspend") } else { format!("/api/admin/servers/{id}/unsuspend") };
        self.call(Method::POST, &path, Some(&json!({})), false).await.map(|_| ())
    }

    async fn terminate(&self, svc: &Service) -> anyhow::Result<()> {
        let id = Self::ext_id(svc)?;
        let path = if Self::is_vds(svc) { format!("/api/admin/vm-instances/{id}") } else { format!("/api/admin/servers/{id}") };
        match self.call(Method::DELETE, &path, None, false).await {
            Ok(_) => Ok(()),
            Err(e) if matches!(fp_code(&e), Some((404, _))) => Ok(()),
            Err(e) => Err(e),
        }
    }

    async fn change_package(&self, ctx: &ProvisionCtx) -> anyhow::Result<()> {
        let svc = &ctx.service;
        let id = Self::ext_id(svc)?;
        if Self::is_vds(svc) {
            let c = &ctx.config;
            let body = json!({
                "memory": v_i64(c, "vm_memory").unwrap_or(1024).max(128),
                "cpus": v_i64(c, "vm_cpus").unwrap_or(1).max(1),
                "cores": v_i64(c, "vm_cores").unwrap_or(1).max(1),
                "backup_limit": v_i64(c, "vm_backup_limit").unwrap_or(0).clamp(0, 100),
            });
            let d = self.call(Method::PATCH, &format!("/api/admin/vm-instances/{id}"), Some(&body), false).await?;
            // Agrandissement du disque uniquement (Proxmox ne réduit pas).
            let inst = d.get("instance").cloned().unwrap_or(Value::Null);
            let current = v_i64(&inst, "disk_gb").unwrap_or(0);
            let wanted = v_i64(c, "vm_disk").unwrap_or(0);
            if wanted > current && current > 0 {
                let key = cfg_str(c, "vm_disk_key").unwrap_or_else(|| {
                    if v_str(&inst, "vm_type") == "lxc" { "rootfs".into() } else { "scsi0".into() }
                });
                let body = json!({ "disk": key, "size": format!("{wanted}G") });
                self.call(Method::POST, &format!("/api/admin/vm-instances/{id}/resize-disk"), Some(&body), false).await?;
            }
            return Ok(());
        }
        let body = Value::Object(build_limits(&ctx.config));
        self.call(Method::PATCH, &format!("/api/admin/servers/{id}"), Some(&body), false).await.map(|_| ())
    }

    async fn power(&self, svc: &Service, action: PowerAction) -> anyhow::Result<()> {
        if Self::is_vds(svc) {
            let a = match action {
                PowerAction::Start => "start",
                PowerAction::Restart => "reboot",
                PowerAction::Stop | PowerAction::Shutdown | PowerAction::Kill => "stop",
            };
            let id = Self::ext_id(svc)?;
            return self
                .call(Method::POST, &format!("/api/admin/vm-instances/{id}/power"), Some(&json!({ "action": a })), false)
                .await
                .map(|_| ());
        }
        let a = match action {
            PowerAction::Start => "start",
            PowerAction::Stop | PowerAction::Shutdown => "stop",
            PowerAction::Restart => "restart",
            PowerAction::Kill => "kill",
        };
        self.call(Method::POST, &Self::user_path(svc, &format!("/power/{a}"))?, None, true).await.map(|_| ())
    }

    async fn status(&self, svc: &Service) -> anyhow::Result<ServiceStatus> {
        if Self::is_vds(svc) {
            let id = Self::ext_id(svc)?;
            let inst = self.get(&format!("/api/admin/vm-instances/{id}")).await?;
            let inst = inst.get("instance").cloned().unwrap_or(inst);
            if v_truthy(&inst, "suspended") {
                return Ok(ServiceStatus { state: "suspended".into(), ..Default::default() });
            }
            let d = self.get(&format!("/api/admin/vm-instances/{id}/status")).await?;
            let mut st = parse_vm_status(d.get("status").unwrap_or(&Value::Null));
            st.extra = json!({ "ip": v_str(&inst, "ip_address"), "vmid": v_str(&inst, "vmid") });
            return Ok(st);
        }
        match self.uget(&Self::user_path(svc, "/resources")?).await {
            Ok(d) => Ok(parse_game_resources(&d)),
            Err(e) => {
                // Serveur suspendu (ServerMiddleware) ou en installation : l'admin donne l'état DB.
                let srv = self.admin_server(svc).await.map_err(|_| e)?;
                let state = if v_truthy(&srv, "suspended") {
                    "suspended".to_string()
                } else {
                    match v_str(&srv, "status").as_str() {
                        "installing" | "install_failed" => "installing".to_string(),
                        "offline" => "offline".to_string(),
                        s => map_game_state(s),
                    }
                };
                Ok(ServiceStatus { state, ..Default::default() })
            }
        }
    }

    async fn reinstall(&self, ctx: &ProvisionCtx) -> anyhow::Result<()> {
        let svc = &ctx.service;
        if Self::is_vds(svc) {
            if let Some(t) = &ctx.template {
                // FeatherPanel réinstalle toujours depuis le template d'origine (template_id non modifiable).
                let id = Self::ext_id(svc)?;
                let d = self.get(&format!("/api/admin/vm-instances/{id}")).await?;
                let cur = d.get("instance").and_then(|i| v_i64(i, "template_id")).unwrap_or(0);
                let wanted = t.external_ref.strip_prefix(VM_TPL_PREFIX).and_then(|s| s.parse::<i64>().ok()).unwrap_or(cur);
                anyhow::ensure!(wanted == cur, "FeatherPanel ne permet pas de changer le template d'une VM existante");
            }
            let id = Self::ext_id(svc)?;
            let body = json!({
                "ci_user": cfg_str(&ctx.config, "vm_ci_user").unwrap_or_else(|| "root".into()),
                "ci_password": ctx.password,
            });
            return self
                .call(Method::POST, &format!("/api/admin/vm-instances/{id}/reinstall"), Some(&body), false)
                .await
                .map(|_| ());
        }
        let srv = self.admin_server(svc).await?;
        let current_spell = v_i64(&srv, "spell_id").unwrap_or(0);
        let wanted_spell = ctx.template.as_ref().and_then(|t| t.external_ref.trim().parse::<i64>().ok());
        if let Some(sid) = wanted_spell.filter(|s| *s > 0 && *s != current_spell) {
            // ServersController::update : un changement de spell déclenche la réinstallation Wings.
            let (spell_id, realm_id, image, startup, variables) = self.resolve_spell(ctx).await?;
            debug_assert_eq!(spell_id, sid);
            let mut body = json!({ "spell_id": spell_id, "image": image, "startup": startup, "variables": variables });
            if realm_id > 0 {
                body["realms_id"] = json!(realm_id);
            }
            let id = Self::ext_id(svc)?;
            return self.call(Method::PATCH, &format!("/api/admin/servers/{id}"), Some(&body), false).await.map(|_| ());
        }
        let body = json!({ "wipe_files": cfg_bool(&ctx.config, "reinstall_wipe") });
        self.call(Method::POST, &Self::user_path(svc, "/reinstall")?, Some(&body), true).await.map(|_| ())
    }

    async fn list_templates(&self) -> anyhow::Result<Vec<RemoteTemplate>> {
        let mut out = Vec::new();
        if self.default_kind() == "vds" {
            let d = self.get("/api/admin/vm-nodes?limit=100").await?;
            for n in d.get("vm_nodes").and_then(|a| a.as_array()).cloned().unwrap_or_default() {
                let nid = v_i64(&n, "id").unwrap_or(0);
                let t = self.get(&format!("/api/admin/vm-nodes/{nid}/templates")).await?;
                for tpl in t.get("templates").and_then(|a| a.as_array()).cloned().unwrap_or_default() {
                    let name = v_str(&tpl, "name");
                    let family = if name.to_lowercase().contains("windows") { "windows" } else { "linux" };
                    out.push(RemoteTemplate {
                        external_ref: format!("{VM_TPL_PREFIX}{}", v_str(&tpl, "id")),
                        name: format!("{name} ({})", v_str(&n, "name")),
                        family: family.into(),
                        config: json!({
                            "kind": "vds",
                            "vm_node_id": nid,
                            "guest_type": v_str(&tpl, "guest_type"),
                            "template_file": v_str(&tpl, "template_file"),
                        }),
                    });
                }
            }
            return Ok(out);
        }
        let mut realms = std::collections::HashMap::new();
        let d = self.get("/api/admin/realms?limit=100").await?;
        for r in d.get("realms").and_then(|a| a.as_array()).cloned().unwrap_or_default() {
            realms.insert(v_i64(&r, "id").unwrap_or(0), v_str(&r, "name"));
        }
        let mut page = 1;
        loop {
            let d = self.get(&format!("/api/admin/spells?limit=100&page={page}")).await?;
            let spells = d.get("spells").and_then(|a| a.as_array()).cloned().unwrap_or_default();
            for s in &spells {
                let realm_id = v_i64(s, "realm_id").unwrap_or(0);
                let realm_name = cfg_str(s, "realm_name").or_else(|| realms.get(&realm_id).cloned()).unwrap_or_default();
                out.push(RemoteTemplate {
                    external_ref: v_str(s, "id"),
                    name: if realm_name.is_empty() { v_str(s, "name") } else { format!("{realm_name} / {}", v_str(s, "name")) },
                    family: "game".into(),
                    config: json!({
                        "realm_id": realm_id,
                        "realm_name": realm_name,
                        "docker_image": spell_default_image(s),
                        "docker_images": spell_docker_images(s),
                        "startup": v_str(s, "startup"),
                    }),
                });
            }
            let pages = d.get("pagination").and_then(|p| v_i64(p, "total_pages")).unwrap_or(1);
            if spells.len() < 100 || page >= pages {
                break;
            }
            page += 1;
        }
        Ok(out)
    }

    async fn console(&self, svc: &Service) -> anyhow::Result<ConsoleInfo> {
        if Self::is_vds(svc) {
            let id = Self::ext_id(svc)?;
            let d = self.get(&format!("/api/admin/vm-instances/{id}/vnc-ticket")).await?;
            return parse_vnc_ticket(&d, self.server.verify_tls);
        }
        let d = self.call(Method::POST, &Self::user_path(svc, "/jwt")?, None, true).await?;
        let token = v_str(&d, "token");
        let ws_url = v_str(&d, "connection_string");
        anyhow::ensure!(!token.is_empty() && !ws_url.is_empty(), "Jeton WebSocket Wings absent");
        Ok(ConsoleInfo::Terminal {
            ws_url,
            headers: vec![("Origin".into(), self.panel_origin())],
            auth_message: Some(json!({ "event": "auth", "args": [token] }).to_string()),
            verify_tls: self.server.verify_tls,
        })
    }

    async fn reset_password(&self, svc: &Service, new_password: &str) -> anyhow::Result<()> {
        if Self::is_vds(svc) {
            return super::unsupported();
        }
        let srv = self.admin_server(svc).await?;
        let uuid = srv.get("owner").map(|o| v_str(o, "uuid")).unwrap_or_default();
        anyhow::ensure!(!uuid.is_empty(), "Propriétaire du serveur introuvable");
        // Seul un compte créé par Oxibill pour CE client peut voir son mot de passe changé (jamais un
        // compte préexistant, potentiellement administrateur du panel, trouvé par e-mail).
        let d = self.get(&format!("/api/admin/users/{}", urlencoding::encode(&uuid))).await?;
        let owner = d.get("user").cloned().unwrap_or(d);
        anyhow::ensure!(
            v_str(&owner, "external_id") == format!("oxibill-user-{}", svc.user_id),
            "Réinitialisation non supportée pour ce compte panel (compte non géré par Oxibill) : utilisez « Mot de passe oublié » sur le panel"
        );
        self.call(
            Method::PATCH,
            &format!("/api/admin/users/{}", urlencoding::encode(&uuid)),
            Some(&json!({ "password": new_password })),
            false,
        )
        .await
        .map(|_| ())
    }

    async fn send_command(&self, svc: &Service, command: &str) -> anyhow::Result<()> {
        if Self::is_vds(svc) {
            return super::unsupported();
        }
        self.call(Method::POST, &Self::user_path(svc, "/command")?, Some(&json!({ "command": command })), true)
            .await
            .map(|_| ())
    }

    async fn files_list(&self, svc: &Service, dir: &str) -> anyhow::Result<Vec<FileEntry>> {
        let dir = if dir.is_empty() { "/" } else { dir };
        let d = self.uget(&Self::user_path(svc, &format!("/files?path={}", urlencoding::encode(dir)))?).await?;
        Ok(parse_file_list(&d))
    }

    async fn file_read(&self, svc: &Service, path: &str) -> anyhow::Result<String> {
        let url = self.api_url(&Self::user_path(svc, &format!("/file?path={}", urlencoding::encode(path)))?);
        let resp = self.http.get(url).bearer_auth(self.key(true)).send().await?;
        let status = resp.status().as_u16();
        let is_json = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.contains("application/json"))
            .unwrap_or(false);
        let text = resp.text().await?;
        if (200..300).contains(&status) {
            // Un fichier .json est servi tel quel : on ne traite comme erreur qu'une enveloppe success=false.
            if is_json {
                if let Ok(v) = serde_json::from_str::<Value>(&text) {
                    if v.get("success") == Some(&Value::Bool(false)) && v.get("error_code").is_some() {
                        return Err(parse_envelope(400, &text).unwrap_err().into());
                    }
                }
            }
            return Ok(text);
        }
        Err(parse_envelope(status, &text).err().map(anyhow::Error::new).unwrap_or_else(|| anyhow::anyhow!("HTTP {status}")))
    }

    async fn file_write(&self, svc: &Service, path: &str, content: &str) -> anyhow::Result<()> {
        let url = self.api_url(&Self::user_path(svc, &format!("/write-file?path={}", urlencoding::encode(path)))?);
        let resp = self
            .http
            .post(url)
            .bearer_auth(self.key(true))
            .header(reqwest::header::CONTENT_TYPE, "text/plain")
            .body(content.to_string())
            .send()
            .await?;
        let status = resp.status().as_u16();
        let text = resp.text().await?;
        parse_envelope(status, &text).map(|_| ()).map_err(Into::into)
    }

    async fn file_delete(&self, svc: &Service, dir: &str, names: &[String]) -> anyhow::Result<()> {
        let body = json!({ "root": if dir.is_empty() { "/" } else { dir }, "files": names });
        self.call(Method::DELETE, &Self::user_path(svc, "/delete-files")?, Some(&body), true).await.map(|_| ())
    }

    async fn file_mkdir(&self, svc: &Service, dir: &str, name: &str) -> anyhow::Result<()> {
        let body = json!({ "name": name, "path": if dir.is_empty() { "/" } else { dir } });
        self.call(Method::POST, &Self::user_path(svc, "/create-directory")?, Some(&body), true).await.map(|_| ())
    }

    async fn file_rename(&self, svc: &Service, dir: &str, from: &str, to: &str) -> anyhow::Result<()> {
        let body = json!({ "root": if dir.is_empty() { "/" } else { dir }, "files": [{ "from": from, "to": to }] });
        self.call(Method::PUT, &Self::user_path(svc, "/rename")?, Some(&body), true).await.map(|_| ())
    }

    async fn file_download_url(&self, svc: &Service, path: &str) -> anyhow::Result<String> {
        let d = self.uget(&Self::user_path(svc, &format!("/download-file?path={}", urlencoding::encode(path)))?).await?;
        let u = v_str(&d, "download_url");
        anyhow::ensure!(!u.is_empty(), "URL de téléchargement absente");
        Ok(u)
    }

    async fn file_upload_url(&self, svc: &Service, dir: &str) -> anyhow::Result<String> {
        let d = self.uget(&Self::user_path(svc, "/upload-file")?).await?;
        let u = v_str(&d, "upload_url");
        anyhow::ensure!(!u.is_empty(), "URL d'envoi absente");
        let dir = if dir.is_empty() { "/" } else { dir };
        let sep = if u.contains('?') { '&' } else { '?' };
        Ok(format!("{u}{sep}directory={}", urlencoding::encode(dir)))
    }

    async fn backups_list(&self, svc: &Service) -> anyhow::Result<Vec<Backup>> {
        if Self::is_vds(svc) {
            return super::unsupported();
        }
        let d = self.uget(&Self::user_path(svc, "/backups?per_page=100")?).await?;
        Ok(parse_backups(&d))
    }

    async fn backup_create(&self, svc: &Service, name: &str) -> anyhow::Result<()> {
        if Self::is_vds(svc) {
            return super::unsupported();
        }
        self.call(Method::POST, &Self::user_path(svc, "/backups")?, Some(&json!({ "name": name })), true).await.map(|_| ())
    }

    async fn backup_restore(&self, svc: &Service, id: &str) -> anyhow::Result<()> {
        if Self::is_vds(svc) {
            return super::unsupported();
        }
        let path = Self::user_path(svc, &format!("/backups/{}/restore", urlencoding::encode(id)))?;
        self.call(Method::POST, &path, Some(&json!({ "truncate_directory": false })), true).await.map(|_| ())
    }

    async fn backup_delete(&self, svc: &Service, id: &str) -> anyhow::Result<()> {
        if Self::is_vds(svc) {
            return super::unsupported();
        }
        let path = Self::user_path(svc, &format!("/backups/{}", urlencoding::encode(id)))?;
        self.call(Method::DELETE, &path, None, true).await.map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_success_and_error() {
        // ApiResponse::success
        let ok = r#"{"success":true,"message":"Server created successfully","data":{"server_id":42},"error":false,"error_message":null,"error_code":null}"#;
        assert_eq!(parse_envelope(201, ok).unwrap()["server_id"], 42);
        // ApiResponse::error (ServersController::create, retry de commande)
        let err = r#"{"success":false,"message":"A server with this external_id already exists","data":{"server_id":7},"error":true,"error_message":"A server with this external_id already exists","error_code":"EXTERNAL_ID_IN_USE","errors":[{"code":"EXTERNAL_ID_IN_USE","detail":"x","status":409}]}"#;
        let e = parse_envelope(409, err).unwrap_err();
        assert_eq!(e.code, "EXTERNAL_ID_IN_USE");
        assert_eq!(e.status, 409);
        assert_eq!(v_i64(&e.data, "server_id"), Some(7));
        let e = parse_envelope(502, "<html>Bad gateway</html>").unwrap_err();
        assert!(e.message.contains("non JSON"));
    }

    #[test]
    fn username_is_valid() {
        let u = make_username("jean.dupont+test@example.com", 12, "");
        assert_eq!(u, "jean_dupont_test_12");
        assert!(u.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
        let long = make_username(&format!("{}@x.fr", "a".repeat(80)), 123456, "999");
        assert!(long.len() <= 32 && long.ends_with("_123456999"));
        assert_eq!(make_username("@x.fr", 1, ""), "client_1");
    }

    #[test]
    fn spell_images_and_variables() {
        let spell = json!({
            "id": 3, "realm_id": 1, "startup": "java -jar {{SERVER_JARFILE}}",
            "docker_images": "{\"Java 21\":\"ghcr.io/pterodactyl/yolks:java_21\",\"Java 17\":\"ghcr.io/pterodactyl/yolks:java_17\"}",
            "default_docker_image": "ghcr.io/pterodactyl/yolks:java_17"
        });
        assert_eq!(spell_docker_images(&spell).len(), 2);
        assert_eq!(spell_default_image(&spell).as_deref(), Some("ghcr.io/pterodactyl/yolks:java_17"));
        let s2 = json!({ "docker_images": "[\"img:a\",\"img:b\"]", "default_docker_image": "absent" });
        assert_eq!(spell_default_image(&s2).as_deref(), Some("img:a"));

        let vars = vec![
            json!({"env_variable":"SERVER_JARFILE","default_value":"server.jar","rules":"required|string"}),
            json!({"env_variable":"VERSION","default_value":"latest","rules":"required|string"}),
        ];
        let m = merge_variables(&vars, &json!({"VERSION": "1.21", "EXTRA": 5}));
        assert_eq!(m["SERVER_JARFILE"], "server.jar");
        assert_eq!(m["VERSION"], "1.21");
        assert_eq!(m["EXTRA"], "5");
        assert_eq!(env_overrides(&json!({"environment": "{\"A\":\"b\"}"}))["A"], "b");
    }

    #[test]
    fn server_payload_matches_controller_fields() {
        let cfg = json!({"memory": "2048", "disk": 10240, "cpu": 200, "io": 5, "threads": "", "backup_limit": "2"});
        let mut vars = serde_json::Map::new();
        vars.insert("VERSION".into(), json!("latest"));
        let p = build_server_payload("mc", "d", 5, 1, 9, 2, 3, "img", "start", vars, &cfg, "oxibill-1");
        for k in ["node_id", "name", "owner_id", "memory", "swap", "disk", "io", "cpu", "allocation_id", "realms_id", "spell_id", "startup", "image"] {
            assert!(p.get(k).is_some(), "champ requis manquant : {k}");
        }
        // ServersController compare memory/disk avec `!== 0` : il faut des entiers JSON.
        assert!(p["memory"].is_i64());
        assert_eq!(p["memory"], 2048);
        assert_eq!(p["io"], 10); // borné 10..1000
        assert!(p["threads"].is_null());
        assert_eq!(p["backup_limit"], 2);
        assert_eq!(p["variables"]["VERSION"], "latest");
        assert_eq!(p["oom_killer"], true);
        assert_eq!(p["external_id"], "oxibill-1");
    }

    #[test]
    fn vm_payload() {
        let cfg = json!({"vm_memory": 2048, "vm_cpus": 1, "vm_cores": 2, "vm_disk": 25, "vm_storage": "local-lvm"});
        let p = build_vm_payload(4, 8, &cfg, "vps1.example.com", "u-uuid", "Secret123!", "oxibill-9");
        assert_eq!(p["vm_node_id"], 4);
        assert_eq!(p["template_id"], 8);
        assert_eq!(p["disk"], 25);
        assert_eq!(p["storage"], "local-lvm");
        assert!(p.get("bridge").is_none());
        assert_eq!(p["ci_user"], "root");
        assert_eq!(p["ci_password"], "Secret123!");
    }

    #[test]
    fn files_and_backups_parsing() {
        // Format Wings relayé par ServerFilesController::getFiles
        let d = json!({"contents": [
            {"name":"server.properties","created":"","modified":"2025-01-01T10:00:00Z","mode":"-rw-r--r--","size":1200,"directory":false,"file":true,"symlink":false,"mime":"text/plain"},
            {"name":"world","modified":"2025-01-01T10:00:00Z","size":4096,"directory":true,"file":false,"mime":"inode/directory"}
        ]});
        let f = parse_file_list(&d);
        assert_eq!(f.len(), 2);
        assert!(f[0].is_dir && f[0].name == "world");
        assert_eq!(f[1].size, 1200);

        // ServerBackupController::getBackups → data.data[]
        let b = json!({"data": [
            {"id":1,"uuid":"0b7c...","name":"Sauvegarde","bytes":"52428800","is_successful":1,"completed_at":"2025-01-01 10:00:00","created_at":"2025-01-01 09:59:00"},
            {"id":2,"uuid":"9f1a...","name":"En cours","bytes":0,"is_successful":0,"completed_at":null,"created_at":"2025-01-02 09:59:00"}
        ], "pagination": {"current_page":1}});
        let l = parse_backups(&b);
        assert_eq!(l.len(), 2);
        assert_eq!(l[0].size, 52_428_800);
        assert!(l[0].completed);
        assert!(!l[1].completed);
    }

    #[test]
    fn resources_and_vm_status() {
        // ServerUserController::getServerResources
        let d = json!({"state":"offline","disk_bytes":1048576,"memory_bytes":0,"cpu_absolute":0.0,"limits":{"memory_mb":1024,"disk_mb":5120,"cpu":200}});
        let s = parse_game_resources(&d);
        assert_eq!(s.state, "stopped");
        assert_eq!(s.mem_total, 1024 * 1024 * 1024);
        assert_eq!(s.cpu_cores, 2.0);
        let v = parse_vm_status(&json!({"status":"running","cpu":0.25,"cpus":2,"mem":536870912,"maxmem":1073741824,"uptime":3600,"netin":10,"netout":20}));
        assert_eq!(v.state, "running");
        assert_eq!(v.cpu_percent, 25.0);
        assert_eq!(v.uptime, 3600);
    }

    #[test]
    fn vnc_ticket_variants() {
        let proxied = json!({"ticket":"PVEVNC:abc","port":5900,"node":"pve","vmid":100,"wss_url":"wss://panel.example.com/vnc-proxy/deadbeef"});
        match parse_vnc_ticket(&proxied, true).unwrap() {
            ConsoleInfo::Vnc { ws_url, password, .. } => {
                assert!(ws_url.ends_with("/vnc-proxy/deadbeef"));
                assert_eq!(password.as_deref(), Some("PVEVNC:abc"));
            }
            other => panic!("attendu Vnc, obtenu {other:?}"),
        }
        let redirect = json!({"ticket":"t","wss_url":"wss://pve:8006/api2/json/nodes/pve/qemu/100/vncwebsocket?port=5900","pve_redirect_url":"https://pve:8006/novnc/mgnovnc.html?novnc=1"});
        assert!(matches!(parse_vnc_ticket(&redirect, true).unwrap(), ConsoleInfo::External { .. }));
        let direct = json!({"ticket":"t","wss_url":"wss://pve:8006/api2/json/nodes/pve/qemu/100/vncwebsocket?port=5900"});
        assert!(parse_vnc_ticket(&direct, true).is_err());
    }
}

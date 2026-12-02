//! Module Pterodactyl (panel 1.x).
//!
//! - `server.secret`  : clé Application (`ptla_…`) → `/api/application/*`
//! - `server.secret2` : clé Client (`ptlc_…`) d'un compte **administrateur** → `/api/client/*`
//!   (un admin a accès aux endpoints client de tous les serveurs).
//!
//! `service.external_id` = id numérique du serveur, `service.external_ref` = identifier (8 car.).
use anyhow::{anyhow, bail, Context};
use async_trait::async_trait;
use reqwest::Method;
use serde_json::{json, Map, Value};

use super::{
    Backup, Capabilities, ConsoleInfo, Field, FileEntry, PowerAction, ProvisionCtx, ProvisionResult, Provisioner,
    RemoteTemplate, ServiceStatus,
};
use crate::models::{cfg_bool, cfg_i64, cfg_str, Server, Service, User};

const ACCEPT: &str = "Application/vnd.pterodactyl.v1+json";

pub struct Pterodactyl {
    pub server: Server,
    pub http: reqwest::Client,
}

/// Quelle API viser (clé différente).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Api {
    Application,
    Client,
}

impl Pterodactyl {
    pub fn new(server: Server) -> Self {
        let http = super::http_client(server.verify_tls);
        Self { server, http }
    }

    fn base(&self) -> String {
        self.server.base_url()
    }

    fn key(&self, api: Api) -> anyhow::Result<&str> {
        match api {
            Api::Application => {
                if self.server.secret.trim().is_empty() {
                    bail!("Clé API Application Pterodactyl (ptla_…) non configurée");
                }
                Ok(self.server.secret.trim())
            }
            Api::Client => {
                if self.server.secret2.trim().is_empty() {
                    bail!("Clé API Client Pterodactyl (ptlc_… d'un compte administrateur) non configurée");
                }
                Ok(self.server.secret2.trim())
            }
        }
    }

    fn builder(&self, api: Api, method: Method, path: &str) -> anyhow::Result<reqwest::RequestBuilder> {
        let url = format!("{}{}", self.base(), path);
        Ok(self
            .http
            .request(method, url)
            .bearer_auth(self.key(api)?)
            .header("Accept", ACCEPT))
    }

    /// Envoie la requête et renvoie le corps brut (texte) en cas de succès, une erreur lisible sinon.
    async fn send_raw(&self, rb: reqwest::RequestBuilder, what: &str) -> anyhow::Result<String> {
        let resp = rb.send().await.with_context(|| format!("Pterodactyl injoignable ({what})"))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("Pterodactyl : échec de {what} (HTTP {}) : {}", status.as_u16(), error_detail(&text));
        }
        Ok(text)
    }

    /// Requête JSON ; renvoie `Value::Null` pour une réponse vide (204).
    async fn req(&self, api: Api, method: Method, path: &str, body: Option<Value>, what: &str) -> anyhow::Result<Value> {
        let mut rb = self.builder(api, method, path)?;
        if let Some(b) = body {
            rb = rb.header("Content-Type", "application/json").body(b.to_string());
        }
        let text = self.send_raw(rb, what).await?;
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text).map_err(|e| anyhow!("Pterodactyl : réponse JSON invalide ({what}) : {e}"))
    }

    async fn app(&self, method: Method, path: &str, body: Option<Value>, what: &str) -> anyhow::Result<Value> {
        self.req(Api::Application, method, &format!("/api/application{path}"), body, what).await
    }

    async fn client(&self, method: Method, path: &str, body: Option<Value>, what: &str) -> anyhow::Result<Value> {
        self.req(Api::Client, method, &format!("/api/client{path}"), body, what).await
    }

    /// GET paginé (application) : concatène `data` de toutes les pages.
    async fn app_list(&self, path: &str, what: &str) -> anyhow::Result<Vec<Value>> {
        let mut out = Vec::new();
        let sep = if path.contains('?') { '&' } else { '?' };
        let mut page = 1;
        loop {
            let v = self.app(Method::GET, &format!("{path}{sep}per_page=100&page={page}"), None, what).await?;
            if let Some(d) = v["data"].as_array() {
                out.extend(d.iter().cloned());
            }
            let total = v["meta"]["pagination"]["total_pages"].as_u64().unwrap_or(1);
            if page as u64 >= total || page >= 200 {
                break;
            }
            page += 1;
        }
        Ok(out)
    }

    fn server_id(svc: &Service) -> anyhow::Result<String> {
        svc.external_id
            .clone()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| anyhow!("Service non provisionné (id serveur Pterodactyl manquant)"))
    }

    /// Identifier client (8 car.) ; repli sur l'API application si absent.
    async fn identifier(&self, svc: &Service) -> anyhow::Result<String> {
        if let Some(r) = svc.external_ref.clone().filter(|s| !s.trim().is_empty()) {
            return Ok(r);
        }
        let id = Self::server_id(svc)?;
        let v = self.app(Method::GET, &format!("/servers/{id}"), None, "lecture du serveur").await?;
        v["attributes"]["identifier"]
            .as_str()
            .map(String::from)
            .ok_or_else(|| anyhow!("Identifier du serveur Pterodactyl introuvable"))
    }

    async fn server_attrs(&self, svc: &Service, include: &str) -> anyhow::Result<Value> {
        let id = Self::server_id(svc)?;
        let q = if include.is_empty() { String::new() } else { format!("?include={include}") };
        let v = self.app(Method::GET, &format!("/servers/{id}{q}"), None, "lecture du serveur").await?;
        Ok(v["attributes"].clone())
    }

    // ---------------------------------------------------------------- utilisateurs

    async fn find_user(&self, user: &User) -> anyhow::Result<Option<Value>> {
        let ext = urlencoding::encode(&format!("oxibill-{}", user.id)).into_owned();
        let resp = self
            .builder(Api::Application, Method::GET, &format!("/api/application/users/external/{ext}"))?
            .send()
            .await
            .context("Pterodactyl injoignable (recherche utilisateur)")?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if status.is_success() {
            let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            if v["attributes"].is_object() {
                return Ok(Some(refuse_admin(v["attributes"].clone())?));
            }
        } else if status.as_u16() != 404 {
            bail!("Pterodactyl : échec de la recherche utilisateur (HTTP {}) : {}", status.as_u16(), error_detail(&text));
        }
        let email = urlencoding::encode(&user.email).into_owned();
        let v = self
            .app(Method::GET, &format!("/users?filter[email]={email}"), None, "recherche utilisateur par e-mail")
            .await?;
        // `filter[email]` est un filtre partiel (LIKE) : seule une correspondance EXACTE est acceptée,
        // sinon le serveur serait rattaché au compte d'un autre client (ex. jimbob@x pour bob@x).
        let found = v["data"]
            .as_array()
            .and_then(|a| {
                a.iter().find(|u| u["attributes"]["email"].as_str().map(|e| e.eq_ignore_ascii_case(&user.email)).unwrap_or(false))
            })
            .map(|u| u["attributes"].clone());
        found.map(refuse_admin).transpose()
    }

    async fn username_taken(&self, username: &str) -> anyhow::Result<bool> {
        let u = urlencoding::encode(username).into_owned();
        let v = self.app(Method::GET, &format!("/users?filter[username]={u}"), None, "vérification du nom d'utilisateur").await?;
        Ok(v["data"]
            .as_array()
            .map(|a| a.iter().any(|x| x["attributes"]["username"].as_str() == Some(username)))
            .unwrap_or(false))
    }

    /// Trouve ou crée l'utilisateur du panel. Renvoie (attributs, créé ?).
    async fn ensure_user(&self, user: &User, password: &str) -> anyhow::Result<(Value, bool)> {
        if let Some(u) = self.find_user(user).await? {
            return Ok((u, false));
        }
        let base = username_from_email(&user.email, user.id);
        let mut username = base.clone();
        let mut n = 1;
        while self.username_taken(&username).await? {
            n += 1;
            if n > 50 {
                bail!("Impossible de trouver un nom d'utilisateur Pterodactyl libre pour {}", user.email);
            }
            username = format!("{base}{n}");
        }
        let body = user_payload(user, &username, Some(password));
        let v = self.app(Method::POST, "/users", Some(body), "création de l'utilisateur").await?;
        Ok((v["attributes"].clone(), true))
    }

    // ---------------------------------------------------------------- eggs

    async fn fetch_egg(&self, nest: i64, egg: i64) -> anyhow::Result<Value> {
        let v = self
            .app(Method::GET, &format!("/nests/{nest}/eggs/{egg}?include=variables"), None, "lecture de l'egg")
            .await?;
        Ok(v["attributes"].clone())
    }

    /// Choix (nest, egg) : template du client sinon config produit, sinon nest par défaut du serveur.
    fn egg_choice(&self, ctx: &ProvisionCtx) -> anyhow::Result<(i64, i64)> {
        if let Some(t) = &ctx.template {
            if let Ok(egg) = t.external_ref.trim().parse::<i64>() {
                let nest = cfg_i64(&t.config, "nest_id")
                    .or_else(|| cfg_i64(&ctx.config, "nest_id"))
                    .or_else(|| cfg_i64(&self.server.config, "nest_id"))
                    .ok_or_else(|| anyhow!("Nest introuvable pour le template « {} »", t.name))?;
                return Ok((nest, egg));
            }
        }
        let egg = cfg_i64(&ctx.config, "egg_id").ok_or_else(|| anyhow!("Aucun egg configuré pour ce produit (egg_id)"))?;
        let nest = cfg_i64(&ctx.config, "nest_id")
            .or_else(|| cfg_i64(&self.server.config, "nest_id"))
            .ok_or_else(|| anyhow!("Aucun nest configuré pour ce produit (nest_id)"))?;
        Ok((nest, egg))
    }

    async fn free_allocation(&self, node: i64) -> anyhow::Result<i64> {
        let list = self.app_list(&format!("/nodes/{node}/allocations"), "liste des allocations").await?;
        list.iter()
            .map(|a| &a["attributes"])
            .find(|a| !a["assigned"].as_bool().unwrap_or(true))
            .and_then(|a| a["id"].as_i64())
            .ok_or_else(|| anyhow!("Aucune allocation libre sur le node {node}"))
    }

    async fn client_or_err(&self, svc: &Service) -> anyhow::Result<String> {
        self.key(Api::Client)?;
        self.identifier(svc).await
    }
}

// ==================================================================== logique pure

/// Extrait `errors[0].detail` d'une réponse d'erreur Pterodactyl (ou le texte brut tronqué).
pub fn error_detail(body: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        if let Some(errs) = v["errors"].as_array() {
            let parts: Vec<String> = errs
                .iter()
                .filter_map(|e| e["detail"].as_str().or_else(|| e["code"].as_str()).map(String::from))
                .collect();
            if !parts.is_empty() {
                return parts.join(" ; ");
            }
        }
        if let Some(m) = v["message"].as_str() {
            return m.to_string();
        }
    }
    let t = body.trim();
    if t.is_empty() {
        "réponse vide".into()
    } else {
        t.chars().take(300).collect()
    }
}

/// Nom d'utilisateur Pterodactyl dérivé de l'e-mail (regex panel : `^[a-z0-9]([\w\.-]+)[a-z0-9]$`).
pub fn username_from_email(email: &str, user_id: i64) -> String {
    let local = email.split('@').next().unwrap_or("");
    let mut s: String = local
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '_' })
        .collect();
    s = s.trim_matches(|c: char| !c.is_ascii_alphanumeric()).to_string();
    s.truncate(40);
    s = s.trim_end_matches(|c: char| !c.is_ascii_alphanumeric()).to_string();
    if s.len() < 3 {
        s = format!("client{user_id}");
    }
    s
}

/// Refuse de rattacher un service à un compte administrateur du panel.
fn refuse_admin(attrs: Value) -> anyhow::Result<Value> {
    if attrs["root_admin"].as_bool().unwrap_or(false) {
        bail!("Le compte Pterodactyl correspondant à cet e-mail est administrateur : il ne peut pas recevoir de service client");
    }
    Ok(attrs)
}

/// Le compte panel `u` a-t-il été créé par Oxibill pour le client `user_id` (et n'est pas admin) ?
pub fn can_reset_panel_user(u: &Value, user_id: i64) -> bool {
    u["external_id"].as_str() == Some(format!("oxibill-{user_id}").as_str()) && !u["root_admin"].as_bool().unwrap_or(false)
}

fn user_payload(user: &User, username: &str, password: Option<&str>) -> Value {
    let first = if user.first_name.trim().is_empty() { "Client".to_string() } else { user.first_name.clone() };
    let last = if user.last_name.trim().is_empty() { format!("{}", user.id) } else { user.last_name.clone() };
    let mut b = json!({
        "email": user.email,
        "username": username,
        "first_name": first,
        "last_name": last,
        "external_id": format!("oxibill-{}", user.id),
    });
    if let Some(p) = password {
        b["password"] = json!(p);
    }
    b
}

fn value_to_env_string(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => if *b { "1".into() } else { "0".into() },
        other => other.to_string(),
    }
}

/// Champ `environment` du produit : JSON (objet ou chaîne JSON).
fn product_env(config: &Value) -> Map<String, Value> {
    match config.get("environment") {
        Some(Value::Object(m)) => m.clone(),
        Some(Value::String(s)) if !s.trim().is_empty() => match serde_json::from_str::<Value>(s) {
            Ok(Value::Object(m)) => m,
            _ => Map::new(),
        },
        _ => Map::new(),
    }
}

/// Variables d'environnement : défauts de l'egg ← `environment` du produit ← options client `env_<VAR>`.
pub fn build_environment(egg: &Value, config: &Value) -> Map<String, Value> {
    let mut env = Map::new();
    if let Some(vars) = egg["relationships"]["variables"]["data"].as_array() {
        for v in vars {
            let a = &v["attributes"];
            if let Some(name) = a["env_variable"].as_str() {
                env.insert(name.to_string(), json!(value_to_env_string(&a["default_value"])));
            }
        }
    }
    for (k, v) in product_env(config) {
        env.insert(k, json!(value_to_env_string(&v)));
    }
    if let Some(obj) = config.as_object() {
        for (k, v) in obj {
            if let Some(var) = k.strip_prefix("env_") {
                if !var.is_empty() && !v.is_null() {
                    env.insert(var.to_string(), json!(value_to_env_string(v)));
                }
            }
        }
    }
    env
}

/// Image docker : override produit ← config template ← egg (`docker_image` ou première de `docker_images`).
pub fn pick_docker_image(egg: &Value, config: &Value, template_cfg: Option<&Value>) -> String {
    if let Some(s) = cfg_str(config, "docker_image") {
        return s;
    }
    if let Some(s) = template_cfg.and_then(|t| cfg_str(t, "docker_image")) {
        return s;
    }
    if let Some(s) = egg["docker_image"].as_str().filter(|s| !s.is_empty()) {
        return s.to_string();
    }
    if let Some(m) = egg["docker_images"].as_object() {
        if let Some(s) = m.values().filter_map(|v| v.as_str()).next() {
            return s.to_string();
        }
    }
    String::new()
}

pub fn pick_startup(egg: &Value, config: &Value) -> String {
    cfg_str(config, "startup").unwrap_or_else(|| egg["startup"].as_str().unwrap_or_default().to_string())
}

fn num(config: &Value, key: &str, default: i64) -> i64 {
    cfg_i64(config, key).unwrap_or(default)
}

/// `limits` d'un serveur à partir de la config produit/options.
pub fn build_limits(config: &Value) -> Value {
    let mut l = json!({
        "memory": num(config, "memory", 1024),
        "swap": num(config, "swap", 0),
        "disk": num(config, "disk", 5120),
        "io": num(config, "io", 500),
        "cpu": num(config, "cpu", 0),
        "oom_disabled": cfg_bool(config, "oom_disabled"),
    });
    if let Some(t) = cfg_str(config, "threads") {
        l["threads"] = json!(t);
    }
    l
}

pub fn build_feature_limits(config: &Value) -> Value {
    json!({
        "databases": num(config, "databases", 0),
        "allocations": num(config, "allocations", 1),
        "backups": num(config, "backups", 0),
    })
}

fn parse_ids(s: &str) -> Vec<i64> {
    s.split(|c: char| c == ',' || c == ';' || c.is_whitespace())
        .filter_map(|p| p.trim().parse().ok())
        .collect()
}

/// Payload `POST /api/application/servers`. `allocation` = Some(id) si node imposé, sinon déploiement auto.
pub fn build_create_payload(
    ctx: &ProvisionCtx,
    server_cfg: &Value,
    panel_user_id: i64,
    egg_id: i64,
    egg: &Value,
    allocation: Option<i64>,
) -> anyhow::Result<Value> {
    let config = &ctx.config;
    let template_cfg = ctx.template.as_ref().map(|t| &t.config);
    let name = [ctx.hostname.trim(), ctx.service.hostname.trim(), ctx.service.label.trim()]
        .into_iter()
        .find(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| format!("{} #{}", ctx.product.name, ctx.service.id));
    let docker_image = pick_docker_image(egg, config, template_cfg);
    if docker_image.is_empty() {
        bail!("Aucune image docker trouvée pour l'egg {egg_id}");
    }
    let mut startup = pick_startup(egg, config);
    if cfg_str(config, "startup").is_none() {
        if let Some(s) = template_cfg.and_then(|t| cfg_str(t, "startup")) {
            startup = s;
        }
    }
    let mut body = json!({
        "name": name,
        "user": panel_user_id,
        "egg": egg_id,
        "docker_image": docker_image,
        "startup": startup,
        "environment": Value::Object(build_environment(egg, config)),
        "limits": build_limits(config),
        "feature_limits": build_feature_limits(config),
        "external_id": format!("oxibill-svc-{}", ctx.service.id),
        "start_on_completion": cfg_bool(config, "start_on_completion"),
        "oom_disabled": cfg_bool(config, "oom_disabled"),
    });
    match allocation {
        Some(a) => body["allocation"] = json!({ "default": a }),
        None => {
            let locs = cfg_str(config, "location_ids")
                .or_else(|| cfg_str(server_cfg, "location_ids"))
                .map(|s| parse_ids(&s))
                .unwrap_or_default();
            if locs.is_empty() {
                bail!("Aucune location de déploiement configurée (location_ids) ni node (node_id)");
            }
            let mut deploy = json!({
                "locations": locs,
                "dedicated_ip": cfg_bool(config, "dedicated_ip"),
                "port_range": [],
            });
            if let Some(pr) = cfg_str(config, "port_range") {
                let ranges: Vec<String> =
                    pr.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
                deploy["port_range"] = json!(ranges);
            }
            body["deploy"] = deploy;
        }
    }
    Ok(body)
}

/// Allocation principale (ip, port) et infos SFTP d'un serveur obtenu avec `include=allocations,node`.
pub fn parse_connection(attrs: &Value) -> (Option<String>, Option<u64>, Option<String>) {
    let primary = attrs["allocation"].as_i64();
    let allocs = attrs["relationships"]["allocations"]["data"].as_array().cloned().unwrap_or_default();
    let alloc = allocs
        .iter()
        .map(|a| &a["attributes"])
        .find(|a| a["id"].as_i64() == primary)
        .or_else(|| allocs.first().map(|a| &a["attributes"]))
        .cloned();
    let (ip, port) = match alloc {
        Some(a) => {
            let ip = a["alias"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or_else(|| a["ip"].as_str())
                .map(String::from);
            (ip, a["port"].as_u64())
        }
        None => (None, None),
    };
    let node = &attrs["relationships"]["node"]["attributes"];
    let sftp = node["fqdn"].as_str().filter(|s| !s.is_empty()).map(|fqdn| {
        let port = node["daemon_sftp"].as_u64().unwrap_or(2022);
        format!("sftp://{fqdn}:{port}")
    });
    (ip, port, sftp)
}

fn parse_file_entry(v: &Value) -> FileEntry {
    let a = &v["attributes"];
    let is_file = a["is_file"].as_bool().unwrap_or(true);
    let mime = a["mimetype"].as_str().unwrap_or_default().to_string();
    FileEntry {
        name: a["name"].as_str().unwrap_or_default().to_string(),
        is_dir: !is_file || mime == "inode/directory",
        size: a["size"].as_u64().unwrap_or(0),
        modified: a["modified_at"].as_str().unwrap_or_default().to_string(),
        mime,
    }
}

fn parse_backup(v: &Value) -> Backup {
    let a = &v["attributes"];
    Backup {
        id: a["uuid"].as_str().unwrap_or_default().to_string(),
        name: a["name"].as_str().unwrap_or_default().to_string(),
        size: a["bytes"].as_u64().unwrap_or(0),
        created_at: a["created_at"].as_str().unwrap_or_default().to_string(),
        completed: !a["completed_at"].is_null() && a["is_successful"].as_bool().unwrap_or(true),
    }
}

/// `/resources` (client) + limites (application, Mo) → statut.
pub fn parse_status(res: &Value, limits: Option<&Value>, suspended: bool) -> ServiceStatus {
    let a = &res["attributes"];
    let r = &a["resources"];
    let mut state = a["current_state"].as_str().unwrap_or("unknown").to_string();
    if state == "offline" {
        state = "stopped".into();
    }
    if suspended || a["is_suspended"].as_bool().unwrap_or(false) {
        state = "suspended".into();
    }
    let mb = 1024 * 1024u64;
    let (mem_total, disk_total, cores) = match limits {
        Some(l) => (
            l["memory"].as_u64().unwrap_or(0) * mb,
            l["disk"].as_u64().unwrap_or(0) * mb,
            l["cpu"].as_f64().unwrap_or(0.0) / 100.0,
        ),
        None => (0, 0, 0.0),
    };
    ServiceStatus {
        state,
        cpu_percent: r["cpu_absolute"].as_f64().unwrap_or(0.0),
        cpu_cores: cores,
        mem_used: r["memory_bytes"].as_u64().unwrap_or(0),
        mem_total,
        disk_used: r["disk_bytes"].as_u64().unwrap_or(0),
        disk_total,
        net_in: r["network_rx_bytes"].as_u64().unwrap_or(0),
        net_out: r["network_tx_bytes"].as_u64().unwrap_or(0),
        uptime: r["uptime"].as_u64().unwrap_or(0) / 1000,
        extra: json!({ "cpu_limit_percent": limits.map(|l| l["cpu"].clone()).unwrap_or(Value::Null) }),
    }
}

fn norm_dir(dir: &str) -> String {
    let d = dir.trim();
    if d.is_empty() { "/".into() } else if d.starts_with('/') { d.into() } else { format!("/{d}") }
}

fn enc(s: &str) -> String {
    urlencoding::encode(s).into_owned()
}

// ==================================================================== trait

#[async_trait]
impl Provisioner for Pterodactyl {
    fn kind(&self) -> &'static str {
        "pterodactyl"
    }

    fn capabilities(&self) -> Capabilities {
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

    fn server_fields(&self) -> Vec<Field> {
        vec![
            Field::new("location_ids", "Location(s) de déploiement par défaut", "text")
                .help("Ids de locations Pterodactyl séparés par des virgules (ex : 1,2)."),
            Field::new("nest_id", "Nest par défaut", "number").help("Utilisé si le produit/template ne précise pas de nest."),
        ]
    }

    fn product_fields(&self) -> Vec<Field> {
        vec![
            Field::new("nest_id", "Nest", "number").help("Id du nest (vide = nest par défaut du serveur)."),
            Field::new("egg_id", "Egg", "number").help("Egg utilisé si le client ne choisit pas de template."),
            Field::new("docker_image", "Image Docker (override)", "text").help("Vide = image de l'egg."),
            Field::new("startup", "Commande de démarrage (override)", "text").help("Vide = commande de l'egg."),
            Field::new("memory", "Mémoire (Mo)", "number").default("1024").required(),
            Field::new("swap", "Swap (Mo)", "number").default("0").help("-1 = illimité, 0 = désactivé."),
            Field::new("disk", "Disque (Mo)", "number").default("5120").required(),
            Field::new("io", "Poids IO", "number").default("500").help("10 à 1000."),
            Field::new("cpu", "CPU (%)", "number").default("100").help("100 = 1 cœur, 0 = illimité."),
            Field::new("threads", "Threads CPU", "text").help("Ex : 0,1 ou 0-3. Vide = tous."),
            Field::new("oom_disabled", "Désactiver l'OOM killer", "checkbox"),
            Field::new("databases", "Bases de données", "number").default("0"),
            Field::new("allocations", "Allocations (ports)", "number").default("1"),
            Field::new("backups", "Sauvegardes", "number").default("0"),
            Field::new("location_ids", "Location(s) (override)", "text").help("Ids séparés par des virgules ; vide = défaut du serveur."),
            Field::new("dedicated_ip", "IP dédiée", "checkbox").help("Exige une IP non utilisée par un autre serveur."),
            Field::new("port_range", "Plage de ports", "text").help("Ex : 25565-25600 (plusieurs plages séparées par des virgules)."),
            Field::new("node_id", "Node imposé", "number").help("Optionnel : déploie sur ce node (première allocation libre) au lieu du déploiement automatique."),
            Field::new("environment", "Variables d'environnement", "textarea")
                .help("JSON imposé, ex : {\"SERVER_JARFILE\": \"server.jar\"}. Le client peut surcharger via des options env_<VAR>."),
            Field::new("start_on_completion", "Démarrer après installation", "checkbox").default("1"),
        ]
    }

    async fn test_connection(&self) -> anyhow::Result<String> {
        let nodes = self.app(Method::GET, "/nodes?per_page=1", None, "liste des nodes").await?;
        let servers = self.app(Method::GET, "/servers?per_page=1", None, "liste des serveurs").await?;
        let total = |v: &Value| v["meta"]["pagination"]["total"].as_u64().unwrap_or_else(|| v["data"].as_array().map(|a| a.len() as u64).unwrap_or(0));
        let mut msg = format!("Pterodactyl : {} node(s), {} serveur(s)", total(&nodes), total(&servers));
        if !self.server.secret2.trim().is_empty() {
            let acc = self.client(Method::GET, "/account", None, "vérification de la clé client").await?;
            let a = &acc["attributes"];
            let admin = a["admin"].as_bool().unwrap_or(false);
            msg.push_str(&format!(", clé client OK ({})", a["username"].as_str().unwrap_or("?")));
            if !admin {
                msg.push_str(" — ATTENTION : ce compte n'est pas administrateur, la clé client ne donnera pas accès aux serveurs des clients");
            }
        } else {
            msg.push_str(", clé client non configurée (console, fichiers, sauvegardes indisponibles)");
        }
        Ok(msg)
    }

    async fn create(&self, ctx: &ProvisionCtx) -> anyhow::Result<ProvisionResult> {
        let (panel_user, created) = self.ensure_user(&ctx.user, &ctx.password).await?;
        let panel_user_id = panel_user["id"].as_i64().ok_or_else(|| anyhow!("Id utilisateur Pterodactyl manquant"))?;
        let username = panel_user["username"].as_str().unwrap_or_default().to_string();

        let (nest, egg_id) = self.egg_choice(ctx)?;
        let egg = self.fetch_egg(nest, egg_id).await?;

        let allocation = match cfg_i64(&ctx.config, "node_id").filter(|n| *n > 0) {
            Some(node) => Some(self.free_allocation(node).await?),
            None => None,
        };
        let body = build_create_payload(ctx, &self.server.config, panel_user_id, egg_id, &egg, allocation)?;
        let v = self.app(Method::POST, "/servers", Some(body), "création du serveur").await?;
        let attrs = &v["attributes"];
        let id = attrs["id"].as_i64().ok_or_else(|| anyhow!("Réponse de création sans id de serveur"))?;
        let identifier = attrs["identifier"].as_str().unwrap_or_default().to_string();

        let full = self
            .app(Method::GET, &format!("/servers/{id}?include=allocations,node"), None, "lecture du serveur créé")
            .await
            .map(|v| v["attributes"].clone())
            .unwrap_or(Value::Null);
        let (ip, port, sftp) = parse_connection(&full);

        let mut creds = json!({
            "username": username,
            "panel_url": self.base(),
        });
        if created {
            creds["password"] = json!(ctx.password);
        } else {
            creds["note"] = json!("Compte panel existant : utilisez votre mot de passe actuel (ou réinitialisez-le).");
        }
        if let Some(s) = sftp {
            creds["sftp"] = json!(s);
            if !identifier.is_empty() {
                creds["sftp_username"] = json!(format!("{username}.{identifier}"));
            }
        }
        if let Some(ip) = ip {
            creds["ip"] = json!(match port {
                Some(p) => format!("{ip}:{p}"),
                None => ip,
            });
        }
        if let Some(p) = port {
            creds["port"] = json!(p);
        }
        Ok(ProvisionResult {
            external_id: id.to_string(),
            external_ref: if identifier.is_empty() { None } else { Some(identifier) },
            credentials: creds,
        })
    }

    async fn suspend(&self, svc: &Service) -> anyhow::Result<()> {
        let id = Self::server_id(svc)?;
        self.app(Method::POST, &format!("/servers/{id}/suspend"), None, "suspension").await?;
        Ok(())
    }

    async fn unsuspend(&self, svc: &Service) -> anyhow::Result<()> {
        let id = Self::server_id(svc)?;
        self.app(Method::POST, &format!("/servers/{id}/unsuspend"), None, "réactivation").await?;
        Ok(())
    }

    async fn terminate(&self, svc: &Service) -> anyhow::Result<()> {
        let id = match svc.external_id.clone().filter(|s| !s.trim().is_empty()) {
            Some(i) => i,
            None => return Ok(()), // rien à supprimer
        };
        let resp = self
            .builder(Api::Application, Method::DELETE, &format!("/api/application/servers/{id}"))?
            .send()
            .await
            .context("Pterodactyl injoignable (suppression)")?;
        let status = resp.status();
        if status.is_success() || status.as_u16() == 404 {
            return Ok(());
        }
        let first = error_detail(&resp.text().await.unwrap_or_default());
        let resp = self
            .builder(Api::Application, Method::DELETE, &format!("/api/application/servers/{id}/force"))?
            .send()
            .await
            .context("Pterodactyl injoignable (suppression forcée)")?;
        let s2 = resp.status();
        if s2.is_success() || s2.as_u16() == 404 {
            return Ok(());
        }
        let second = error_detail(&resp.text().await.unwrap_or_default());
        bail!("Pterodactyl : échec de la suppression (HTTP {}) : {first} ; suppression forcée (HTTP {}) : {second}", status.as_u16(), s2.as_u16())
    }

    async fn change_package(&self, ctx: &ProvisionCtx) -> anyhow::Result<()> {
        let attrs = self.server_attrs(&ctx.service, "").await?;
        let alloc = attrs["allocation"].as_i64().ok_or_else(|| anyhow!("Allocation actuelle du serveur introuvable"))?;
        let id = Self::server_id(&ctx.service)?;
        let limits = build_limits(&ctx.config);
        let mut body = json!({
            "allocation": alloc,
            "limits": limits,
            "feature_limits": build_feature_limits(&ctx.config),
            "oom_disabled": cfg_bool(&ctx.config, "oom_disabled"),
        });
        // Champs à plat aussi (selon les versions 1.x, la validation lit l'un ou l'autre).
        for k in ["memory", "swap", "disk", "io", "cpu", "threads"] {
            if let Some(v) = limits.get(k) {
                body[k] = v.clone();
            }
        }
        self.app(Method::PATCH, &format!("/servers/{id}/build"), Some(body), "changement d'offre").await?;
        Ok(())
    }

    async fn power(&self, svc: &Service, action: PowerAction) -> anyhow::Result<()> {
        let ident = self.client_or_err(svc).await?;
        let signal = match action {
            PowerAction::Start => "start",
            PowerAction::Stop | PowerAction::Shutdown => "stop",
            PowerAction::Restart => "restart",
            PowerAction::Kill => "kill",
        };
        self.client(Method::POST, &format!("/servers/{ident}/power"), Some(json!({ "signal": signal })), "action d'alimentation")
            .await?;
        Ok(())
    }

    async fn status(&self, svc: &Service) -> anyhow::Result<ServiceStatus> {
        let attrs = self.server_attrs(svc, "").await?;
        let ident = match svc.external_ref.clone().filter(|s| !s.is_empty()) {
            Some(i) => i,
            None => attrs["identifier"].as_str().unwrap_or_default().to_string(),
        };
        let suspended = attrs["suspended"].as_bool().unwrap_or(false);
        if attrs["container"]["installed"].as_i64() == Some(0) || attrs["status"].as_str() == Some("installing") {
            return Ok(ServiceStatus { state: "installing".into(), ..parse_status(&Value::Null, Some(&attrs["limits"]), suspended) });
        }
        if suspended {
            return Ok(parse_status(&Value::Null, Some(&attrs["limits"]), true));
        }
        self.key(Api::Client)?;
        let res = self.client(Method::GET, &format!("/servers/{ident}/resources"), None, "lecture des ressources").await?;
        Ok(parse_status(&res, Some(&attrs["limits"]), false))
    }

    async fn send_command(&self, svc: &Service, command: &str) -> anyhow::Result<()> {
        let ident = self.client_or_err(svc).await?;
        self.client(Method::POST, &format!("/servers/{ident}/command"), Some(json!({ "command": command })), "envoi de commande")
            .await?;
        Ok(())
    }

    async fn reinstall(&self, ctx: &ProvisionCtx) -> anyhow::Result<()> {
        let id = Self::server_id(&ctx.service)?;
        if let Some(t) = &ctx.template {
            let attrs = self.server_attrs(&ctx.service, "").await?;
            let current_egg = attrs["egg"].as_i64();
            let (nest, egg_id) = self.egg_choice(ctx)?;
            if current_egg != Some(egg_id) {
                let egg = self.fetch_egg(nest, egg_id).await?;
                let image = pick_docker_image(&egg, &ctx.config, Some(&t.config));
                let startup = cfg_str(&ctx.config, "startup")
                    .or_else(|| cfg_str(&t.config, "startup"))
                    .unwrap_or_else(|| pick_startup(&egg, &Value::Null));
                let body = json!({
                    "startup": startup,
                    "environment": Value::Object(build_environment(&egg, &ctx.config)),
                    "egg": egg_id,
                    "image": image,
                    "skip_scripts": false,
                });
                self.app(Method::PATCH, &format!("/servers/{id}/startup"), Some(body), "changement d'egg").await?;
            }
        }
        self.app(Method::POST, &format!("/servers/{id}/reinstall"), None, "réinstallation").await?;
        Ok(())
    }

    async fn list_templates(&self) -> anyhow::Result<Vec<RemoteTemplate>> {
        let nests = self.app_list("/nests", "liste des nests").await?;
        let mut out = Vec::new();
        for n in nests {
            let na = &n["attributes"];
            let Some(nest_id) = na["id"].as_i64() else { continue };
            let nest_name = na["name"].as_str().unwrap_or_default();
            let eggs = self.app_list(&format!("/nests/{nest_id}/eggs"), "liste des eggs").await?;
            for e in eggs {
                let ea = &e["attributes"];
                let Some(egg_id) = ea["id"].as_i64() else { continue };
                out.push(RemoteTemplate {
                    external_ref: egg_id.to_string(),
                    name: format!("{nest_name} / {}", ea["name"].as_str().unwrap_or_default()),
                    family: "game".into(),
                    config: json!({
                        "nest_id": nest_id,
                        "docker_image": pick_docker_image(ea, &Value::Null, None),
                        "startup": ea["startup"].as_str().unwrap_or_default(),
                    }),
                });
            }
        }
        Ok(out)
    }

    async fn console(&self, svc: &Service) -> anyhow::Result<ConsoleInfo> {
        let ident = self.client_or_err(svc).await?;
        let v = self.client(Method::GET, &format!("/servers/{ident}/websocket"), None, "ouverture de la console").await?;
        let token = v["data"]["token"].as_str().ok_or_else(|| anyhow!("Jeton websocket absent de la réponse"))?;
        let socket = v["data"]["socket"].as_str().ok_or_else(|| anyhow!("URL websocket absente de la réponse"))?;
        Ok(ConsoleInfo::Terminal {
            ws_url: socket.to_string(),
            headers: vec![("Origin".into(), self.base())],
            auth_message: Some(json!({ "event": "auth", "args": [token] }).to_string()),
            verify_tls: self.server.verify_tls,
        })
    }

    async fn reset_password(&self, svc: &Service, new_password: &str) -> anyhow::Result<()> {
        let attrs = self.server_attrs(svc, "user").await?;
        let u = attrs["relationships"]["user"]["attributes"].clone();
        let uid = u["id"].as_i64().or_else(|| attrs["user"].as_i64()).ok_or_else(|| anyhow!("Propriétaire du serveur introuvable"))?;
        let u = if u["email"].is_string() {
            u
        } else {
            self.app(Method::GET, &format!("/users/{uid}"), None, "lecture de l'utilisateur").await?["attributes"].clone()
        };
        // On ne change que le mot de passe d'un compte créé par Oxibill pour CE client : jamais celui
        // d'un compte préexistant (administrateur du panel, autre client) rattaché au serveur.
        if !can_reset_panel_user(&u, svc.user_id) {
            bail!("Réinitialisation non supportée pour ce compte panel (compte non géré par Oxibill) : utilisez « Mot de passe oublié » sur le panel");
        }
        let mut body = json!({
            "email": u["email"],
            "username": u["username"],
            "first_name": u["first_name"],
            "last_name": u["last_name"],
            "password": new_password,
        });
        if let Some(l) = u["language"].as_str() {
            body["language"] = json!(l);
        }
        self.app(Method::PATCH, &format!("/users/{uid}"), Some(body), "réinitialisation du mot de passe").await?;
        Ok(())
    }

    // ---------------------------------------------------------------- fichiers

    async fn files_list(&self, svc: &Service, dir: &str) -> anyhow::Result<Vec<FileEntry>> {
        let ident = self.client_or_err(svc).await?;
        let v = self
            .client(Method::GET, &format!("/servers/{ident}/files/list?directory={}", enc(&norm_dir(dir))), None, "liste des fichiers")
            .await?;
        let mut list: Vec<FileEntry> = v["data"].as_array().map(|a| a.iter().map(parse_file_entry).collect()).unwrap_or_default();
        list.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
        Ok(list)
    }

    async fn file_read(&self, svc: &Service, path: &str) -> anyhow::Result<String> {
        let ident = self.client_or_err(svc).await?;
        let rb = self.builder(Api::Client, Method::GET, &format!("/api/client/servers/{ident}/files/contents?file={}", enc(path)))?;
        self.send_raw(rb, "lecture du fichier").await
    }

    async fn file_write(&self, svc: &Service, path: &str, content: &str) -> anyhow::Result<()> {
        let ident = self.client_or_err(svc).await?;
        let rb = self
            .builder(Api::Client, Method::POST, &format!("/api/client/servers/{ident}/files/write?file={}", enc(path)))?
            .header("Content-Type", "text/plain")
            .body(content.to_string());
        self.send_raw(rb, "écriture du fichier").await?;
        Ok(())
    }

    async fn file_delete(&self, svc: &Service, dir: &str, names: &[String]) -> anyhow::Result<()> {
        let ident = self.client_or_err(svc).await?;
        self.client(
            Method::POST,
            &format!("/servers/{ident}/files/delete"),
            Some(json!({ "root": norm_dir(dir), "files": names })),
            "suppression de fichiers",
        )
        .await?;
        Ok(())
    }

    async fn file_mkdir(&self, svc: &Service, dir: &str, name: &str) -> anyhow::Result<()> {
        let ident = self.client_or_err(svc).await?;
        self.client(
            Method::POST,
            &format!("/servers/{ident}/files/create-folder"),
            Some(json!({ "root": norm_dir(dir), "name": name })),
            "création du dossier",
        )
        .await?;
        Ok(())
    }

    async fn file_rename(&self, svc: &Service, dir: &str, from: &str, to: &str) -> anyhow::Result<()> {
        let ident = self.client_or_err(svc).await?;
        self.client(
            Method::PUT,
            &format!("/servers/{ident}/files/rename"),
            Some(json!({ "root": norm_dir(dir), "files": [{ "from": from, "to": to }] })),
            "renommage",
        )
        .await?;
        Ok(())
    }

    async fn file_download_url(&self, svc: &Service, path: &str) -> anyhow::Result<String> {
        let ident = self.client_or_err(svc).await?;
        let v = self
            .client(Method::GET, &format!("/servers/{ident}/files/download?file={}", enc(path)), None, "lien de téléchargement")
            .await?;
        v["attributes"]["url"].as_str().map(String::from).ok_or_else(|| anyhow!("URL de téléchargement absente"))
    }

    async fn file_upload_url(&self, svc: &Service, dir: &str) -> anyhow::Result<String> {
        let ident = self.client_or_err(svc).await?;
        let v = self.client(Method::GET, &format!("/servers/{ident}/files/upload"), None, "lien d'upload").await?;
        let url = v["attributes"]["url"].as_str().ok_or_else(|| anyhow!("URL d'upload absente"))?;
        let sep = if url.contains('?') { '&' } else { '?' };
        Ok(format!("{url}{sep}directory={}", enc(&norm_dir(dir))))
    }

    // ---------------------------------------------------------------- sauvegardes

    async fn backups_list(&self, svc: &Service) -> anyhow::Result<Vec<Backup>> {
        let ident = self.client_or_err(svc).await?;
        let v = self.client(Method::GET, &format!("/servers/{ident}/backups?per_page=100"), None, "liste des sauvegardes").await?;
        Ok(v["data"].as_array().map(|a| a.iter().map(parse_backup).collect()).unwrap_or_default())
    }

    async fn backup_create(&self, svc: &Service, name: &str) -> anyhow::Result<()> {
        let ident = self.client_or_err(svc).await?;
        let body = if name.trim().is_empty() { json!({}) } else { json!({ "name": name }) };
        self.client(Method::POST, &format!("/servers/{ident}/backups"), Some(body), "création de la sauvegarde").await?;
        Ok(())
    }

    async fn backup_restore(&self, svc: &Service, id: &str) -> anyhow::Result<()> {
        let ident = self.client_or_err(svc).await?;
        self.client(
            Method::POST,
            &format!("/servers/{ident}/backups/{}/restore", enc(id)),
            Some(json!({ "truncate": false })),
            "restauration de la sauvegarde",
        )
        .await?;
        Ok(())
    }

    async fn backup_delete(&self, svc: &Service, id: &str) -> anyhow::Result<()> {
        let ident = self.client_or_err(svc).await?;
        self.client(Method::DELETE, &format!("/servers/{ident}/backups/{}", enc(id)), None, "suppression de la sauvegarde")
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{OsTemplate, Product};
    use chrono::Utc;
    use rust_decimal::Decimal;

    fn user() -> User {
        User {
            id: 42,
            email: "Jean.Dupont+test@example.com".into(),
            password_hash: String::new(),
            first_name: "Jean".into(),
            last_name: "Dupont".into(),
            company: String::new(),
            address: String::new(),
            city: String::new(),
            zip: String::new(),
            country: String::new(),
            phone: String::new(),
            vat_number: String::new(),
            role: "client".into(),
            credit: Decimal::ZERO,
            totp_secret: None,
            email_verified: true,
            locked: false,
            language: "fr".into(),
            notes: String::new(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn ctx(config: Value, template: Option<OsTemplate>) -> ProvisionCtx {
        ProvisionCtx {
            service: Service {
                id: 7,
                user_id: 42,
                order_id: None,
                product_id: Some(1),
                server_id: Some(1),
                status: "pending".into(),
                label: "Mon serveur".into(),
                hostname: String::new(),
                billing_cycle: "monthly".into(),
                price: Decimal::ZERO,
                next_due: None,
                external_id: None,
                external_ref: None,
                template_id: None,
                options: json!({}),
                credentials: json!({}),
                suspend_reason: String::new(),
                last_error: String::new(),
                cancel_requested: false,
                cancel_reason: String::new(),
                created_at: Utc::now(),
                updated_at: Utc::now(),
            },
            product: Product {
                id: 1,
                category_id: None,
                slug: "mc".into(),
                name: "Minecraft".into(),
                description: String::new(),
                features: json!([]),
                module: "pterodactyl".into(),
                server_id: Some(1),
                module_config: config.clone(),
                ip_pool_id: None,
                ip_pool6_id: None,
                ipv4_count: 0,
                ipv6_count: 0,
                stock: None,
                setup_fee: Decimal::ZERO,
                allow_template_choice: true,
                visible: true,
                sort: 0,
                created_at: Utc::now(),
            },
            user: user(),
            config,
            template,
            ips: vec![],
            pool4: None,
            pool6: None,
            hostname: String::new(),
            password: "S3cret!".into(),
            ssh_keys: vec![],
        }
    }

    fn egg() -> Value {
        json!({
            "id": 5,
            "docker_image": "",
            "docker_images": {"Java 17": "ghcr.io/pterodactyl/yolks:java_17"},
            "startup": "java -jar {{SERVER_JARFILE}}",
            "relationships": {"variables": {"data": [
                {"attributes": {"env_variable": "SERVER_JARFILE", "default_value": "server.jar"}},
                {"attributes": {"env_variable": "VERSION", "default_value": "latest"}},
                {"attributes": {"env_variable": "BUILD", "default_value": null}}
            ]}}
        })
    }

    #[test]
    fn error_detail_extracts_first_errors() {
        let b = r#"{"errors":[{"code":"ValidationException","status":"422","detail":"The email has already been taken."}]}"#;
        assert_eq!(error_detail(b), "The email has already been taken.");
        assert_eq!(error_detail(""), "réponse vide");
        assert_eq!(error_detail("oops"), "oops");
    }

    #[test]
    fn reset_reserve_aux_comptes_oxibill() {
        assert!(can_reset_panel_user(&json!({"external_id": "oxibill-42", "root_admin": false}), 42));
        assert!(!can_reset_panel_user(&json!({"external_id": "oxibill-42", "root_admin": true}), 42));
        assert!(!can_reset_panel_user(&json!({"external_id": "oxibill-43"}), 42));
        assert!(!can_reset_panel_user(&json!({"external_id": null}), 42));
        assert!(refuse_admin(json!({"root_admin": true})).is_err());
        assert!(refuse_admin(json!({"root_admin": false})).is_ok());
    }

    #[test]
    fn usernames() {
        assert_eq!(username_from_email("Jean.Dupont+test@example.com", 1), "jean.dupont_test");
        assert_eq!(username_from_email("._a@x.fr", 9), "client9");
        assert_eq!(username_from_email("bob-@x.fr", 9), "bob");
    }

    #[test]
    fn environment_priority() {
        let cfg = json!({
            "environment": "{\"VERSION\": \"1.20.4\", \"EXTRA\": 3}",
            "env_SERVER_JARFILE": "paper.jar",
        });
        let env = build_environment(&egg(), &cfg);
        assert_eq!(env["SERVER_JARFILE"], "paper.jar");
        assert_eq!(env["VERSION"], "1.20.4");
        assert_eq!(env["EXTRA"], "3");
        assert_eq!(env["BUILD"], "");
    }

    #[test]
    fn create_payload_deploy() {
        let c = ctx(
            json!({"egg_id": 5, "nest_id": 1, "memory": "2048", "disk": 10240, "cpu": 200, "backups": 2,
                   "location_ids": "1, 3", "port_range": "25565-25600", "dedicated_ip": "1", "start_on_completion": true}),
            None,
        );
        let p = build_create_payload(&c, &json!({}), 11, 5, &egg(), None).unwrap();
        assert_eq!(p["name"], "Mon serveur");
        assert_eq!(p["user"], 11);
        assert_eq!(p["egg"], 5);
        assert_eq!(p["docker_image"], "ghcr.io/pterodactyl/yolks:java_17");
        assert_eq!(p["startup"], "java -jar {{SERVER_JARFILE}}");
        assert_eq!(p["limits"]["memory"], 2048);
        assert_eq!(p["limits"]["disk"], 10240);
        assert_eq!(p["limits"]["cpu"], 200);
        assert_eq!(p["limits"]["io"], 500);
        assert_eq!(p["feature_limits"]["backups"], 2);
        assert_eq!(p["external_id"], "oxibill-svc-7");
        assert_eq!(p["deploy"]["locations"], json!([1, 3]));
        assert_eq!(p["deploy"]["dedicated_ip"], true);
        assert_eq!(p["deploy"]["port_range"], json!(["25565-25600"]));
        assert_eq!(p["start_on_completion"], true);
        assert!(p.get("allocation").is_none());
    }

    #[test]
    fn create_payload_allocation_and_template() {
        let t = OsTemplate {
            id: 1,
            server_id: 1,
            name: "Minecraft / Paper".into(),
            external_ref: "5".into(),
            family: "game".into(),
            config: json!({"nest_id": 1, "docker_image": "img:tpl", "startup": "./start.sh"}),
            visible: true,
            sort: 0,
        };
        let c = ctx(json!({"egg_id": 3}), Some(t));
        let p = build_create_payload(&c, &json!({}), 11, 5, &egg(), Some(99)).unwrap();
        assert_eq!(p["allocation"]["default"], 99);
        assert!(p.get("deploy").is_none());
        assert_eq!(p["docker_image"], "img:tpl");
        assert_eq!(p["startup"], "./start.sh");
        // sans location ni node : erreur
        let c2 = ctx(json!({"egg_id": 3}), None);
        assert!(build_create_payload(&c2, &json!({}), 1, 5, &egg(), None).is_err());
        assert!(build_create_payload(&c2, &json!({"location_ids": "2"}), 1, 5, &egg(), None).is_ok());
    }

    #[test]
    fn connection_and_status_parsing() {
        let attrs = json!({
            "allocation": 12,
            "relationships": {
                "allocations": {"data": [
                    {"attributes": {"id": 11, "ip": "10.0.0.1", "alias": null, "port": 25566}},
                    {"attributes": {"id": 12, "ip": "10.0.0.1", "alias": "play.example.com", "port": 25565}}
                ]},
                "node": {"attributes": {"fqdn": "node1.example.com", "daemon_sftp": 2022}}
            }
        });
        let (ip, port, sftp) = parse_connection(&attrs);
        assert_eq!(ip.as_deref(), Some("play.example.com"));
        assert_eq!(port, Some(25565));
        assert_eq!(sftp.as_deref(), Some("sftp://node1.example.com:2022"));

        let res = json!({"attributes": {"current_state": "running", "is_suspended": false, "resources": {
            "memory_bytes": 1048576, "cpu_absolute": 12.5, "disk_bytes": 2048, "network_rx_bytes": 10,
            "network_tx_bytes": 20, "uptime": 65000}}});
        let s = parse_status(&res, Some(&json!({"memory": 1024, "disk": 2048, "cpu": 200})), false);
        assert_eq!(s.state, "running");
        assert_eq!(s.mem_total, 1024 * 1024 * 1024);
        assert_eq!(s.cpu_cores, 2.0);
        assert_eq!(s.uptime, 65);
        assert_eq!(s.net_out, 20);
    }

    #[test]
    fn backups_and_files() {
        let b = parse_backup(&json!({"attributes": {"uuid": "abc", "name": "b1", "bytes": 5, "created_at": "x", "completed_at": null, "is_successful": true}}));
        assert!(!b.completed);
        let f = parse_file_entry(&json!({"attributes": {"name": "world", "is_file": false, "size": 4096, "mimetype": "inode/directory", "modified_at": "t"}}));
        assert!(f.is_dir);
        assert_eq!(norm_dir(""), "/");
    }
}

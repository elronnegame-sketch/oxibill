//! Module Virtualizor (API admin, port 4085 par défaut).
//!
//! Requêtes : `https://hôte:port/index.php?act=<action>&api=json&apikey=<clé>&apipass=<pass>`
//! (+ `adminapikey`/`adminapipass`, forme utilisée par le SDK PHP officiel `admin.php`).
//! Les paramètres des actions passent en POST `application/x-www-form-urlencoded`
//! (tableaux PHP : `ips[]=…`). Les réponses JSON signalent les erreurs dans `error`
//! (tableau, objet ou chaîne) et les succès dans `done`.
use async_trait::async_trait;
use serde_json::{json, Value};

use super::{
    Capabilities, ConsoleInfo, Field, PowerAction, ProvisionCtx, ProvisionResult, Provisioner, RemoteTemplate,
    ServiceStatus,
};
use crate::models::{cfg_bool, cfg_i64, cfg_str, Server, Service};

const DEFAULT_ENDUSER_PORT: i64 = 4083;

type Params = Vec<(String, String)>;

pub struct Virtualizor {
    pub server: Server,
    pub http: reqwest::Client,
}

impl Virtualizor {
    pub fn new(server: Server) -> Self {
        let http = super::http_client(server.verify_tls);
        Self { server, http }
    }

    /// Hôte nu (sans schéma, port ni slash).
    fn host(&self) -> String {
        bare_host(&self.server.hostname)
    }

    fn enduser_port(&self) -> i64 {
        cfg_i64(&self.server.config, "enduser_port").filter(|p| *p > 0).unwrap_or(DEFAULT_ENDUSER_PORT)
    }

    fn panel_url(&self) -> String {
        format!("https://{}:{}/", self.host(), self.enduser_port())
    }

    fn base(&self) -> String {
        if self.server.port == 0 {
            format!("https://{}:4085", self.host())
        } else {
            self.server.base_url()
        }
    }

    /// Appel API : `query` = paramètres GET (hors authentification), `post` = corps form (None = GET).
    async fn call(&self, act: &str, query: &[(&str, String)], post: Option<Params>) -> anyhow::Result<Value> {
        let url = build_url(&self.base(), act, &self.server.username, &self.server.secret, query);
        let req = match post {
            Some(p) => self
                .http
                .post(&url)
                .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(serde_urlencoded::to_string(&p)?),
            None => self.http.get(&url),
        };
        let resp = req
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("Virtualizor injoignable ({act}) : {}", e.without_url()))?; // l URL contient la clé API
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            anyhow::bail!("Virtualizor a répondu HTTP {status} ({act}) : {}", truncate(&text, 300));
        }
        let v: Value = serde_json::from_str(text.trim()).map_err(|_| {
            anyhow::anyhow!(
                "Réponse Virtualizor illisible ({act}) — clé/mot de passe API ou IP autorisée incorrects ? {}",
                truncate(&text, 300)
            )
        })?;
        if let Some(err) = api_error(&v) {
            anyhow::bail!("Virtualizor a refusé l'action « {act} » : {err}");
        }
        Ok(v)
    }

    fn vpsid(svc: &Service) -> anyhow::Result<String> {
        svc.external_id
            .clone()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("Service sans identifiant Virtualizor (vpsid)"))
    }

    /// Fiche du VPS dans la liste admin (`act=vs&search=1&vpsid=`).
    async fn vps_info(&self, vpsid: &str) -> anyhow::Result<Value> {
        let v = self
            .call("vs", &[("search", "1".into()), ("vpsid", vpsid.into()), ("page", "1".into()), ("reslen", "1".into())], None)
            .await?;
        find_vps(&v, vpsid).ok_or_else(|| anyhow::anyhow!("VPS {vpsid} introuvable sur Virtualizor"))
    }

    async fn managevps(&self, vpsid: &str, params: Params) -> anyhow::Result<Value> {
        let mut p: Params = vec![("editvps".into(), "1".into()), ("theme_edit".into(), "1".into())];
        p.extend(params);
        self.call("managevps", &[("vpsid", vpsid.into())], Some(p)).await
    }
}

// ---------------------------------------------------------------------------
// Logique pure (testée)
// ---------------------------------------------------------------------------

fn bare_host(h: &str) -> String {
    let h = h.trim().trim_start_matches("https://").trim_start_matches("http://");
    let h = h.split('/').next().unwrap_or("");
    // retire un éventuel :port (hors IPv6 entre crochets)
    if h.starts_with('[') {
        h.split(']').next().map(|s| format!("{s}]")).unwrap_or_default()
    } else {
        h.split(':').next().unwrap_or("").to_string()
    }
}

fn truncate(s: &str, n: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= n { s.to_string() } else { format!("{}…", s.chars().take(n).collect::<String>()) }
}

fn build_url(base: &str, act: &str, key: &str, pass: &str, query: &[(&str, String)]) -> String {
    let mut pairs: Vec<(&str, String)> = vec![
        ("act", act.to_string()),
        ("api", "json".into()),
        ("apikey", key.to_string()),
        ("apipass", pass.to_string()),
        ("adminapikey", key.to_string()),
        ("adminapipass", pass.to_string()),
    ];
    pairs.extend(query.iter().cloned());
    let qs = serde_urlencoded::to_string(&pairs).unwrap_or_default();
    format!("{}/index.php?{}", base.trim_end_matches('/'), qs)
}

/// Texte d'erreur d'une réponse Virtualizor (`error` non vide), sinon None.
fn api_error(v: &Value) -> Option<String> {
    let e = v.get("error")?;
    let msgs: Vec<String> = match e {
        Value::String(s) if !s.trim().is_empty() => vec![s.trim().to_string()],
        Value::Array(a) => a.iter().filter_map(value_text).collect(),
        Value::Object(o) => o.values().filter_map(value_text).collect(),
        _ => vec![],
    };
    if msgs.is_empty() { None } else { Some(msgs.join(" ; ")) }
}

fn value_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        Value::Array(_) | Value::Object(_) => Some(v.to_string()),
        _ => None,
    }
}

fn as_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn as_f64(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0.0),
        Some(Value::Bool(b)) => if *b { 1.0 } else { 0.0 },
        _ => 0.0,
    }
}

/// vpsid renvoyé par `addvs` : `newvs.vpsid`, `vs_info.vpsid`, `done.vpsid` ou `vpsid`.
fn extract_vpsid(v: &Value) -> Option<String> {
    for k in ["newvs", "vs_info", "done"] {
        if let Some(id) = v.get(k).and_then(|o| o.get("vpsid")).and_then(as_string) {
            return Some(id);
        }
    }
    v.get("vpsid").and_then(as_string)
}

/// Trouve un VPS dans la réponse `act=vs` (`vs` = objet indexé par vpsid ou tableau).
fn find_vps(v: &Value, vpsid: &str) -> Option<Value> {
    match v.get("vs")? {
        Value::Object(m) => m.get(vpsid).cloned().or_else(|| {
            m.values().find(|x| x.get("vpsid").and_then(as_string).as_deref() == Some(vpsid)).cloned()
        }),
        Value::Array(a) => a.iter().find(|x| x.get("vpsid").and_then(as_string).as_deref() == Some(vpsid)).cloned(),
        _ => None,
    }
}

fn push(p: &mut Params, k: &str, v: impl Into<String>) {
    p.push((k.to_string(), v.into()));
}

/// Copie `cfg[key]` (si non vide) vers le paramètre `param`.
fn push_cfg(p: &mut Params, cfg: &Value, key: &str, param: &str) {
    if let Some(v) = cfg_str(cfg, key) {
        push(p, param, v);
    }
}

/// Ressources communes à addvs et managevps.
fn resource_params(cfg: &Value) -> Params {
    let mut p = Params::new();
    for (key, param) in [
        ("space", "space"),
        ("ram", "ram"),
        ("swap", "swapram"),
        ("bandwidth", "bandwidth"),
        ("cores", "cores"),
        ("cpu", "cpu"),
        ("cpu_percent", "cpu_percent"),
        ("network_speed", "network_speed"),
        ("upload_speed", "upload_speed"),
    ] {
        push_cfg(&mut p, cfg, key, param);
    }
    p
}

/// Paramètres POST de `act=addvs`.
fn addvs_params(ctx: &ProvisionCtx, server_cfg: &Value, vncpass: &str) -> anyhow::Result<Params> {
    let cfg = &ctx.config;
    let mut p = Params::new();
    push(&mut p, "addvps", "1");
    let virt = cfg_str(cfg, "virt").or_else(|| cfg_str(server_cfg, "virt")).unwrap_or_else(|| "kvm".into());
    push(&mut p, "virt", virt);

    // Nœud : produit > serveur ; groupe de serveurs éventuel.
    let serid = cfg_str(cfg, "serid").or_else(|| cfg_str(server_cfg, "serid")).unwrap_or_else(|| "0".into());
    push(&mut p, "serid", serid.clone());
    push(&mut p, "slave_server", serid);
    if let Some(g) = cfg_str(cfg, "server_group").or_else(|| cfg_str(server_cfg, "server_group")) {
        push(&mut p, "server_group", g);
        push(&mut p, "node_select", "1");
    }
    if let Some(plid) = cfg_str(cfg, "plid").or_else(|| cfg_str(server_cfg, "plid")).filter(|s| s != "0") {
        push(&mut p, "plid", plid);
    }

    // Utilisateur (créé s'il n'existe pas, associé par e-mail sinon).
    push(&mut p, "user_email", ctx.user.email.clone());
    push(&mut p, "user_pass", ctx.password.clone());
    push(&mut p, "fname", ctx.user.first_name.clone());
    push(&mut p, "lname", ctx.user.last_name.clone());

    let tpl = ctx.template.as_ref().ok_or_else(|| anyhow::anyhow!("Aucun template d'OS choisi pour ce VPS"))?;
    push(&mut p, "osid", tpl.external_ref.clone());
    push(&mut p, "hostname", ctx.hostname.clone());
    push(&mut p, "rootpass", ctx.password.clone());

    if cfg_bool(cfg, "use_pool") {
        let (v4, v6): (Vec<_>, Vec<_>) = ctx.ips.iter().partition(|ip| !ip.address.contains(':'));
        for ip in &v4 {
            push(&mut p, "ips[]", ip.address.clone());
        }
        for ip in &v6 {
            push(&mut p, "ips6[]", ip.address.clone());
            push(&mut p, "ipv6[]", ip.address.clone());
        }
        push(&mut p, "num_ips", v4.len().to_string());
        push(&mut p, "num_ips6", v6.len().to_string());
    } else {
        push(&mut p, "num_ips", cfg_str(cfg, "num_ips").unwrap_or_else(|| "1".into()));
        push_cfg(&mut p, cfg, "num_ips6", "num_ips6");
    }

    p.extend(resource_params(cfg));
    if let Some(st) = cfg_str(cfg, "storage") {
        push(&mut p, "stid", st);
    }

    let vnc = !matches!(cfg.get("vnc"), Some(Value::Bool(false))) && cfg_str(cfg, "vnc").as_deref() != Some("0");
    push(&mut p, "vnc", if vnc { "1" } else { "0" });
    if vnc {
        push(&mut p, "vncpass", vncpass);
    }
    if !ctx.ssh_keys.is_empty() {
        push(&mut p, "sshkey", ctx.ssh_keys.join("\n"));
    }
    push(&mut p, "noemail", "1");
    Ok(p)
}

/// Paramètres POST de `act=rebuild`.
fn rebuild_params(vpsid: &str, osid: &str, password: &str) -> Params {
    vec![
        ("vpsid".into(), vpsid.into()),
        ("osid".into(), osid.into()),
        ("newpass".into(), password.into()),
        ("conf".into(), password.into()),
        ("reos".into(), "1".into()),
        ("eu_send_rebuild_email".into(), "0".into()),
    ]
}

fn power_action(a: PowerAction) -> &'static str {
    match a {
        PowerAction::Start => "start",
        PowerAction::Stop | PowerAction::Shutdown => "stop",
        PowerAction::Restart => "restart",
        PowerAction::Kill => "poweroff",
    }
}

fn guess_family(name: &str) -> String {
    let n = name.to_lowercase();
    if n.contains("win") { "windows".into() } else if n.contains("bsd") { "other".into() } else { "linux".into() }
}

/// `act=ostemplates` → `ostemplates` (objet indexé par osid ou tableau).
fn parse_templates(v: &Value) -> Vec<RemoteTemplate> {
    let items: Vec<(Option<String>, &Value)> = match v.get("ostemplates") {
        Some(Value::Object(m)) => m.iter().map(|(k, x)| (Some(k.clone()), x)).collect(),
        Some(Value::Array(a)) => a.iter().map(|x| (None, x)).collect(),
        _ => vec![],
    };
    let mut out: Vec<RemoteTemplate> = items
        .into_iter()
        .filter_map(|(k, t)| {
            let osid = t.get("osid").and_then(as_string).or(k)?;
            let name = t
                .get("name")
                .and_then(as_string)
                .or_else(|| t.get("filename").and_then(as_string))
                .unwrap_or_else(|| format!("OS {osid}"));
            let virt = t.get("type").and_then(as_string).unwrap_or_default();
            let distro = t.get("distro").and_then(as_string).unwrap_or_default();
            let family = guess_family(&format!("{name} {distro}"));
            Some(RemoteTemplate {
                external_ref: osid,
                name: if virt.is_empty() { name } else { format!("{name} ({virt})") },
                family,
                config: json!({ "virt": virt, "distro": distro }),
            })
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Statut via `act=vs&vs_status=<vpsid>` (+ indicateur `suspended` de la fiche VPS).
fn parse_status(v: &Value, vpsid: &str, suspended: bool) -> ServiceStatus {
    let s = v.get("status").and_then(|m| m.get(vpsid)).cloned().unwrap_or(Value::Null);
    let code = match s.get("status") {
        Some(x) => as_f64(Some(x)) as i64,
        None => match &s {
            Value::Number(_) | Value::String(_) => as_f64(Some(&s)) as i64,
            _ => -1,
        },
    };
    let state = if suspended {
        "suspended"
    } else {
        match code {
            1 => "running",
            0 => "stopped",
            2 => "suspended",
            _ => "unknown",
        }
    };
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = MB * 1024.0;
    ServiceStatus {
        state: state.into(),
        cpu_percent: as_f64(s.get("used_cpu")),
        cpu_cores: as_f64(s.get("cores")),
        mem_used: (as_f64(s.get("used_ram")) * MB) as u64,
        mem_total: (as_f64(s.get("ram")) * MB) as u64,
        disk_used: (as_f64(s.get("used_disk")) * GB) as u64,
        disk_total: (as_f64(s.get("disk")) * GB) as u64,
        net_in: as_f64(s.get("net_in")) as u64,
        net_out: as_f64(s.get("net_out")) as u64,
        uptime: as_f64(s.get("uptime")) as u64,
        extra: s,
    }
}

/// Construit la console noVNC depuis la réponse `act=vnc&novnc=<vpsid>`.
/// Virtualizor sert son proxy websockify sur le port enduser : `wss://hôte:port/novnc/?virttoken=<jeton>`.
fn parse_vnc(v: &Value, default_host: &str, port: i64, verify_tls: bool) -> Option<ConsoleInfo> {
    let info = v.get("info").filter(|i| i.is_object()).unwrap_or(v);
    let token = ["virttoken", "token", "novnc_token", "novnc"]
        .iter()
        .find_map(|k| info.get(*k).and_then(as_string).or_else(|| v.get(*k).and_then(as_string)))?;
    let password = ["password", "vncpass", "vnc_password"]
        .iter()
        .find_map(|k| info.get(*k).and_then(as_string));
    let host = ["novnc_host", "host", "vnc_host"]
        .iter()
        .find_map(|k| info.get(*k).and_then(as_string))
        .filter(|h| h != "127.0.0.1" && h != "localhost")
        .unwrap_or_else(|| default_host.to_string());
    let ws_url = format!("wss://{host}:{port}/novnc/?virttoken={}", urlencoding::encode(&token));
    Some(ConsoleInfo::Vnc { ws_url, headers: vec![], password, verify_tls })
}

fn virt_choices() -> Vec<(&'static str, &'static str)> {
    vec![
        ("kvm", "KVM"),
        ("openvz", "OpenVZ 7"),
        ("xen", "Xen PV"),
        ("xenhvm", "Xen HVM"),
        ("lxc", "LXC"),
        ("proxk", "Proxmox KVM"),
        ("proxl", "Proxmox LXC"),
        ("proxo", "Proxmox OpenVZ"),
        ("vzk", "Virtuozzo KVM"),
        ("vzo", "Virtuozzo OpenVZ"),
    ]
}

#[async_trait]
impl Provisioner for Virtualizor {
    fn kind(&self) -> &'static str { "virtualizor" }

    fn capabilities(&self) -> Capabilities {
        let novnc = cfg_str(&self.server.config, "console_mode").as_deref() != Some("panel");
        Capabilities {
            power: true,
            console: if novnc { "vnc" } else { "external" },
            reinstall: true,
            templates: true,
            stats: true,
            reset_password: true,
            hostname: true,
            uses_ip_pool: true,
            ..Default::default()
        }
    }

    fn server_fields(&self) -> Vec<Field> {
        vec![
            Field::new("enduser_port", "Port du panel client (enduser)", "number")
                .default("4083")
                .help("Port HTTPS du panel enduser Virtualizor (liens client et proxy noVNC). Le port de connexion ci-dessus est celui de l'API admin (4085)."),
            Field::new("virt", "Virtualisation par défaut", "select").default("kvm").choices(virt_choices()),
            Field::new("serid", "Serveur / slave (serid)", "number")
                .default("0")
                .help("ID du nœud Virtualizor (0 = maître). Peut être surchargé par produit."),
            Field::new("server_group", "Groupe de serveurs (sgid)", "number")
                .help("Optionnel : laisse Virtualizor choisir le nœud dans ce groupe."),
            Field::new("plid", "Plan par défaut (plid)", "number").help("Optionnel : plan Virtualizor appliqué à la création."),
            Field::new("console_mode", "Console", "select")
                .default("novnc")
                .choices(vec![("novnc", "noVNC relayé par Oxibill"), ("panel", "Lien vers le panel enduser")]),
        ]
    }

    fn product_fields(&self) -> Vec<Field> {
        vec![
            Field::new("virt", "Virtualisation", "select").default("kvm").choices(virt_choices()),
            Field::new("plid", "Plan Virtualizor (plid)", "number").help("Optionnel : si renseigné, Virtualizor applique ce plan."),
            Field::new("space", "Disque (Go)", "number").default("20").required(),
            Field::new("ram", "RAM (Mo)", "number").default("1024").required(),
            Field::new("swap", "Swap (Mo)", "number").default("0"),
            Field::new("bandwidth", "Bande passante (Go/mois)", "number").default("0").help("0 = illimité"),
            Field::new("cores", "Cœurs CPU", "number").default("1").required(),
            Field::new("cpu", "Poids CPU", "number").default("1000"),
            Field::new("cpu_percent", "Limite CPU (%)", "number").default("0").help("0 = sans limite"),
            Field::new("network_speed", "Débit descendant (KB/s)", "number").default("0").help("0 = illimité"),
            Field::new("upload_speed", "Débit montant (KB/s)", "number").default("0").help("0 = illimité"),
            Field::new("use_pool", "Utiliser les IP du pool Oxibill", "checkbox")
                .default("1")
                .help("Les IP attribuées par Oxibill sont transmises à Virtualizor (elles doivent exister dans un pool Virtualizor)."),
            Field::new("num_ips", "Nombre d'IPv4 (sans pool)", "number").default("1").help("Utilisé seulement si le pool Oxibill est désactivé."),
            Field::new("num_ips6", "Nombre d'IPv6 (sans pool)", "number").default("0").help("Utilisé seulement si le pool Oxibill est désactivé."),
            Field::new("serid", "Serveur / slave (serid)", "number").help("Surcharge le nœud défini sur le serveur."),
            Field::new("vnc", "Activer VNC", "checkbox").default("1"),
            Field::new("storage", "Stockage (stid)", "number").help("Optionnel : ID du stockage Virtualizor."),
        ]
    }

    async fn test_connection(&self) -> anyhow::Result<String> {
        let info = self.call("serverinfo", &[], None).await?;
        let version = info
            .get("info")
            .and_then(|i| i.get("version"))
            .and_then(as_string)
            .unwrap_or_else(|| "?".into());
        let servers = self.call("servers", &[], None).await.ok();
        let n = servers
            .as_ref()
            .and_then(|s| s.get("servs"))
            .map(|s| match s {
                Value::Object(m) => m.len(),
                Value::Array(a) => a.len(),
                _ => 0,
            })
            .unwrap_or(0);
        Ok(format!("Virtualizor {version}, {n} serveur(s)"))
    }

    async fn create(&self, ctx: &ProvisionCtx) -> anyhow::Result<ProvisionResult> {
        let vncpass = crate::crypto::random_password(10);
        let params = addvs_params(ctx, &self.server.config, &vncpass)?;
        let v = self.call("addvs", &[], Some(params)).await?;
        let vpsid = extract_vpsid(&v).ok_or_else(|| {
            anyhow::anyhow!("Virtualizor n'a pas renvoyé de vpsid après la création : {}", truncate(&v.to_string(), 300))
        })?;
        let ip = ctx
            .ips
            .iter()
            .find(|i| i.is_primary)
            .or_else(|| ctx.ips.first())
            .map(|i| i.address.clone())
            .or_else(|| {
                v.get("newvs").and_then(|n| n.get("ips")).and_then(|ips| match ips {
                    Value::Object(m) => m.values().find_map(as_string),
                    Value::Array(a) => a.iter().find_map(as_string),
                    _ => None,
                })
            })
            .unwrap_or_default();
        Ok(ProvisionResult {
            external_id: vpsid,
            external_ref: None,
            credentials: json!({ "username": "root", "ip": ip, "panel_url": self.panel_url() }),
        })
    }

    async fn suspend(&self, svc: &Service) -> anyhow::Result<()> {
        let id = Self::vpsid(svc)?;
        let reason = if svc.suspend_reason.is_empty() { "Suspendu par la facturation".into() } else { svc.suspend_reason.clone() };
        self.call("vs", &[("suspend", id)], Some(vec![("suspend_reason".into(), reason)])).await?;
        Ok(())
    }

    async fn unsuspend(&self, svc: &Service) -> anyhow::Result<()> {
        let id = Self::vpsid(svc)?;
        self.call("vs", &[("unsuspend", id)], None).await?;
        Ok(())
    }

    async fn terminate(&self, svc: &Service) -> anyhow::Result<()> {
        let id = Self::vpsid(svc)?;
        self.call("vs", &[("delete", id)], None).await?;
        Ok(())
    }

    async fn change_package(&self, ctx: &ProvisionCtx) -> anyhow::Result<()> {
        let id = Self::vpsid(&ctx.service)?;
        let mut p = resource_params(&ctx.config);
        if let Some(plid) = cfg_str(&ctx.config, "plid").filter(|s| s != "0") {
            push(&mut p, "plid", plid);
        }
        self.managevps(&id, p).await?;
        Ok(())
    }

    async fn power(&self, svc: &Service, action: PowerAction) -> anyhow::Result<()> {
        let id = Self::vpsid(svc)?;
        self.call("vs", &[("action", power_action(action).into()), ("serid", "0".into()), ("vpsid", id)], None)
            .await?;
        Ok(())
    }

    async fn status(&self, svc: &Service) -> anyhow::Result<ServiceStatus> {
        let id = Self::vpsid(svc)?;
        let suspended = match self.vps_info(&id).await {
            Ok(i) => as_f64(i.get("suspended")) as i64 == 1,
            Err(_) => false,
        };
        let v = self.call("vs", &[("vs_status", id.clone())], None).await?;
        Ok(parse_status(&v, &id, suspended))
    }

    async fn reinstall(&self, ctx: &ProvisionCtx) -> anyhow::Result<()> {
        let id = Self::vpsid(&ctx.service)?;
        let tpl = ctx.template.as_ref().ok_or_else(|| anyhow::anyhow!("Aucun template d'OS choisi pour la réinstallation"))?;
        let serid = self
            .vps_info(&id)
            .await
            .ok()
            .and_then(|i| i.get("serid").and_then(as_string))
            .filter(|s| s != "0");
        let query: Vec<(&str, String)> = serid.map(|s| vec![("changeserid", s)]).unwrap_or_default();
        self.call("rebuild", &query, Some(rebuild_params(&id, &tpl.external_ref, &ctx.password))).await?;
        Ok(())
    }

    async fn list_templates(&self) -> anyhow::Result<Vec<RemoteTemplate>> {
        let v = self.call("ostemplates", &[("page", "1".into()), ("reslen", "1000".into())], None).await?;
        Ok(parse_templates(&v))
    }

    async fn console(&self, svc: &Service) -> anyhow::Result<ConsoleInfo> {
        let id = Self::vpsid(svc)?;
        let external = ConsoleInfo::External { url: self.panel_url() };
        if cfg_str(&self.server.config, "console_mode").as_deref() == Some("panel") {
            return Ok(external);
        }
        let v = self.call("vnc", &[("novnc", id.clone())], Some(vec![("novnc".into(), id)])).await?;
        Ok(parse_vnc(&v, &self.host(), self.enduser_port(), self.server.verify_tls).unwrap_or(external))
    }

    async fn reset_password(&self, svc: &Service, new_password: &str) -> anyhow::Result<()> {
        let id = Self::vpsid(svc)?;
        self.managevps(&id, vec![("rootpass".into(), new_password.into())]).await?;
        Ok(())
    }

    async fn set_hostname(&self, svc: &Service, hostname: &str) -> anyhow::Result<()> {
        let id = Self::vpsid(svc)?;
        self.managevps(&id, vec![("hostname".into(), hostname.into())]).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{IpAddress, OsTemplate, Product, User};
    use chrono::Utc;
    use rust_decimal::Decimal;

    fn ip(addr: &str, primary: bool) -> IpAddress {
        IpAddress {
            id: 1, pool_id: 1, address: addr.into(), status: "assigned".into(), service_id: Some(1),
            is_primary: primary, mac: String::new(), rdns: String::new(), note: String::new(),
        }
    }

    fn ctx(config: Value) -> ProvisionCtx {
        let now = Utc::now();
        ProvisionCtx {
            service: Service {
                id: 1, user_id: 1, order_id: None, product_id: Some(1), server_id: Some(1), status: "pending".into(),
                label: String::new(), hostname: "vps.example.com".into(), billing_cycle: "monthly".into(),
                price: Decimal::ZERO, next_due: None, external_id: None, external_ref: None, template_id: Some(1),
                options: json!({}), credentials: json!({}), suspend_reason: String::new(), last_error: String::new(),
                cancel_requested: false, cancel_reason: String::new(), created_at: now, updated_at: now,
            },
            product: Product {
                id: 1, category_id: None, slug: "vps".into(), name: "VPS".into(), description: String::new(),
                features: json!([]), module: "virtualizor".into(), server_id: Some(1), module_config: config.clone(),
                ip_pool_id: None, ip_pool6_id: None, ipv4_count: 1, ipv6_count: 1, stock: None,
                setup_fee: Decimal::ZERO, allow_template_choice: true, visible: true, sort: 0, created_at: now,
            },
            user: User {
                id: 1, email: "client@example.com".into(), password_hash: String::new(), first_name: "Jean".into(),
                last_name: "Dupont".into(), company: String::new(), address: String::new(), city: String::new(),
                zip: String::new(), country: "FR".into(), phone: String::new(), vat_number: String::new(),
                role: "client".into(), credit: Decimal::ZERO, totp_secret: None, email_verified: true, locked: false,
                language: "fr".into(), notes: String::new(), created_at: now, updated_at: now,
            },
            config,
            template: Some(OsTemplate {
                id: 1, server_id: 1, name: "Debian 12".into(), external_ref: "123".into(), family: "linux".into(),
                config: json!({}), visible: true, sort: 0,
            }),
            ips: vec![ip("203.0.113.10", true), ip("2001:db8::10", false)],
            pool4: None,
            pool6: None,
            hostname: "vps.example.com".into(),
            password: "S3cret!".into(),
            ssh_keys: vec!["ssh-ed25519 AAAA test".into()],
        }
    }

    fn get<'a>(p: &'a Params, k: &str) -> Vec<&'a str> {
        p.iter().filter(|(a, _)| a == k).map(|(_, b)| b.as_str()).collect()
    }

    #[test]
    fn url_contient_auth_et_action() {
        let u = build_url("https://v.example.com:4085/", "vs", "KEY", "p&ss", &[("vpsid", "12".into())]);
        assert!(u.starts_with("https://v.example.com:4085/index.php?act=vs&api=json&apikey=KEY&apipass=p%26ss"));
        assert!(u.contains("adminapikey=KEY"));
        assert!(u.ends_with("&vpsid=12"));
    }

    #[test]
    fn hote_nu() {
        assert_eq!(bare_host("https://v.example.com:4085/"), "v.example.com");
        assert_eq!(bare_host("v.example.com"), "v.example.com");
        assert_eq!(bare_host("[2001:db8::1]:4085"), "[2001:db8::1]");
    }

    #[test]
    fn erreurs_api() {
        assert_eq!(api_error(&json!({"error": []})), None);
        assert_eq!(api_error(&json!({"done": 1})), None);
        assert_eq!(api_error(&json!({"error": ["Invalid OS"]})).unwrap(), "Invalid OS");
        let e = api_error(&json!({"error": {"osid": "OS invalide", "ram": "RAM trop faible"}})).unwrap();
        assert!(e.contains("OS invalide") && e.contains("RAM trop faible"));
        assert_eq!(api_error(&json!({"error": "Accès refusé"})).unwrap(), "Accès refusé");
    }

    #[test]
    fn vpsid_creation() {
        assert_eq!(extract_vpsid(&json!({"newvs": {"vpsid": 42}})).unwrap(), "42");
        assert_eq!(extract_vpsid(&json!({"vs_info": {"vpsid": "43"}})).unwrap(), "43");
        assert_eq!(extract_vpsid(&json!({"done": {"vpsid": "44"}})).unwrap(), "44");
        assert!(extract_vpsid(&json!({"done": true})).is_none());
    }

    #[test]
    fn addvs_avec_pool() {
        let c = ctx(json!({"virt": "kvm", "use_pool": true, "space": 20, "ram": "2048", "swap": 512, "cores": 2,
                           "bandwidth": 0, "plid": "", "vnc": "1", "storage": "3"}));
        let p = addvs_params(&c, &json!({"serid": "2"}), "vncpw").unwrap();
        assert_eq!(get(&p, "virt"), ["kvm"]);
        assert_eq!(get(&p, "serid"), ["2"]);
        assert_eq!(get(&p, "osid"), ["123"]);
        assert_eq!(get(&p, "rootpass"), ["S3cret!"]);
        assert_eq!(get(&p, "user_email"), ["client@example.com"]);
        assert_eq!(get(&p, "ips[]"), ["203.0.113.10"]);
        assert_eq!(get(&p, "ips6[]"), ["2001:db8::10"]);
        assert_eq!(get(&p, "num_ips"), ["1"]);
        assert_eq!(get(&p, "space"), ["20"]);
        assert_eq!(get(&p, "ram"), ["2048"]);
        assert_eq!(get(&p, "swapram"), ["512"]);
        assert_eq!(get(&p, "stid"), ["3"]);
        assert_eq!(get(&p, "vncpass"), ["vncpw"]);
        assert_eq!(get(&p, "sshkey"), ["ssh-ed25519 AAAA test"]);
        assert!(get(&p, "plid").is_empty());
        let body = serde_urlencoded::to_string(&p).unwrap();
        assert!(body.contains("ips%5B%5D=203.0.113.10"));
    }

    #[test]
    fn addvs_sans_pool() {
        let c = ctx(json!({"use_pool": false, "num_ips": 2, "num_ips6": 1, "plid": 5, "vnc": false}));
        let p = addvs_params(&c, &json!({"virt": "openvz"}), "x").unwrap();
        assert_eq!(get(&p, "virt"), ["openvz"]);
        assert!(get(&p, "ips[]").is_empty());
        assert_eq!(get(&p, "num_ips"), ["2"]);
        assert_eq!(get(&p, "num_ips6"), ["1"]);
        assert_eq!(get(&p, "plid"), ["5"]);
        assert_eq!(get(&p, "vnc"), ["0"]);
        assert!(get(&p, "vncpass").is_empty());
    }

    #[test]
    fn rebuild() {
        let p = rebuild_params("7", "99", "pw");
        assert_eq!(get(&p, "reos"), ["1"]);
        assert_eq!(get(&p, "newpass"), ["pw"]);
        assert_eq!(get(&p, "conf"), ["pw"]);
        assert_eq!(get(&p, "eu_send_rebuild_email"), ["0"]);
    }

    #[test]
    fn actions_alimentation() {
        assert_eq!(power_action(PowerAction::Start), "start");
        assert_eq!(power_action(PowerAction::Shutdown), "stop");
        assert_eq!(power_action(PowerAction::Kill), "poweroff");
        assert_eq!(power_action(PowerAction::Restart), "restart");
    }

    #[test]
    fn templates() {
        let v = json!({"ostemplates": {
            "12": {"osid": "12", "type": "kvm", "name": "Windows Server 2022", "distro": "windows"},
            "5": {"type": "kvm", "name": "Debian 12", "distro": "debian"}
        }});
        let t = parse_templates(&v);
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].external_ref, "5");
        assert_eq!(t[0].family, "linux");
        assert_eq!(t[1].family, "windows");
        assert_eq!(t[1].name, "Windows Server 2022 (kvm)");
    }

    #[test]
    fn statut() {
        let v = json!({"status": {"7": {"status": 1, "used_cpu": "12.5", "used_ram": 256, "ram": "1024",
                                        "used_disk": "1.5", "disk": 20, "net_in": 1000, "net_out": 2000}}});
        let s = parse_status(&v, "7", false);
        assert_eq!(s.state, "running");
        assert_eq!(s.mem_total, 1024 * 1024 * 1024);
        assert_eq!(s.cpu_percent, 12.5);
        assert_eq!(parse_status(&json!({"status": {"7": {"status": 0}}}), "7", false).state, "stopped");
        assert_eq!(parse_status(&v, "7", true).state, "suspended");
        assert_eq!(parse_status(&json!({}), "7", false).state, "unknown");
    }

    #[test]
    fn console_vnc() {
        let v = json!({"info": {"virttoken": "abc", "password": "pw", "ip": "10.0.0.1"}});
        match parse_vnc(&v, "v.example.com", 4083, true).unwrap() {
            ConsoleInfo::Vnc { ws_url, password, .. } => {
                assert_eq!(ws_url, "wss://v.example.com:4083/novnc/?virttoken=abc");
                assert_eq!(password.as_deref(), Some("pw"));
            }
            _ => panic!("attendu Vnc"),
        }
        assert!(parse_vnc(&json!({"info": {"port": 5901, "password": "x"}}), "h", 4083, true).is_none());
    }

    #[test]
    fn recherche_vps() {
        let v = json!({"vs": {"7": {"vpsid": "7", "serid": "2", "suspended": "1"}}});
        assert_eq!(find_vps(&v, "7").unwrap()["serid"], "2");
        assert!(find_vps(&v, "8").is_none());
    }
}

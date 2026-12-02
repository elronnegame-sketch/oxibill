//! Module Proxmox VE (QEMU + LXC) via l'API REST `/api2/json` et un jeton API.
//!
//! Connexion : `servers.username` = ID du jeton (`user@realm!tokenid`), `servers.secret` = secret.
//! Les POST/PUT sont envoyés en `application/x-www-form-urlencoded` (format attendu par PVE).
//! `services.external_id` = VMID, `services.external_ref` = `"node:qemu"` ou `"node:lxc"`.
use std::collections::HashSet;
use std::net::IpAddr;
use std::time::Duration;

use anyhow::{anyhow, bail, Context};
use async_trait::async_trait;
use reqwest::Method;
use serde_json::{json, Value};

use super::{
    Backup, Capabilities, ConsoleInfo, Field, PowerAction, ProvisionCtx, ProvisionResult, Provisioner,
    RemoteTemplate, ServiceStatus,
};
use crate::models::{cfg_bool, cfg_i64, cfg_str, IpPool, Server, Service};

type Params = Vec<(String, String)>;

/// Délai max d'attente d'une tâche PVE (clone, création, arrêt, suppression...).
const TASK_TIMEOUT: Duration = Duration::from_secs(600);
/// Délai max pour une restauration de sauvegarde (attente en tâche de fond).
const RESTORE_TIMEOUT: Duration = Duration::from_secs(3600);

#[derive(Clone)]
pub struct Proxmox {
    pub server: Server,
    pub http: reqwest::Client,
}

// ---------------------------------------------------------------------------------------------
// Types et fonctions pures (testées unitairement)
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmKind {
    Qemu,
    Lxc,
}

impl VmKind {
    pub fn as_str(self) -> &'static str {
        match self {
            VmKind::Qemu => "qemu",
            VmKind::Lxc => "lxc",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "qemu" | "kvm" | "vm" => Some(VmKind::Qemu),
            "lxc" | "ct" | "container" => Some(VmKind::Lxc),
            _ => None,
        }
    }
}

/// Machine distante identifiée (node + type + vmid).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmRef {
    pub node: String,
    pub kind: VmKind,
    pub vmid: u32,
}

impl VmRef {
    /// `/nodes/{node}/{qemu|lxc}/{vmid}`
    pub fn path(&self) -> String {
        format!("/nodes/{}/{}/{}", enc(&self.node), self.kind.as_str(), self.vmid)
    }
    pub fn external_ref(&self) -> String {
        format!("{}:{}", self.node, self.kind.as_str())
    }
}

fn enc(s: &str) -> String {
    urlencoding::encode(s).into_owned()
}

/// `"node:qemu"` → (node, kind)
pub fn parse_external_ref(s: &str) -> Option<(String, VmKind)> {
    let (node, kind) = s.trim().rsplit_once(':')?;
    if node.is_empty() {
        return None;
    }
    Some((node.to_string(), VmKind::parse(kind)?))
}

/// Référence d'un template QEMU : `vmid` ou `node:vmid` → (node?, vmid)
pub fn parse_template_ref(s: &str) -> anyhow::Result<(Option<String>, u32)> {
    let s = s.trim();
    let (node, id) = match s.rsplit_once(':') {
        Some((n, id)) => (Some(n.trim().to_string()).filter(|n| !n.is_empty()), id.trim()),
        None => (None, s),
    };
    let vmid: u32 = id
        .parse()
        .map_err(|_| anyhow!("Référence de template Proxmox invalide « {s} » (attendu : « vmid » ou « node:vmid »)"))?;
    Ok((node, vmid))
}

/// Une référence de template désigne-t-elle une archive LXC (`stockage:vztmpl/...`) ?
pub fn is_lxc_template_ref(s: &str) -> bool {
    let s = s.trim();
    s.contains(":vztmpl/") || s.ends_with(".tar.gz") || s.ends_with(".tar.zst") || s.ends_with(".tar.xz")
}

/// Node extrait d'un UPID : `UPID:node:pid:pstart:starttime:type:id:user:`
pub fn upid_node(upid: &str) -> Option<&str> {
    let mut it = upid.split(':');
    if it.next()? != "UPID" {
        return None;
    }
    it.next().filter(|n| !n.is_empty())
}

/// Taille PVE (`32G`, `512M`, `1T`, `1024` = octets... ) → octets.
pub fn parse_size_bytes(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (num, mult) = match s.chars().last()? {
        'K' | 'k' => (&s[..s.len() - 1], 1u64 << 10),
        'M' | 'm' => (&s[..s.len() - 1], 1u64 << 20),
        'G' | 'g' => (&s[..s.len() - 1], 1u64 << 30),
        'T' | 't' => (&s[..s.len() - 1], 1u64 << 40),
        _ => (s, 1u64),
    };
    let n: f64 = num.trim().parse().ok()?;
    Some((n * mult as f64).round() as u64)
}

/// Valeur d'une option `k=v` dans une chaîne de config PVE (`local-lvm:vm-100-disk-0,size=32G`).
pub fn conf_opt<'a>(conf: &'a str, key: &str) -> Option<&'a str> {
    conf.split(',').find_map(|part| {
        let (k, v) = part.split_once('=')?;
        (k.trim() == key).then_some(v.trim())
    })
}

/// Taille (octets) d'un disque à partir de sa ligne de config.
pub fn disk_size_from_conf(conf: &str) -> Option<u64> {
    conf_opt(conf, "size").and_then(parse_size_bytes)
}

fn is_disk_key(k: &str) -> bool {
    ["scsi", "virtio", "sata", "ide"]
        .iter()
        .any(|p| k.strip_prefix(p).is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit())))
}

fn is_real_disk(conf: &str) -> bool {
    !conf.contains("media=cdrom") && !conf.contains("cloudinit") && conf != "none"
}

/// Disque de boot d'une VM QEMU d'après sa config (`boot: order=...`, `bootdisk`, puis scsi0/virtio0/sata0/ide0).
pub fn boot_disk(config: &Value) -> Option<String> {
    let get = |k: &str| config.get(k).and_then(|v| v.as_str());
    let ok = |k: &str| is_disk_key(k) && get(k).is_some_and(is_real_disk);
    if let Some(boot) = get("boot") {
        if let Some(order) = boot.split(',').find_map(|p| p.trim().strip_prefix("order=")) {
            for dev in order.split(';') {
                if ok(dev.trim()) {
                    return Some(dev.trim().to_string());
                }
            }
        }
    }
    if let Some(bd) = get("bootdisk") {
        if ok(bd) {
            return Some(bd.to_string());
        }
    }
    ["scsi0", "virtio0", "sata0", "ide0"].iter().find(|k| ok(k)).map(|k| k.to_string())
}

/// La config QEMU contient-elle déjà un lecteur cloud-init ?
pub fn has_cloudinit_drive(config: &Value) -> bool {
    config
        .as_object()
        .is_some_and(|m| m.iter().any(|(k, v)| is_disk_key(k) && v.as_str().is_some_and(|s| s.contains("cloudinit"))))
}

/// Premier emplacement libre pour ajouter un lecteur cloud-init.
pub fn free_cloudinit_slot(config: &Value) -> Option<&'static str> {
    ["ide2", "ide0", "ide1", "ide3", "sata5", "scsi30"].into_iter().find(|k| config.get(*k).is_none())
}

fn is_mac(s: &str) -> bool {
    let parts: Vec<&str> = s.split(':').collect();
    parts.len() == 6 && parts.iter().all(|p| p.len() == 2 && p.chars().all(|c| c.is_ascii_hexdigit()))
}

/// MAC d'une interface (`virtio=BC:24:11:..,bridge=..` en QEMU, `hwaddr=..` en LXC).
pub fn extract_mac(net: &str) -> Option<String> {
    net.split(',').find_map(|part| {
        let (_, v) = part.split_once('=')?;
        is_mac(v.trim()).then(|| v.trim().to_ascii_uppercase())
    })
}

/// Paramètres réseau calculés à partir des IP / pools / config.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NetSpec {
    /// (adresse, préfixe, passerelle)
    pub ip4: Option<(String, u8, String)>,
    pub ip6: Option<(String, u8, String)>,
    pub bridge: String,
    pub vlan: Option<i32>,
    /// Mo/s
    pub rate: Option<String>,
    pub mac: Option<String>,
    pub dns: Vec<String>,
    pub searchdomain: Option<String>,
}

impl NetSpec {
    /// `virtio=MAC,bridge=vmbr0,tag=10,rate=12.5`
    pub fn qemu_net0(&self) -> String {
        let mut s = match &self.mac {
            Some(m) => format!("virtio={m}"),
            None => "virtio".to_string(),
        };
        s.push_str(&format!(",bridge={}", self.bridge));
        if let Some(t) = self.vlan.filter(|v| *v > 0) {
            s.push_str(&format!(",tag={t}"));
        }
        if let Some(r) = &self.rate {
            s.push_str(&format!(",rate={r}"));
        }
        s
    }

    /// `ip=A/p,gw=G,ip6=B/p,gw6=H` (cloud-init) ; `ip=dhcp` si aucune IPv4.
    pub fn qemu_ipconfig0(&self) -> String {
        let mut parts = vec![];
        match &self.ip4 {
            Some((a, p, gw)) => {
                parts.push(format!("ip={a}/{p}"));
                if !gw.is_empty() {
                    parts.push(format!("gw={gw}"));
                }
            }
            None => parts.push("ip=dhcp".into()),
        }
        if let Some((a, p, gw)) = &self.ip6 {
            parts.push(format!("ip6={a}/{p}"));
            if !gw.is_empty() {
                parts.push(format!("gw6={gw}"));
            }
        }
        parts.join(",")
    }

    /// `name=eth0,bridge=..,ip=A/p,gw=G,ip6=..,gw6=..,tag=..,hwaddr=..,rate=..`
    pub fn lxc_net0(&self) -> String {
        let mut parts = vec!["name=eth0".to_string(), format!("bridge={}", self.bridge)];
        match &self.ip4 {
            Some((a, p, gw)) => {
                parts.push(format!("ip={a}/{p}"));
                if !gw.is_empty() {
                    parts.push(format!("gw={gw}"));
                }
            }
            None => parts.push("ip=dhcp".into()),
        }
        if let Some((a, p, gw)) = &self.ip6 {
            parts.push(format!("ip6={a}/{p}"));
            if !gw.is_empty() {
                parts.push(format!("gw6={gw}"));
            }
        }
        if let Some(t) = self.vlan.filter(|v| *v > 0) {
            parts.push(format!("tag={t}"));
        }
        if let Some(m) = &self.mac {
            parts.push(format!("hwaddr={m}"));
        }
        if let Some(r) = &self.rate {
            parts.push(format!("rate={r}"));
        }
        parts.join(",")
    }

    /// DNS séparés par des espaces (format PVE `nameserver`).
    pub fn nameserver(&self) -> Option<String> {
        (!self.dns.is_empty()).then(|| self.dns.join(" "))
    }
}

fn split_dns(s: &str) -> Vec<String> {
    s.split(|c: char| c == ',' || c == ';' || c.is_whitespace())
        .map(str::trim)
        .filter(|x| !x.is_empty() && x.parse::<IpAddr>().is_ok())
        .map(String::from)
        .collect()
}

/// Construit la config réseau. Priorité du bridge : pool > produit > serveur > `vmbr0`.
pub fn build_net_spec(ctx: &ProvisionCtx, spec: &Spec, server_cfg: &Value, mac_override: Option<String>) -> NetSpec {
    let parse = |a: &str| a.trim().split('/').next().unwrap_or("").parse::<IpAddr>().ok();
    let mut sorted = ctx.ips.clone();
    sorted.sort_by_key(|ip| !ip.is_primary);
    let v4 = sorted.iter().find(|ip| matches!(parse(&ip.address), Some(IpAddr::V4(_))));
    let v6 = sorted.iter().find(|ip| matches!(parse(&ip.address), Some(IpAddr::V6(_))));

    let with_pool = |ip: &crate::models::IpAddress, pool: Option<&IpPool>, fam: i32| {
        let addr = ip.address.trim().split('/').next().unwrap_or("").to_string();
        let pool = pool.filter(|p| p.id == ip.pool_id || p.family == fam);
        let prefix = pool.map(|p| p.prefix_len()).unwrap_or(if fam == 6 { 64 } else { 24 });
        let gw = pool.map(|p| p.gateway.trim().to_string()).unwrap_or_default();
        (addr, prefix, gw)
    };
    let ip4 = v4.map(|ip| with_pool(ip, ctx.pool4.as_ref(), 4));
    let ip6 = v6.map(|ip| with_pool(ip, ctx.pool6.as_ref(), 6));

    let pool_bridge = ctx
        .pool4
        .as_ref()
        .or(ctx.pool6.as_ref())
        .map(|p| p.bridge.trim().to_string())
        .filter(|b| !b.is_empty());
    let bridge = pool_bridge
        .or_else(|| spec.bridge.clone())
        .or_else(|| cfg_str(server_cfg, "bridge"))
        .unwrap_or_else(|| "vmbr0".into());
    let vlan = ctx.pool4.as_ref().and_then(|p| p.vlan).or(ctx.pool6.as_ref().and_then(|p| p.vlan));

    let mut dns = vec![];
    for p in [ctx.pool4.as_ref(), ctx.pool6.as_ref()].into_iter().flatten() {
        for d in split_dns(&p.dns) {
            if !dns.contains(&d) {
                dns.push(d);
            }
        }
    }
    let mac = mac_override.or_else(|| {
        sorted.iter().find(|ip| is_mac(ip.mac.trim())).map(|ip| ip.mac.trim().to_ascii_uppercase())
    });
    NetSpec {
        ip4,
        ip6,
        bridge,
        vlan,
        rate: spec.net_rate.clone(),
        mac,
        dns,
        searchdomain: cfg_str(&ctx.config, "searchdomain").or_else(|| cfg_str(server_cfg, "searchdomain")),
    }
}

/// Clés SSH pour le paramètre QEMU `sshkeys` : PVE exige une valeur url-encodée (encodée une
/// seconde fois par le corps form-urlencoded), `%20` pour les espaces (pas de `+`).
pub fn encode_sshkeys(keys: &[String]) -> String {
    let joined = keys.iter().map(|k| k.trim()).filter(|k| !k.is_empty()).collect::<Vec<_>>().join("\n");
    urlencoding::encode(&joined).into_owned()
}

/// Nom DNS valide pour une VM QEMU (`name`) / un conteneur (`hostname`).
pub fn sanitize_hostname(h: &str, vmid: u32) -> String {
    let s: String = h
        .trim()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '.' { c } else { '-' })
        .collect();
    let s = s.trim_matches(|c| c == '-' || c == '.').to_string();
    if s.is_empty() {
        format!("vm{vmid}")
    } else {
        s.chars().take(63).collect::<String>().trim_end_matches(['-', '.']).to_string()
    }
}

/// Plus petit VMID libre ≥ `start` (PVE impose ≥ 100).
pub fn pick_vmid(used: &HashSet<u32>, start: u32) -> u32 {
    let mut id = start.max(100);
    while used.contains(&id) {
        id += 1;
    }
    id
}

/// Node en ligne ayant le plus de RAM libre (réponse de `GET /nodes`).
pub fn pick_node(nodes: &Value) -> Option<String> {
    nodes
        .as_array()?
        .iter()
        .filter(|n| n.get("status").and_then(|s| s.as_str()) == Some("online"))
        .max_by_key(|n| {
            let max = n.get("maxmem").and_then(|v| v.as_u64()).unwrap_or(0);
            let used = n.get("mem").and_then(|v| v.as_u64()).unwrap_or(0);
            max.saturating_sub(used)
        })
        .and_then(|n| n.get("node").and_then(|s| s.as_str()).map(String::from))
}

/// URL WebSocket VNC (relayée par Oxibill).
pub fn vnc_ws_url(base: &str, vm: &VmRef, port: &str, ticket: &str) -> String {
    let ws_base = if let Some(r) = base.strip_prefix("https://") {
        format!("wss://{r}")
    } else if let Some(r) = base.strip_prefix("http://") {
        format!("ws://{r}")
    } else {
        format!("wss://{base}")
    };
    format!(
        "{ws_base}/api2/json{}/vncwebsocket?port={}&vncticket={}",
        vm.path(),
        enc(port),
        enc(ticket)
    )
}

/// Famille d'OS devinée d'après le nom d'un template.
pub fn guess_family(name: &str) -> &'static str {
    let n = name.to_ascii_lowercase();
    if n.contains("win") || n.contains("w2k") {
        "windows"
    } else {
        "linux"
    }
}

/// Nom lisible d'un volid `local:vztmpl/debian-12-standard_12.7-1_amd64.tar.zst`.
pub fn volid_filename(volid: &str) -> &str {
    let after = volid.split_once(':').map(|(_, r)| r).unwrap_or(volid);
    after.rsplit('/').next().unwrap_or(after)
}

/// Le volid est-il une sauvegarde vzdump de ce VMID ?
pub fn backup_belongs_to(volid: &str, vmid: u32) -> bool {
    let f = volid_filename(volid);
    f.starts_with(&format!("vzdump-qemu-{vmid}-")) || f.starts_with(&format!("vzdump-lxc-{vmid}-"))
}

/// Liste de sauvegardes depuis une réponse `storage/{s}/content?content=backup`.
pub fn parse_backups(content: &Value, vmid: u32) -> Vec<Backup> {
    let mut out = vec![];
    for it in content.as_array().into_iter().flatten() {
        let Some(volid) = it.get("volid").and_then(|v| v.as_str()) else { continue };
        let item_vmid = it.get("vmid").and_then(json_u64).map(|v| v as u32);
        if item_vmid.map(|v| v != vmid).unwrap_or(!backup_belongs_to(volid, vmid)) {
            continue;
        }
        let ctime = it.get("ctime").and_then(json_u64).unwrap_or(0) as i64;
        let notes = it.get("notes").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty());
        out.push(Backup {
            id: volid.to_string(),
            name: notes.map(|n| n.lines().next().unwrap_or(n).to_string()).unwrap_or_else(|| volid_filename(volid).to_string()),
            size: it.get("size").and_then(json_u64).unwrap_or(0),
            created_at: chrono::DateTime::from_timestamp(ctime, 0).map(|d| d.to_rfc3339()).unwrap_or_default(),
            completed: true,
        });
    }
    out.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    out
}

/// Espace disque utilisé d'après `agent/get-fsinfo` (somme des systèmes de fichiers réels).
pub fn fsinfo_used(data: &Value) -> u64 {
    let list = data.get("result").unwrap_or(data);
    let mut seen = HashSet::new();
    let mut total = 0u64;
    for fs in list.as_array().into_iter().flatten() {
        let ty = fs.get("type").and_then(|v| v.as_str()).unwrap_or("").to_ascii_lowercase();
        if ["tmpfs", "devtmpfs", "squashfs", "overlay", "iso9660", "udf", "proc", "sysfs"].contains(&ty.as_str()) {
            continue;
        }
        let name = fs.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if !name.is_empty() && !seen.insert(name) {
            continue;
        }
        total += fs.get("used-bytes").and_then(json_u64).unwrap_or(0);
    }
    total
}

/// Nombre JSON (PVE renvoie parfois des nombres sous forme de chaînes).
fn json_u64(v: &Value) -> Option<u64> {
    match v {
        Value::Number(n) => n.as_u64().or_else(|| n.as_f64().map(|f| f.max(0.0) as u64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn json_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn json_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Message d'erreur lisible à partir d'une réponse HTTP d'erreur de PVE
/// (corps `{"data":null,"message":"...","errors":{"param":"..."}}`).
pub fn pve_error_message(status: u16, body: &str) -> String {
    let mut msg = String::new();
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        if let Some(m) = v.get("message").and_then(|m| m.as_str()) {
            msg.push_str(m.trim());
        }
        if let Some(errs) = v.get("errors").and_then(|e| e.as_object()) {
            let detail: Vec<String> = errs
                .iter()
                .map(|(k, v)| format!("{k} : {}", v.as_str().map(|s| s.trim().to_string()).unwrap_or_else(|| v.to_string())))
                .collect();
            if !detail.is_empty() {
                if !msg.is_empty() {
                    msg.push_str(" — ");
                }
                msg.push_str(&detail.join(" ; "));
            }
        }
    } else if !body.trim().is_empty() {
        msg = body.trim().chars().take(300).collect();
    }
    let hint = match status {
        401 => " (authentification refusée : vérifiez l'ID du jeton API « user@realm!tokenid » et son secret)",
        403 => " (permission refusée : vérifiez les droits du jeton API / de l'utilisateur, et l'option « Privilege Separation »)",
        595 | 596 => " (node injoignable depuis le cluster)",
        _ => "",
    };
    if msg.is_empty() {
        format!("HTTP {status}{hint}")
    } else {
        format!("HTTP {status} : {msg}{hint}")
    }
}

/// Ressources demandées (config produit + options client, avec repli sur la config serveur).
#[derive(Debug, Clone, PartialEq)]
pub struct Spec {
    pub kind: VmKind,
    pub cores: u32,
    pub sockets: u32,
    pub memory: u64,
    pub swap: u64,
    pub disk_gb: u64,
    pub cpu: Option<String>,
    pub node: Option<String>,
    pub storage: Option<String>,
    pub bridge: Option<String>,
    pub net_rate: Option<String>,
    pub unprivileged: bool,
    pub nesting: bool,
    pub cloudinit: bool,
    pub os_type: Option<String>,
    pub onboot: bool,
    pub agent: bool,
}

/// Booléen avec valeur par défaut si la clé est absente ou vide.
fn bool_or(v: &Value, key: &str, default: bool) -> bool {
    match v.get(key) {
        None | Some(Value::Null) => default,
        Some(Value::String(s)) if s.trim().is_empty() => default,
        _ => cfg_bool(v, key),
    }
}

fn str_opt(v: &Value, key: &str) -> Option<String> {
    cfg_str(v, key).map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

impl Spec {
    pub fn from_config(cfg: &Value, server_cfg: &Value) -> Spec {
        let num = |k: &str, d: i64| cfg_i64(cfg, k).filter(|n| *n > 0).unwrap_or(d) as u64;
        let kind = str_opt(cfg, "type")
            .and_then(|t| VmKind::parse(&t))
            .or_else(|| str_opt(server_cfg, "default_type").and_then(|t| VmKind::parse(&t)))
            .unwrap_or(VmKind::Qemu);
        let net_rate = str_opt(cfg, "net_rate").and_then(|r| {
            let r = r.replace(',', ".");
            r.parse::<f64>().ok().filter(|f| *f > 0.0).map(|_| r)
        });
        Spec {
            kind,
            cores: num("cores", 1) as u32,
            sockets: num("sockets", 1) as u32,
            memory: num("memory", 1024),
            swap: cfg_i64(cfg, "swap").filter(|n| *n >= 0).unwrap_or(512) as u64,
            disk_gb: num("disk", 10),
            cpu: str_opt(cfg, "cpu"),
            node: str_opt(cfg, "node").or_else(|| str_opt(server_cfg, "node")),
            storage: str_opt(cfg, "storage").or_else(|| str_opt(server_cfg, "storage")),
            bridge: str_opt(cfg, "bridge"),
            net_rate,
            unprivileged: bool_or(cfg, "unprivileged", true),
            nesting: bool_or(cfg, "nesting", false),
            cloudinit: bool_or(cfg, "cloudinit", true),
            os_type: str_opt(cfg, "os_type"),
            onboot: bool_or(cfg, "onboot", true),
            agent: bool_or(cfg, "qemu_agent", true),
        }
    }
}

fn push(p: &mut Params, k: &str, v: impl ToString) {
    p.push((k.to_string(), v.to_string()));
}

fn b01(b: bool) -> &'static str {
    if b {
        "1"
    } else {
        "0"
    }
}

/// Paramètres de config QEMU appliqués après le clone (ressources, réseau, cloud-init).
pub fn qemu_config_params(
    spec: &Spec,
    net: &NetSpec,
    ciuser: &str,
    password: &str,
    ssh_keys: &[String],
    current: &Value,
    hostname: &str,
) -> Params {
    let mut p = Params::new();
    push(&mut p, "name", hostname);
    push(&mut p, "cores", spec.cores);
    push(&mut p, "sockets", spec.sockets);
    push(&mut p, "memory", spec.memory);
    if let Some(cpu) = &spec.cpu {
        push(&mut p, "cpu", cpu);
    }
    push(&mut p, "onboot", b01(spec.onboot));
    push(&mut p, "agent", if spec.agent { "enabled=1" } else { "enabled=0" });
    if let Some(os) = &spec.os_type {
        push(&mut p, "ostype", os);
    }
    push(&mut p, "net0", net.qemu_net0());
    if spec.cloudinit {
        if !has_cloudinit_drive(current) {
            if let (Some(slot), Some(storage)) = (free_cloudinit_slot(current), spec.storage.as_ref()) {
                push(&mut p, slot, format!("{storage}:cloudinit"));
            }
        }
        push(&mut p, "ciuser", ciuser);
        if !password.is_empty() {
            push(&mut p, "cipassword", password);
        }
        if ssh_keys.iter().any(|k| !k.trim().is_empty()) {
            push(&mut p, "sshkeys", encode_sshkeys(ssh_keys));
        }
        push(&mut p, "ipconfig0", net.qemu_ipconfig0());
        if let Some(ns) = net.nameserver() {
            push(&mut p, "nameserver", ns);
        }
        if let Some(sd) = &net.searchdomain {
            push(&mut p, "searchdomain", sd);
        }
    }
    p
}

/// Paramètres de `POST /nodes/{node}/lxc`.
#[allow(clippy::too_many_arguments)]
pub fn lxc_create_params(
    spec: &Spec,
    net: &NetSpec,
    vmid: u32,
    ostemplate: &str,
    hostname: &str,
    password: &str,
    ssh_keys: &[String],
    storage: &str,
) -> Params {
    let mut p = Params::new();
    push(&mut p, "vmid", vmid);
    push(&mut p, "ostemplate", ostemplate);
    push(&mut p, "hostname", hostname);
    if !password.is_empty() {
        push(&mut p, "password", password);
    }
    let keys = ssh_keys.iter().map(|k| k.trim()).filter(|k| !k.is_empty()).collect::<Vec<_>>();
    if !keys.is_empty() {
        push(&mut p, "ssh-public-keys", keys.join("\n"));
    }
    push(&mut p, "cores", spec.cores);
    push(&mut p, "memory", spec.memory);
    push(&mut p, "swap", spec.swap);
    push(&mut p, "rootfs", format!("{storage}:{}", spec.disk_gb));
    push(&mut p, "net0", net.lxc_net0());
    if let Some(ns) = net.nameserver() {
        push(&mut p, "nameserver", ns);
    }
    if let Some(sd) = &net.searchdomain {
        push(&mut p, "searchdomain", sd);
    }
    push(&mut p, "unprivileged", b01(spec.unprivileged));
    if spec.nesting {
        push(&mut p, "features", "nesting=1");
    }
    if let Some(os) = &spec.os_type {
        push(&mut p, "ostype", os);
    }
    push(&mut p, "onboot", b01(spec.onboot));
    push(&mut p, "start", "1");
    p
}

// ---------------------------------------------------------------------------------------------
// Client HTTP
// ---------------------------------------------------------------------------------------------

impl Proxmox {
    pub fn new(server: Server) -> Self {
        let http = super::http_client(server.verify_tls);
        Self { server, http }
    }

    /// `https://host:port` (8006 si aucun port n'est défini).
    fn base(&self) -> String {
        let h = self.server.hostname.trim().trim_end_matches('/');
        let port = if self.server.port <= 0 { 8006 } else { self.server.port };
        let (scheme, host) = if let Some(r) = h.strip_prefix("https://") {
            ("https", r)
        } else if let Some(r) = h.strip_prefix("http://") {
            ("http", r)
        } else {
            ("https", h)
        };
        // l'hôte contient déjà un port explicite ?
        let has_port = host.rsplit_once(':').is_some_and(|(_, p)| p.chars().all(|c| c.is_ascii_digit())) && !host.ends_with(']');
        if has_port {
            format!("{scheme}://{host}")
        } else {
            format!("{scheme}://{host}:{port}")
        }
    }

    fn auth_header(&self) -> String {
        format!("PVEAPIToken={}={}", self.server.username.trim(), self.server.secret.trim())
    }

    async fn call(&self, method: Method, path: &str, params: &[(String, String)]) -> anyhow::Result<Value> {
        if self.server.hostname.trim().is_empty() {
            bail!("Proxmox : nom d'hôte du serveur non configuré");
        }
        let url = format!("{}/api2/json{}", self.base(), path);
        let mut rb = self.http.request(method.clone(), &url).header("Authorization", self.auth_header());
        if method == Method::GET || method == Method::DELETE {
            if !params.is_empty() {
                rb = rb.query(params);
            }
        } else {
            let body = serde_urlencoded::to_string(params).context("encodage des paramètres Proxmox")?;
            rb = rb.header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded").body(body);
        }
        let resp = rb
            .send()
            .await
            .map_err(|e| anyhow!("Proxmox injoignable ({}) : {e}", self.base()))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("Proxmox : {method} {path} a échoué — {}", pve_error_message(status.as_u16(), &text));
        }
        let v: Value = serde_json::from_str(&text)
            .map_err(|e| anyhow!("Proxmox : réponse invalide pour {method} {path} ({e}) : {}", text.chars().take(200).collect::<String>()))?;
        Ok(v.get("data").cloned().unwrap_or(Value::Null))
    }

    async fn get(&self, path: &str) -> anyhow::Result<Value> {
        self.call(Method::GET, path, &[]).await
    }
    async fn get_q(&self, path: &str, q: &[(String, String)]) -> anyhow::Result<Value> {
        self.call(Method::GET, path, q).await
    }
    async fn post(&self, path: &str, p: &[(String, String)]) -> anyhow::Result<Value> {
        self.call(Method::POST, path, p).await
    }
    async fn put(&self, path: &str, p: &[(String, String)]) -> anyhow::Result<Value> {
        self.call(Method::PUT, path, p).await
    }
    async fn delete(&self, path: &str, q: &[(String, String)]) -> anyhow::Result<Value> {
        self.call(Method::DELETE, path, q).await
    }

    /// Attend la fin d'une tâche PVE (UPID) ; échoue si `exitstatus != "OK"` (avec la fin du journal).
    async fn wait_task(&self, fallback_node: &str, upid: &str, timeout: Duration) -> anyhow::Result<()> {
        let node = upid_node(upid).unwrap_or(fallback_node).to_string();
        let path = format!("/nodes/{}/tasks/{}/status", enc(&node), enc(upid));
        let deadline = tokio::time::Instant::now() + timeout;
        let mut errors = 0;
        loop {
            match self.get(&path).await {
                Ok(st) => {
                    errors = 0;
                    if st.get("status").and_then(|s| s.as_str()) == Some("stopped") {
                        let exit = st.get("exitstatus").and_then(|s| s.as_str()).unwrap_or("").to_string();
                        // "OK", ou "WARNINGS: n" (tâche réussie avec avertissements)
                        if exit == "OK" || exit.starts_with("WARNINGS") {
                            return Ok(());
                        }
                        let log = self.task_log_tail(&node, upid).await;
                        bail!(
                            "tâche Proxmox échouée ({}) : {exit}{}",
                            st.get("type").and_then(|s| s.as_str()).unwrap_or("?"),
                            if log.is_empty() { String::new() } else { format!(" — journal : {log}") }
                        );
                    }
                }
                Err(e) => {
                    errors += 1;
                    if errors >= 5 {
                        return Err(e.context("suivi de la tâche Proxmox impossible"));
                    }
                }
            }
            if tokio::time::Instant::now() >= deadline {
                bail!("délai dépassé ({} min) en attendant la tâche Proxmox {upid}", timeout.as_secs() / 60);
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    async fn task_log_tail(&self, node: &str, upid: &str) -> String {
        let path = format!("/nodes/{}/tasks/{}/log", enc(node), enc(upid));
        let q = vec![("start".to_string(), "0".to_string()), ("limit".to_string(), "500".to_string())];
        let Ok(lines) = self.get_q(&path, &q).await else { return String::new() };
        let all: Vec<String> = lines
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|l| l.get("t").and_then(|t| t.as_str()).map(String::from))
            .filter(|t| !t.trim().is_empty() && t.trim() != "TASK OK")
            .collect();
        all[all.len().saturating_sub(4)..].join(" | ")
    }

    /// Exécute un appel qui renvoie (éventuellement) un UPID et attend la tâche.
    async fn run_task(&self, node: &str, res: Value, timeout: Duration) -> anyhow::Result<()> {
        if let Some(upid) = res.as_str().filter(|s| s.starts_with("UPID:")) {
            self.wait_task(node, upid, timeout).await?;
        }
        Ok(())
    }

    fn server_cfg(&self) -> &Value {
        &self.server.config
    }

    /// Machine associée au service (via external_ref, sinon recherche dans `/cluster/resources`).
    async fn vm_ref(&self, svc: &Service) -> anyhow::Result<VmRef> {
        let vmid: u32 = svc
            .external_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("Service sans VMID Proxmox (external_id vide) : il n'a pas encore été créé"))?
            .parse()
            .map_err(|_| anyhow!("VMID Proxmox invalide : {:?}", svc.external_id))?;
        if let Some((node, kind)) = svc.external_ref.as_deref().and_then(parse_external_ref) {
            return Ok(VmRef { node, kind, vmid });
        }
        self.locate(vmid).await?.ok_or_else(|| anyhow!("VM/conteneur {vmid} introuvable sur le cluster Proxmox"))
    }

    async fn locate(&self, vmid: u32) -> anyhow::Result<Option<VmRef>> {
        let res = self.get_q("/cluster/resources", &[("type".into(), "vm".into())]).await?;
        Ok(res.as_array().into_iter().flatten().find_map(|r| {
            (r.get("vmid").and_then(json_u64) == Some(vmid as u64)).then(|| VmRef {
                node: r.get("node").and_then(|n| n.as_str()).unwrap_or("").to_string(),
                kind: r.get("type").and_then(|t| t.as_str()).and_then(VmKind::parse).unwrap_or(VmKind::Qemu),
                vmid,
            })
        }))
    }

    async fn vm_status(&self, vm: &VmRef) -> anyhow::Result<Value> {
        self.get(&format!("{}/status/current", vm.path())).await
    }

    async fn vm_config(&self, vm: &VmRef) -> anyhow::Result<Value> {
        self.get(&format!("{}/config", vm.path())).await
    }

    /// Envoie une action d'alimentation et attend la tâche.
    async fn power_task(&self, vm: &VmRef, action: &str) -> anyhow::Result<()> {
        let res = self
            .post(&format!("{}/status/{action}", vm.path()), &[])
            .await
            .with_context(|| format!("action « {action} » sur {} {}", vm.kind.as_str(), vm.vmid))?;
        self.run_task(&vm.node, res, TASK_TIMEOUT).await
    }

    /// Arrêt forcé si la machine tourne (attend la fin).
    async fn stop_if_running(&self, vm: &VmRef) -> anyhow::Result<()> {
        let st = self.vm_status(vm).await?;
        if st.get("status").and_then(|s| s.as_str()) != Some("stopped") {
            self.power_task(vm, "stop").await?;
        }
        Ok(())
    }

    /// Supprime la machine (arrêt préalable). Ok si elle n'existe déjà plus.
    async fn destroy(&self, vm: &VmRef) -> anyhow::Result<()> {
        match self.vm_status(vm).await {
            Err(e) if is_not_found(&e) => return Ok(()),
            Err(e) => return Err(e),
            Ok(st) => {
                if st.get("status").and_then(|s| s.as_str()) != Some("stopped") {
                    self.power_task(vm, "stop").await?;
                }
            }
        }
        let q = vec![
            ("purge".to_string(), "1".to_string()),
            ("destroy-unreferenced-disks".to_string(), "1".to_string()),
        ];
        let res = self.delete(&vm.path(), &q).await.with_context(|| format!("suppression de {} {}", vm.kind.as_str(), vm.vmid))?;
        self.run_task(&vm.node, res, TASK_TIMEOUT).await
    }

    /// VMID libre (respecte `vmid_start` de la config serveur).
    async fn alloc_vmid(&self) -> anyhow::Result<u32> {
        let start = cfg_i64(self.server_cfg(), "vmid_start").filter(|n| *n >= 100).map(|n| n as u32);
        let Some(start) = start else {
            let id = self.get("/cluster/nextid").await.context("obtention d'un VMID libre")?;
            return json_u64(&id).map(|v| v as u32).ok_or_else(|| anyhow!("Proxmox : réponse /cluster/nextid invalide : {id}"));
        };
        let res = self.get_q("/cluster/resources", &[("type".into(), "vm".into())]).await?;
        let mut used: HashSet<u32> =
            res.as_array().into_iter().flatten().filter_map(|r| r.get("vmid").and_then(json_u64)).map(|v| v as u32).collect();
        for _ in 0..50 {
            let cand = pick_vmid(&used, start);
            // nextid?vmid=X échoue si X est déjà pris (y compris par une machine hors /cluster/resources)
            match self.get_q("/cluster/nextid", &[("vmid".into(), cand.to_string())]).await {
                Ok(_) => return Ok(cand),
                Err(_) => {
                    used.insert(cand);
                }
            }
        }
        bail!("Aucun VMID libre trouvé à partir de {start}")
    }

    async fn choose_node(&self, spec: &Spec) -> anyhow::Result<String> {
        if let Some(n) = &spec.node {
            return Ok(n.clone());
        }
        let nodes = self.get("/nodes").await?;
        pick_node(&nodes).ok_or_else(|| anyhow!("Aucun node Proxmox en ligne"))
    }

    // -----------------------------------------------------------------------------------------
    // Création (partagée par create et reinstall)
    // -----------------------------------------------------------------------------------------

    fn resolve_kind(&self, ctx: &ProvisionCtx, spec: &Spec) -> VmKind {
        match ctx.template.as_ref().map(|t| t.external_ref.trim()) {
            Some(r) if is_lxc_template_ref(r) => VmKind::Lxc,
            Some(r) if parse_template_ref(r).is_ok() => VmKind::Qemu,
            _ => ctx
                .template
                .as_ref()
                .and_then(|t| t.config.get("type").and_then(|v| v.as_str()).and_then(VmKind::parse))
                .unwrap_or(spec.kind),
        }
    }

    /// Crée la machine. `fixed` = (node, vmid) imposés (réinstallation), `mac` = MAC à conserver.
    async fn create_inner(
        &self,
        ctx: &ProvisionCtx,
        fixed: Option<(String, u32)>,
        mac: Option<String>,
    ) -> anyhow::Result<ProvisionResult> {
        let mut spec = Spec::from_config(&ctx.config, self.server_cfg());
        spec.kind = self.resolve_kind(ctx, &spec);
        let template = ctx
            .template
            .as_ref()
            .ok_or_else(|| anyhow!("Aucun template d'OS sélectionné pour ce service"))?;
        let (node, vmid) = match fixed {
            Some(f) => f,
            None => (self.choose_node(&spec).await?, self.alloc_vmid().await?),
        };
        let net = build_net_spec(ctx, &spec, self.server_cfg(), mac);
        let hostname = sanitize_hostname(&ctx.hostname, vmid);
        let vm = VmRef { node: node.clone(), kind: spec.kind, vmid };

        // `created` passe à vrai dès que Proxmox a accepté la création du VMID : avant, le VMID peut
        // appartenir à une autre machine (course entre deux provisionings) et ne doit JAMAIS être supprimé.
        let mut created = false;
        let result = match spec.kind {
            VmKind::Qemu => {
                self.create_qemu(ctx, &spec, &net, &vm, &template.external_ref, &template.family, &hostname, &mut created).await
            }
            VmKind::Lxc => self.create_lxc(ctx, &spec, &net, &vm, &template.external_ref, &hostname, &mut created).await,
        };
        if let Err(e) = result {
            // nettoyage best-effort pour ne pas laisser une machine à moitié configurée
            if created {
                if let Err(ce) = self.destroy(&vm).await {
                    tracing::warn!("proxmox: nettoyage de {} {} impossible : {ce:#}", vm.kind.as_str(), vm.vmid);
                }
            }
            return Err(e.context(format!("création de {} {} sur le node {}", vm.kind.as_str(), vmid, node)));
        }

        let ip = net
            .ip4
            .as_ref()
            .map(|i| i.0.clone())
            .or_else(|| net.ip6.as_ref().map(|i| i.0.clone()))
            .unwrap_or_default();
        let username = if spec.kind == VmKind::Qemu && template.family == "windows" { "Administrator" } else { "root" };
        Ok(ProvisionResult {
            external_id: vmid.to_string(),
            external_ref: Some(vm.external_ref()),
            credentials: json!({ "username": username, "ip": ip, "type": spec.kind.as_str() }),
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn create_qemu(
        &self,
        ctx: &ProvisionCtx,
        spec: &Spec,
        net: &NetSpec,
        vm: &VmRef,
        template_ref: &str,
        family: &str,
        hostname: &str,
        created: &mut bool,
    ) -> anyhow::Result<()> {
        let (tnode, tvmid) = parse_template_ref(template_ref)?;
        let tnode = match tnode {
            Some(n) => n,
            None => self
                .locate(tvmid)
                .await?
                .map(|r| r.node)
                .ok_or_else(|| anyhow!("Template QEMU {tvmid} introuvable sur le cluster"))?,
        };

        // 1. clone complet
        let mut p = Params::new();
        push(&mut p, "newid", vm.vmid);
        push(&mut p, "name", hostname);
        push(&mut p, "full", "1");
        if tnode != vm.node {
            push(&mut p, "target", &vm.node);
        }
        if let Some(s) = &spec.storage {
            push(&mut p, "storage", s);
        }
        let upid = self
            .post(&format!("/nodes/{}/qemu/{tvmid}/clone", enc(&tnode)), &p)
            .await
            .with_context(|| format!("clonage du template {tvmid} (node {tnode})"))?;
        *created = true;
        self.run_task(&tnode, upid, TASK_TIMEOUT).await.context("clonage du template")?;

        // 2. configuration
        let current = self.vm_config(vm).await?;
        let ciuser = if family == "windows" { "Administrator" } else { "root" };
        let p = qemu_config_params(spec, net, ciuser, &ctx.password, &ctx.ssh_keys, &current, hostname);
        let res = self.post(&format!("{}/config", vm.path()), &p).await.context("configuration de la VM")?;
        self.run_task(&vm.node, res, TASK_TIMEOUT).await.context("configuration de la VM")?;

        // 3. agrandissement du disque de boot
        self.grow_disk(vm, spec.disk_gb).await?;

        // 4. démarrage
        self.power_task(vm, "start").await.context("démarrage de la VM")
    }

    async fn create_lxc(
        &self,
        ctx: &ProvisionCtx,
        spec: &Spec,
        net: &NetSpec,
        vm: &VmRef,
        ostemplate: &str,
        hostname: &str,
        created: &mut bool,
    ) -> anyhow::Result<()> {
        let storage = spec
            .storage
            .clone()
            .ok_or_else(|| anyhow!("Stockage disque non défini (produit ou serveur) : requis pour créer un conteneur LXC"))?;
        let p = lxc_create_params(spec, net, vm.vmid, ostemplate.trim(), hostname, &ctx.password, &ctx.ssh_keys, &storage);
        let res = self.post(&format!("/nodes/{}/lxc", enc(&vm.node)), &p).await.context("création du conteneur")?;
        *created = true;
        self.run_task(&vm.node, res, TASK_TIMEOUT).await.context("création du conteneur")
    }

    /// Agrandit le disque principal à `gb` Go (jamais de réduction).
    async fn grow_disk(&self, vm: &VmRef, gb: u64) -> anyhow::Result<()> {
        let config = self.vm_config(vm).await?;
        let disk = match vm.kind {
            VmKind::Lxc => "rootfs".to_string(),
            VmKind::Qemu => boot_disk(&config).ok_or_else(|| anyhow!("disque de boot introuvable dans la config de la VM {}", vm.vmid))?,
        };
        let current = config.get(&disk).and_then(|v| v.as_str()).and_then(disk_size_from_conf).unwrap_or(0);
        let wanted = gb << 30;
        if wanted <= current {
            return Ok(());
        }
        let mut p = Params::new();
        push(&mut p, "disk", &disk);
        push(&mut p, "size", format!("{gb}G"));
        let res = self
            .put(&format!("{}/resize", vm.path()), &p)
            .await
            .with_context(|| format!("redimensionnement du disque {disk} à {gb} Go"))?;
        self.run_task(&vm.node, res, TASK_TIMEOUT).await
    }

    async fn backup_storage(&self, node: &str) -> anyhow::Result<String> {
        if let Some(s) = str_opt(self.server_cfg(), "backup_storage") {
            return Ok(s);
        }
        let list = self.backup_storages(node).await?;
        if let Some(def) = str_opt(self.server_cfg(), "storage").filter(|d| list.contains(d)) {
            return Ok(def);
        }
        list.into_iter()
            .next()
            .ok_or_else(|| anyhow!("Aucun stockage acceptant les sauvegardes sur le node {node} (définissez « backup_storage »)"))
    }

    async fn backup_storages(&self, node: &str) -> anyhow::Result<Vec<String>> {
        let q = vec![("content".to_string(), "backup".to_string()), ("enabled".to_string(), "1".to_string())];
        let res = self.get_q(&format!("/nodes/{}/storage", enc(node)), &q).await?;
        Ok(res
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s.get("storage").and_then(|v| v.as_str()).map(String::from))
            .collect())
    }
}

fn is_not_found(e: &anyhow::Error) -> bool {
    let s = format!("{e:#}").to_ascii_lowercase();
    s.contains("does not exist") || s.contains("not exist") || s.contains("no such vm") || s.contains("http 404")
}

// ---------------------------------------------------------------------------------------------
// Implémentation du trait
// ---------------------------------------------------------------------------------------------

#[async_trait]
impl Provisioner for Proxmox {
    fn kind(&self) -> &'static str {
        "proxmox"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            power: true,
            console: "vnc",
            reinstall: true,
            templates: true,
            stats: true,
            backups: true,
            reset_password: true,
            hostname: true,
            uses_ip_pool: true,
            ..Default::default()
        }
    }

    fn server_fields(&self) -> Vec<Field> {
        vec![
            Field::new("node", "Node par défaut", "text").help("Vide = node en ligne avec le plus de RAM libre"),
            Field::new("storage", "Stockage disque par défaut", "text").default("local-lvm").help("Ex : local-lvm, ceph-pool"),
            Field::new("template_storage", "Stockage des templates LXC", "text")
                .default("local")
                .help("Stockage contenant les archives vztmpl (vide = tous)"),
            Field::new("backup_storage", "Stockage des sauvegardes", "text").help("Vide = premier stockage acceptant les sauvegardes"),
            Field::new("bridge", "Bridge par défaut", "text").default("vmbr0"),
            Field::new("vmid_start", "Début de la plage de VMID", "number").help("Vide = prochain VMID libre du cluster"),
            Field::new("default_type", "Type par défaut", "select")
                .default("qemu")
                .choices(vec![("qemu", "VM QEMU/KVM"), ("lxc", "Conteneur LXC")]),
            Field::new("searchdomain", "Domaine de recherche DNS", "text").help("Optionnel (cloud-init / LXC)"),
        ]
    }

    fn product_fields(&self) -> Vec<Field> {
        vec![
            Field::new("type", "Type", "select").default("qemu").choices(vec![("qemu", "VM QEMU/KVM"), ("lxc", "Conteneur LXC")]),
            Field::new("cores", "Cœurs (vCPU)", "number").default("1").required(),
            Field::new("sockets", "Sockets", "number").default("1").help("QEMU uniquement"),
            Field::new("memory", "Mémoire (Mo)", "number").default("1024").required(),
            Field::new("swap", "Swap (Mo)", "number").default("512").help("LXC uniquement"),
            Field::new("disk", "Disque (Go)", "number").default("20").required(),
            Field::new("cpu", "Type de CPU", "text").default("host").help("QEMU : host, x86-64-v2-AES, kvm64…"),
            Field::new("node", "Node", "text").help("Vide = node par défaut du serveur, sinon automatique"),
            Field::new("storage", "Stockage", "text").help("Vide = stockage par défaut du serveur"),
            Field::new("bridge", "Bridge", "text").help("Vide = bridge du pool d'IP / du serveur"),
            Field::new("net_rate", "Limite réseau (Mo/s)", "number").help("Vide = illimité"),
            Field::new("bandwidth_note", "Bande passante (information)", "text").help("Texte affiché, ex : 1 Gbit/s illimité"),
            Field::new("unprivileged", "Conteneur non privilégié", "checkbox").default("1").help("LXC uniquement"),
            Field::new("nesting", "Nesting (Docker dans LXC)", "checkbox").help("LXC uniquement"),
            Field::new("cloudinit", "Cloud-init", "checkbox").default("1").help("QEMU : mot de passe, clés SSH et IP via cloud-init"),
            Field::new("os_type", "Type d'OS", "text").help("QEMU : l26, win11… ; LXC : debian, ubuntu… (vide = auto)"),
            Field::new("onboot", "Démarrage automatique avec l'hôte", "checkbox").default("1"),
            Field::new("qemu_agent", "QEMU Guest Agent", "checkbox").default("1").help("QEMU uniquement"),
        ]
    }

    async fn test_connection(&self) -> anyhow::Result<String> {
        let v = self.get("/version").await?;
        let version = v.get("version").and_then(json_string).unwrap_or_else(|| "?".into());
        let nodes = self.get("/nodes").await?;
        let list = nodes.as_array().cloned().unwrap_or_default();
        let online = list.iter().filter(|n| n.get("status").and_then(|s| s.as_str()) == Some("online")).count();
        Ok(format!("Proxmox VE {version}, {} node(s) ({online} en ligne)", list.len()))
    }

    async fn create(&self, ctx: &ProvisionCtx) -> anyhow::Result<ProvisionResult> {
        self.create_inner(ctx, None, None).await
    }

    async fn suspend(&self, svc: &Service) -> anyhow::Result<()> {
        let vm = self.vm_ref(svc).await?;
        self.stop_if_running(&vm).await.context("suspension")
    }

    async fn unsuspend(&self, svc: &Service) -> anyhow::Result<()> {
        let vm = self.vm_ref(svc).await?;
        let st = self.vm_status(&vm).await?;
        if st.get("status").and_then(|s| s.as_str()) == Some("running") {
            return Ok(());
        }
        self.power_task(&vm, "start").await.context("réactivation")
    }

    async fn terminate(&self, svc: &Service) -> anyhow::Result<()> {
        if svc.external_id.as_deref().map(str::trim).unwrap_or("").is_empty() {
            return Ok(()); // jamais créé
        }
        let vm = match self.vm_ref(svc).await {
            Ok(vm) => vm,
            Err(e) if format!("{e:#}").contains("introuvable") => return Ok(()),
            Err(e) => return Err(e),
        };
        self.destroy(&vm).await
    }

    async fn change_package(&self, ctx: &ProvisionCtx) -> anyhow::Result<()> {
        let vm = self.vm_ref(&ctx.service).await?;
        let spec = Spec::from_config(&ctx.config, self.server_cfg());
        let mut p = Params::new();
        push(&mut p, "cores", spec.cores);
        push(&mut p, "memory", spec.memory);
        match vm.kind {
            VmKind::Qemu => {
                push(&mut p, "sockets", spec.sockets);
                if let Some(cpu) = &spec.cpu {
                    push(&mut p, "cpu", cpu);
                }
                let res = self.post(&format!("{}/config", vm.path()), &p).await.context("mise à jour des ressources")?;
                self.run_task(&vm.node, res, TASK_TIMEOUT).await?;
            }
            VmKind::Lxc => {
                push(&mut p, "swap", spec.swap);
                self.put(&format!("{}/config", vm.path()), &p).await.context("mise à jour des ressources")?;
            }
        }
        self.grow_disk(&vm, spec.disk_gb).await
    }

    async fn power(&self, svc: &Service, action: PowerAction) -> anyhow::Result<()> {
        let vm = self.vm_ref(svc).await?;
        let a = match (action, vm.kind) {
            (PowerAction::Start, _) => "start",
            (PowerAction::Stop, _) => "stop",
            (PowerAction::Shutdown, _) => "shutdown",
            (PowerAction::Restart, _) => "reboot",
            (PowerAction::Kill, VmKind::Qemu) => "reset",
            (PowerAction::Kill, VmKind::Lxc) => "stop",
        };
        self.power_task(&vm, a).await
    }

    async fn status(&self, svc: &Service) -> anyhow::Result<ServiceStatus> {
        let vm = self.vm_ref(svc).await?;
        let st = self.vm_status(&vm).await?;
        let u = |k: &str| st.get(k).and_then(json_u64).unwrap_or(0);
        let mut state = st.get("status").and_then(|s| s.as_str()).unwrap_or("unknown").to_string();
        if st.get("qmpstatus").and_then(|s| s.as_str()) == Some("paused") {
            state = "suspended".into();
        }
        let lock = st.get("lock").and_then(|s| s.as_str()).unwrap_or("").to_string();
        if matches!(lock.as_str(), "create" | "clone" | "restore") {
            state = "installing".into();
        }
        let mut disk_used = u("disk");
        if vm.kind == VmKind::Qemu && state == "running" && disk_used == 0 {
            if let Ok(fs) = self.get(&format!("{}/agent/get-fsinfo", vm.path())).await {
                disk_used = fsinfo_used(&fs);
            }
        }
        Ok(ServiceStatus {
            state,
            cpu_percent: st.get("cpu").and_then(json_f64).unwrap_or(0.0) * 100.0,
            cpu_cores: st.get("cpus").and_then(json_f64).unwrap_or(0.0),
            mem_used: u("mem"),
            mem_total: u("maxmem"),
            disk_used,
            disk_total: u("maxdisk"),
            net_in: u("netin"),
            net_out: u("netout"),
            uptime: u("uptime"),
            extra: json!({
                "node": vm.node,
                "vmid": vm.vmid,
                "type": vm.kind.as_str(),
                "lock": lock,
                "ha": st.get("ha").cloned().unwrap_or(Value::Null),
            }),
        })
    }

    async fn reinstall(&self, ctx: &ProvisionCtx) -> anyhow::Result<()> {
        // Vérifications AVANT la suppression : une réinstallation impossible ne doit pas détruire la VM.
        let template = ctx.template.as_ref().ok_or_else(|| anyhow!("Aucun template d'OS sélectionné pour la réinstallation"))?;
        let mut spec = Spec::from_config(&ctx.config, self.server_cfg());
        spec.kind = self.resolve_kind(ctx, &spec);
        match spec.kind {
            VmKind::Qemu => {
                parse_template_ref(&template.external_ref)?;
            }
            VmKind::Lxc => {
                if spec.storage.is_none() {
                    bail!("Stockage disque non défini (produit ou serveur) : requis pour recréer un conteneur LXC");
                }
            }
        }
        let vm = self.vm_ref(&ctx.service).await?;
        // conserver la MAC actuelle (sinon celle de l'IP)
        let mac = match self.vm_config(&vm).await {
            Ok(cfg) => cfg.get("net0").and_then(|v| v.as_str()).and_then(extract_mac),
            Err(e) if is_not_found(&e) => None,
            Err(e) => return Err(e.context("lecture de la config avant réinstallation")),
        };
        self.destroy(&vm).await.context("suppression avant réinstallation")?;
        self.create_inner(ctx, Some((vm.node.clone(), vm.vmid)), mac).await.map(|_| ())
    }

    async fn list_templates(&self) -> anyhow::Result<Vec<RemoteTemplate>> {
        let mut out = vec![];
        // QEMU : machines marquées template
        let res = self.get_q("/cluster/resources", &[("type".into(), "vm".into())]).await?;
        for r in res.as_array().into_iter().flatten() {
            if r.get("template").and_then(json_u64) != Some(1) || r.get("type").and_then(|t| t.as_str()) != Some("qemu") {
                continue;
            }
            let (Some(vmid), Some(node)) = (r.get("vmid").and_then(json_u64), r.get("node").and_then(|n| n.as_str())) else {
                continue;
            };
            let name = r.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
            out.push(RemoteTemplate {
                external_ref: format!("{node}:{vmid}"),
                name: if name.is_empty() { format!("Template {vmid}") } else { name.clone() },
                family: guess_family(&name).into(),
                config: json!({ "type": "qemu", "node": node, "vmid": vmid }),
            });
        }
        // LXC : archives vztmpl des stockages de chaque node
        let nodes = self.get("/nodes").await?;
        let only = str_opt(self.server_cfg(), "template_storage");
        let mut seen = HashSet::new();
        for n in nodes.as_array().into_iter().flatten() {
            if n.get("status").and_then(|s| s.as_str()) != Some("online") {
                continue;
            }
            let Some(node) = n.get("node").and_then(|s| s.as_str()) else { continue };
            let q = vec![("content".to_string(), "vztmpl".to_string()), ("enabled".to_string(), "1".to_string())];
            let storages = match self.get_q(&format!("/nodes/{}/storage", enc(node)), &q).await {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!("proxmox: stockages du node {node} : {e:#}");
                    continue;
                }
            };
            for s in storages.as_array().into_iter().flatten() {
                let Some(storage) = s.get("storage").and_then(|v| v.as_str()) else { continue };
                if only.as_deref().is_some_and(|o| o != storage) {
                    continue;
                }
                let path = format!("/nodes/{}/storage/{}/content", enc(node), enc(storage));
                let Ok(content) = self.get_q(&path, &[("content".into(), "vztmpl".into())]).await else { continue };
                for c in content.as_array().into_iter().flatten() {
                    let Some(volid) = c.get("volid").and_then(|v| v.as_str()) else { continue };
                    if !seen.insert(volid.to_string()) {
                        continue;
                    }
                    let file = volid_filename(volid);
                    out.push(RemoteTemplate {
                        external_ref: volid.to_string(),
                        name: file.split(".tar").next().unwrap_or(file).to_string(),
                        family: guess_family(file).into(),
                        config: json!({ "type": "lxc", "node": node, "storage": storage }),
                    });
                }
            }
        }
        Ok(out)
    }

    async fn console(&self, svc: &Service) -> anyhow::Result<ConsoleInfo> {
        let vm = self.vm_ref(svc).await?;
        let res = self
            .post(&format!("{}/vncproxy", vm.path()), &[("websocket".into(), "1".into())])
            .await
            .context("ouverture de la console VNC")?;
        let port = res.get("port").and_then(json_string).ok_or_else(|| anyhow!("Proxmox : vncproxy sans port : {res}"))?;
        let ticket = res.get("ticket").and_then(|t| t.as_str()).ok_or_else(|| anyhow!("Proxmox : vncproxy sans ticket"))?;
        Ok(ConsoleInfo::Vnc {
            ws_url: vnc_ws_url(&self.base(), &vm, &port, ticket),
            headers: vec![("Authorization".into(), self.auth_header())],
            password: Some(ticket.to_string()),
            verify_tls: self.server.verify_tls,
        })
    }

    async fn reset_password(&self, svc: &Service, new_password: &str) -> anyhow::Result<()> {
        let vm = self.vm_ref(svc).await?;
        if vm.kind == VmKind::Lxc {
            bail!("Réinitialisation du mot de passe non supportée pour les conteneurs LXC via l'API Proxmox : utilisez la console (passwd) ou réinstallez");
        }
        let username = svc.credentials.get("username").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).unwrap_or("root");
        let mut p = Params::new();
        push(&mut p, "username", username);
        push(&mut p, "password", new_password);
        let agent_err = match self.post(&format!("{}/agent/set-user-password", vm.path()), &p).await {
            Ok(_) => return Ok(()),
            Err(e) => e,
        };
        // repli : cloud-init (appliqué au prochain démarrage)
        let p = vec![("cipassword".to_string(), new_password.to_string())];
        match self.put(&format!("{}/config", vm.path()), &p).await {
            Ok(_) => bail!(
                "Agent QEMU indisponible ({agent_err:#}). Le nouveau mot de passe a été enregistré dans cloud-init et sera appliqué au prochain redémarrage de la VM"
            ),
            Err(e) => bail!("Réinitialisation impossible : agent QEMU indisponible ({agent_err:#}) et mise à jour cloud-init échouée ({e:#})"),
        }
    }

    async fn set_hostname(&self, svc: &Service, hostname: &str) -> anyhow::Result<()> {
        let vm = self.vm_ref(svc).await?;
        let h = sanitize_hostname(hostname, vm.vmid);
        let key = match vm.kind {
            VmKind::Qemu => "name",
            VmKind::Lxc => "hostname",
        };
        self.put(&format!("{}/config", vm.path()), &[(key.to_string(), h)]).await.context("changement du nom d'hôte")?;
        Ok(())
    }

    async fn backups_list(&self, svc: &Service) -> anyhow::Result<Vec<Backup>> {
        let vm = self.vm_ref(svc).await?;
        let mut out = vec![];
        let mut seen = HashSet::new();
        for storage in self.backup_storages(&vm.node).await? {
            let path = format!("/nodes/{}/storage/{}/content", enc(&vm.node), enc(&storage));
            let q = vec![("content".to_string(), "backup".to_string()), ("vmid".to_string(), vm.vmid.to_string())];
            match self.get_q(&path, &q).await {
                Ok(c) => out.extend(parse_backups(&c, vm.vmid).into_iter().filter(|b| seen.insert(b.id.clone()))),
                Err(e) => tracing::warn!("proxmox: sauvegardes du stockage {storage} : {e:#}"),
            }
        }
        out.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        Ok(out)
    }

    async fn backup_create(&self, svc: &Service, name: &str) -> anyhow::Result<()> {
        let vm = self.vm_ref(svc).await?;
        let storage = self.backup_storage(&vm.node).await?;
        let mut p = Params::new();
        push(&mut p, "vmid", vm.vmid);
        push(&mut p, "storage", &storage);
        push(&mut p, "mode", "snapshot");
        push(&mut p, "compress", "zstd");
        let notes: String = name.replace(['\r', '\n'], " ").trim().chars().take(200).collect();
        push(&mut p, "notes-template", if notes.is_empty() { "{{guestname}}".to_string() } else { notes });
        // la sauvegarde tourne en tâche de fond côté Proxmox
        self.post(&format!("/nodes/{}/vzdump", enc(&vm.node)), &p).await.context("lancement de la sauvegarde")?;
        Ok(())
    }

    async fn backup_restore(&self, svc: &Service, id: &str) -> anyhow::Result<()> {
        let vm = self.vm_ref(svc).await?;
        // L'identifiant vient du navigateur : il doit figurer dans la liste des sauvegardes de CETTE machine.
        if !backup_belongs_to(id, vm.vmid) || !self.backups_list(svc).await?.iter().any(|b| b.id == id) {
            bail!("Cette sauvegarde n'appartient pas à ce service");
        }
        self.stop_if_running(&vm).await.context("arrêt avant restauration")?;
        let mut p = Params::new();
        push(&mut p, "vmid", vm.vmid);
        push(&mut p, "force", "1");
        let path = match vm.kind {
            VmKind::Qemu => {
                push(&mut p, "archive", id);
                format!("/nodes/{}/qemu", enc(&vm.node))
            }
            VmKind::Lxc => {
                push(&mut p, "ostemplate", id);
                push(&mut p, "restore", "1");
                format!("/nodes/{}/lxc", enc(&vm.node))
            }
        };
        let res = self.post(&path, &p).await.context("lancement de la restauration")?;
        // attente + redémarrage en tâche de fond (une restauration peut durer longtemps)
        if let Some(upid) = res.as_str().filter(|s| s.starts_with("UPID:")).map(String::from) {
            let this = self.clone();
            tokio::spawn(async move {
                match this.wait_task(&vm.node, &upid, RESTORE_TIMEOUT).await {
                    Ok(()) => {
                        if let Err(e) = this.power_task(&vm, "start").await {
                            tracing::warn!("proxmox: démarrage après restauration de {} : {e:#}", vm.vmid);
                        }
                    }
                    Err(e) => tracing::error!("proxmox: restauration de {} : {e:#}", vm.vmid),
                }
            });
        }
        Ok(())
    }

    async fn backup_delete(&self, svc: &Service, id: &str) -> anyhow::Result<()> {
        let vm = self.vm_ref(svc).await?;
        // L'identifiant vient du navigateur : il doit figurer dans la liste des sauvegardes de CETTE machine.
        if !backup_belongs_to(id, vm.vmid) || !self.backups_list(svc).await?.iter().any(|b| b.id == id) {
            bail!("Cette sauvegarde n'appartient pas à ce service");
        }
        let storage = id.split_once(':').map(|(s, _)| s).ok_or_else(|| anyhow!("Identifiant de sauvegarde invalide : {id}"))?;
        let path = format!("/nodes/{}/storage/{}/content/{}", enc(&vm.node), enc(storage), enc(id));
        let res = self.delete(&path, &[]).await.context("suppression de la sauvegarde")?;
        self.run_task(&vm.node, res, TASK_TIMEOUT).await
    }
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(cfg: Value) -> Spec {
        Spec::from_config(&cfg, &json!({ "storage": "local-lvm" }))
    }

    #[test]
    fn refs() {
        assert_eq!(parse_template_ref("9000").unwrap(), (None, 9000));
        assert_eq!(parse_template_ref("pve1:9000").unwrap(), (Some("pve1".into()), 9000));
        assert!(parse_template_ref("local:vztmpl/x.tar.zst").is_err());
        assert!(is_lxc_template_ref("local:vztmpl/debian-12-standard_12.7-1_amd64.tar.zst"));
        assert!(!is_lxc_template_ref("pve1:9000"));
        assert_eq!(parse_external_ref("pve2:lxc"), Some(("pve2".into(), VmKind::Lxc)));
        assert_eq!(parse_external_ref("pve2:qemu"), Some(("pve2".into(), VmKind::Qemu)));
        assert_eq!(parse_external_ref("qemu"), None);
        assert_eq!(upid_node("UPID:pve1:000A1B2C:0123ABCD:6543210F:qmclone:9000:root@pam!oxi:"), Some("pve1"));
        assert_eq!(upid_node("nope"), None);
        let vm = VmRef { node: "pve1".into(), kind: VmKind::Qemu, vmid: 101 };
        assert_eq!(vm.path(), "/nodes/pve1/qemu/101");
        assert_eq!(vm.external_ref(), "pve1:qemu");
    }

    #[test]
    fn sizes_and_disks() {
        assert_eq!(parse_size_bytes("32G"), Some(32 << 30));
        assert_eq!(parse_size_bytes("512M"), Some(512 << 20));
        assert_eq!(parse_size_bytes("2252M"), Some(2252 << 20));
        assert_eq!(disk_size_from_conf("local-lvm:vm-100-disk-0,discard=on,size=2252M,ssd=1"), Some(2252 << 20));
        let cfg = json!({
            "boot": "order=ide2;scsi0;net0",
            "ide2": "local-lvm:vm-100-cloudinit,media=cdrom",
            "scsi0": "local-lvm:vm-100-disk-0,size=10G",
        });
        assert_eq!(boot_disk(&cfg).as_deref(), Some("scsi0"));
        assert!(has_cloudinit_drive(&cfg));
        assert_eq!(boot_disk(&json!({"bootdisk": "virtio0", "virtio0": "x:y,size=1G"})).as_deref(), Some("virtio0"));
        assert_eq!(boot_disk(&json!({"sata0": "x:y,size=1G"})).as_deref(), Some("sata0"));
        let nocloud = json!({"ide2": "none,media=cdrom", "scsi0": "a:b,size=1G"});
        assert!(!has_cloudinit_drive(&nocloud));
        assert_eq!(free_cloudinit_slot(&nocloud), Some("ide0"));
    }

    #[test]
    fn mac() {
        assert_eq!(extract_mac("virtio=bc:24:11:aa:bb:cc,bridge=vmbr0,firewall=1").as_deref(), Some("BC:24:11:AA:BB:CC"));
        assert_eq!(extract_mac("name=eth0,bridge=vmbr0,hwaddr=BC:24:11:00:00:01,ip=dhcp").as_deref(), Some("BC:24:11:00:00:01"));
        assert_eq!(extract_mac("virtio,bridge=vmbr0"), None);
    }

    fn net() -> NetSpec {
        NetSpec {
            ip4: Some(("203.0.113.10".into(), 24, "203.0.113.1".into())),
            ip6: Some(("2001:db8::10".into(), 64, "2001:db8::1".into())),
            bridge: "vmbr1".into(),
            vlan: Some(42),
            rate: Some("12.5".into()),
            mac: Some("BC:24:11:00:00:01".into()),
            dns: vec!["1.1.1.1".into(), "8.8.8.8".into()],
            searchdomain: None,
        }
    }

    #[test]
    fn net_strings() {
        let n = net();
        assert_eq!(n.qemu_net0(), "virtio=BC:24:11:00:00:01,bridge=vmbr1,tag=42,rate=12.5");
        assert_eq!(n.qemu_ipconfig0(), "ip=203.0.113.10/24,gw=203.0.113.1,ip6=2001:db8::10/64,gw6=2001:db8::1");
        assert_eq!(
            n.lxc_net0(),
            "name=eth0,bridge=vmbr1,ip=203.0.113.10/24,gw=203.0.113.1,ip6=2001:db8::10/64,gw6=2001:db8::1,tag=42,hwaddr=BC:24:11:00:00:01,rate=12.5"
        );
        assert_eq!(n.nameserver().as_deref(), Some("1.1.1.1 8.8.8.8"));
        let empty = NetSpec { bridge: "vmbr0".into(), ..Default::default() };
        assert_eq!(empty.qemu_net0(), "virtio,bridge=vmbr0");
        assert_eq!(empty.qemu_ipconfig0(), "ip=dhcp");
        assert_eq!(split_dns("1.1.1.1, 8.8.8.8;bad"), vec!["1.1.1.1", "8.8.8.8"]);
    }

    #[test]
    fn sshkeys_double_encoding() {
        let keys = vec!["ssh-ed25519 AAAA+/= user@host".to_string(), "".to_string(), "ssh-rsa BBB x".to_string()];
        let once = encode_sshkeys(&keys);
        assert_eq!(once, "ssh-ed25519%20AAAA%2B%2F%3D%20user%40host%0Assh-rsa%20BBB%20x");
        // le corps form-urlencoded ré-encode les `%`
        let body = serde_urlencoded::to_string([("sshkeys", once.as_str())]).unwrap();
        assert!(body.starts_with("sshkeys=ssh-ed25519%2520AAAA%252B"));
    }

    #[test]
    fn spec_defaults_and_overrides() {
        let s = spec(json!({}));
        assert_eq!(s.kind, VmKind::Qemu);
        assert_eq!((s.cores, s.sockets, s.memory, s.disk_gb), (1, 1, 1024, 10));
        assert!(s.onboot && s.cloudinit && s.agent && s.unprivileged && !s.nesting);
        assert_eq!(s.storage.as_deref(), Some("local-lvm"));
        let s = spec(json!({"type":"lxc","cores":"4","memory":4096,"disk":"50","storage":"ceph","onboot":false,"nesting":"1","net_rate":"12,5","cloudinit":"0"}));
        assert_eq!(s.kind, VmKind::Lxc);
        assert_eq!((s.cores, s.memory, s.disk_gb), (4, 4096, 50));
        assert_eq!(s.storage.as_deref(), Some("ceph"));
        assert!(!s.onboot && s.nesting && !s.cloudinit);
        assert_eq!(s.net_rate.as_deref(), Some("12.5"));
        let s = Spec::from_config(&json!({}), &json!({"default_type":"lxc","node":"pve3"}));
        assert_eq!(s.kind, VmKind::Lxc);
        assert_eq!(s.node.as_deref(), Some("pve3"));
    }

    #[test]
    fn qemu_params() {
        let s = spec(json!({"cores":2,"memory":2048,"cpu":"host","os_type":"l26"}));
        let cur = json!({"scsi0":"local-lvm:base-9000-disk-0,size=2G"});
        let p = qemu_config_params(&s, &net(), "root", "S3cret!", &["ssh-ed25519 AAA k".into()], &cur, "vps1.example.com");
        let get = |k: &str| p.iter().find(|(kk, _)| kk == k).map(|(_, v)| v.as_str());
        assert_eq!(get("cores"), Some("2"));
        assert_eq!(get("memory"), Some("2048"));
        assert_eq!(get("cpu"), Some("host"));
        assert_eq!(get("agent"), Some("enabled=1"));
        assert_eq!(get("onboot"), Some("1"));
        assert_eq!(get("ostype"), Some("l26"));
        assert_eq!(get("ide2"), Some("local-lvm:cloudinit"));
        assert_eq!(get("ciuser"), Some("root"));
        assert_eq!(get("cipassword"), Some("S3cret!"));
        assert_eq!(get("sshkeys"), Some("ssh-ed25519%20AAA%20k"));
        assert_eq!(get("nameserver"), Some("1.1.1.1 8.8.8.8"));
        assert_eq!(get("name"), Some("vps1.example.com"));
        let s2 = spec(json!({"cloudinit": false}));
        let p2 = qemu_config_params(&s2, &net(), "root", "x", &[], &cur, "h");
        assert!(p2.iter().all(|(k, _)| k != "cipassword" && k != "ipconfig0"));
    }

    #[test]
    fn lxc_params() {
        let s = spec(json!({"type":"lxc","cores":1,"memory":512,"swap":256,"disk":8,"nesting":true}));
        let p = lxc_create_params(&s, &net(), 105, "local:vztmpl/debian-12.tar.zst", "ct1", "pw", &["k1".into(), "k2".into()], "local-lvm");
        let get = |k: &str| p.iter().find(|(kk, _)| kk == k).map(|(_, v)| v.as_str());
        assert_eq!(get("vmid"), Some("105"));
        assert_eq!(get("rootfs"), Some("local-lvm:8"));
        assert_eq!(get("swap"), Some("256"));
        assert_eq!(get("features"), Some("nesting=1"));
        assert_eq!(get("unprivileged"), Some("1"));
        assert_eq!(get("start"), Some("1"));
        assert_eq!(get("ssh-public-keys"), Some("k1\nk2"));
        assert!(get("net0").unwrap().starts_with("name=eth0,bridge=vmbr1,ip=203.0.113.10/24"));
    }

    #[test]
    fn misc_helpers() {
        assert_eq!(sanitize_hostname("Mon Serveur_1.example.com", 100), "Mon-Serveur-1.example.com");
        assert_eq!(sanitize_hostname("  --  ", 123), "vm123");
        let used: HashSet<u32> = [500, 501, 503].into_iter().collect();
        assert_eq!(pick_vmid(&used, 500), 502);
        assert_eq!(pick_vmid(&HashSet::new(), 10), 100);
        let nodes = json!([
            {"node":"a","status":"online","maxmem":64,"mem":60},
            {"node":"b","status":"online","maxmem":32,"mem":4},
            {"node":"c","status":"offline","maxmem":128,"mem":0}
        ]);
        assert_eq!(pick_node(&nodes).as_deref(), Some("b"));
        assert_eq!(guess_family("Windows-Server-2022"), "windows");
        assert_eq!(guess_family("debian-12-cloud"), "linux");
        assert_eq!(volid_filename("local:vztmpl/debian-12-standard_12.7-1_amd64.tar.zst"), "debian-12-standard_12.7-1_amd64.tar.zst");
    }

    #[test]
    fn console_url() {
        let vm = VmRef { node: "pve1".into(), kind: VmKind::Lxc, vmid: 200 };
        let url = vnc_ws_url("https://pve.example.com:8006", &vm, "5900", "PVEVNC:ABC+/=");
        assert_eq!(
            url,
            "wss://pve.example.com:8006/api2/json/nodes/pve1/lxc/200/vncwebsocket?port=5900&vncticket=PVEVNC%3AABC%2B%2F%3D"
        );
    }

    #[test]
    fn backups() {
        let data = json!([
            {"volid":"pbs:backup/vm/101/2026-01-02T03:04:05Z","vmid":101,"size":1000,"ctime":1767323045,"notes":"avant maj"},
            {"volid":"local:backup/vzdump-qemu-101-2026_01_01-00_00_00.vma.zst","size":"2000","ctime":1767225600},
            {"volid":"local:backup/vzdump-qemu-102-2026_01_01-00_00_00.vma.zst","size":5,"ctime":1},
            {"volid":"local:backup/vzdump-lxc-1010-2026_01_01-00_00_00.tar.zst","size":5,"ctime":1}
        ]);
        let b = parse_backups(&data, 101);
        assert_eq!(b.len(), 2);
        assert_eq!(b[0].name, "avant maj");
        assert_eq!(b[1].size, 2000);
        assert!(backup_belongs_to("local:backup/vzdump-lxc-101-2026_01_01-00_00_00.tar.zst", 101));
        assert!(!backup_belongs_to("local:backup/vzdump-lxc-1010-2026_01_01-00_00_00.tar.zst", 101));
    }

    #[test]
    fn fsinfo() {
        let d = json!({"result":[
            {"name":"sda1","mountpoint":"/","type":"ext4","used-bytes":1000},
            {"name":"sda1","mountpoint":"/snap","type":"ext4","used-bytes":1000},
            {"name":"tmp","mountpoint":"/tmp","type":"tmpfs","used-bytes":50},
            {"name":"sda15","mountpoint":"/boot/efi","type":"vfat","used-bytes":10}
        ]});
        assert_eq!(fsinfo_used(&d), 1010);
    }

    #[test]
    fn errors() {
        let m = pve_error_message(500, r#"{"data":null,"message":"VM 100 already exists on node 'pve1'\n"}"#);
        assert_eq!(m, "HTTP 500 : VM 100 already exists on node 'pve1'");
        let m = pve_error_message(400, r#"{"data":null,"errors":{"newid":"property is missing and it is not optional"}}"#);
        assert!(m.contains("newid : property is missing"));
        assert!(pve_error_message(401, "").contains("jeton API"));
    }

    #[test]
    fn base_url() {
        let mk = |h: &str, port: i32| {
            let mut s = crate::models::Server {
                id: 0, name: String::new(), kind: "proxmox".into(), hostname: h.into(), port,
                username: "root@pam!oxi".into(), secret: "uuid".into(), secret2: String::new(), verify_tls: true,
                config: json!({}), max_services: None, active: true, created_at: chrono::Utc::now(),
            };
            s.port = port;
            Proxmox::new(s)
        };
        assert_eq!(mk("pve.example.com", 8006).base(), "https://pve.example.com:8006");
        assert_eq!(mk("pve.example.com", 0).base(), "https://pve.example.com:8006");
        assert_eq!(mk("https://pve.example.com/", 443).base(), "https://pve.example.com:443");
        assert_eq!(mk("pve.example.com:9000", 8006).base(), "https://pve.example.com:9000");
        assert_eq!(mk("h", 1).auth_header(), "PVEAPIToken=root@pam!oxi=uuid");
    }
}

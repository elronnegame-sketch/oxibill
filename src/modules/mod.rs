//! Modules de provisioning. Chaque panel/hyperviseur implémente `Provisioner`.
//! Toutes les méthodes ont une implémentation par défaut « non supporté » : un module
//! n'implémente que ce qu'il sait faire, et déclare ses capacités via `capabilities()`.
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::models::{IpAddress, IpPool, OsTemplate, Product, Server, Service, User};

pub mod featherpanel;
pub mod proxmox;
pub mod pterodactyl;
pub mod virtualizor;

pub const KINDS: &[(&str, &str)] = &[
    ("proxmox", "Proxmox VE"),
    ("virtualizor", "Virtualizor"),
    ("pterodactyl", "Pterodactyl"),
    ("featherpanel", "FeatherPanel"),
];

/// Description d'un champ de configuration, utilisée par l'admin pour générer les formulaires
/// (config du serveur = `server_fields`, config produit = `product_fields`).
#[derive(Debug, Clone, Serialize)]
pub struct Field {
    pub key: &'static str,
    pub label: &'static str,
    /// text | number | password | checkbox | select | textarea
    pub kind: &'static str,
    pub default: &'static str,
    pub help: &'static str,
    pub required: bool,
    /// pour kind=select : (valeur, libellé)
    pub choices: Vec<(&'static str, &'static str)>,
}

impl Field {
    pub fn new(key: &'static str, label: &'static str, kind: &'static str) -> Self {
        Field { key, label, kind, default: "", help: "", required: false, choices: vec![] }
    }
    pub fn default(mut self, d: &'static str) -> Self { self.default = d; self }
    pub fn help(mut self, h: &'static str) -> Self { self.help = h; self }
    pub fn required(mut self) -> Self { self.required = true; self }
    pub fn choices(mut self, c: Vec<(&'static str, &'static str)>) -> Self { self.choices = c; self }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Capabilities {
    pub power: bool,
    /// "vnc" (noVNC), "terminal" (xterm.js, protocole Wings), "external" (lien/iframe), "" = aucun
    pub console: &'static str,
    pub reinstall: bool,
    pub templates: bool,
    pub stats: bool,
    pub files: bool,
    pub command: bool,
    pub backups: bool,
    pub reset_password: bool,
    pub hostname: bool,
    pub rdns: bool,
    /// le module consomme des IP du pool (VPS) ; false pour les serveurs de jeux (allocations du panel)
    pub uses_ip_pool: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PowerAction {
    Start,
    Stop,
    Restart,
    Shutdown,
    Kill,
}

impl PowerAction {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "start" => Self::Start,
            "stop" => Self::Stop,
            "restart" | "reboot" => Self::Restart,
            "shutdown" => Self::Shutdown,
            "kill" => Self::Kill,
            _ => return None,
        })
    }
}

/// Tout ce qu'un module peut vouloir savoir pour créer / réinstaller un service.
#[derive(Debug, Clone)]
pub struct ProvisionCtx {
    pub service: Service,
    pub product: Product,
    pub user: User,
    /// module_config du produit fusionné avec les options choisies par le client (options écrasent).
    pub config: Value,
    pub template: Option<OsTemplate>,
    /// IPv4 puis IPv6 attribuées depuis les pools (la première `is_primary`).
    pub ips: Vec<IpAddress>,
    pub pool4: Option<IpPool>,
    pub pool6: Option<IpPool>,
    pub hostname: String,
    /// mot de passe root / panel en clair (généré par l'orchestrateur)
    pub password: String,
    pub ssh_keys: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ProvisionResult {
    /// identifiant distant principal (vmid, vpsid, id serveur...)
    pub external_id: String,
    /// info secondaire (node proxmox, identifier court ptero, uuid...)
    pub external_ref: Option<String>,
    /// identifiants à montrer au client : {"username":..,"password":..,"panel_url":..,"ip":..}
    pub credentials: Value,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ServiceStatus {
    /// running | stopped | installing | suspended | starting | stopping | offline | unknown
    pub state: String,
    pub cpu_percent: f64,
    pub cpu_cores: f64,
    pub mem_used: u64,
    pub mem_total: u64,
    pub disk_used: u64,
    pub disk_total: u64,
    pub net_in: u64,
    pub net_out: u64,
    pub uptime: u64,
    pub extra: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct RemoteTemplate {
    pub external_ref: String,
    pub name: String,
    pub family: String,
    pub config: Value,
}

#[derive(Debug, Clone, Serialize)]
pub enum ConsoleInfo {
    /// Le serveur Oxibill relaie le WebSocket (le client parle noVNC à /client/services/{id}/console/ws).
    Vnc {
        ws_url: String,
        headers: Vec<(String, String)>,
        password: Option<String>,
        verify_tls: bool,
    },
    /// Console texte type Wings (Pterodactyl / FeatherPanel). Oxibill relaie le WebSocket ;
    /// `auth_message` est envoyé dès la connexion (ex: {"event":"auth","args":["<token>"]}).
    Terminal {
        ws_url: String,
        headers: Vec<(String, String)>,
        auth_message: Option<String>,
        verify_tls: bool,
    },
    External { url: String },
}

#[derive(Debug, Clone, Serialize)]
pub struct FileEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: String,
    pub mime: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Backup {
    pub id: String,
    pub name: String,
    pub size: u64,
    pub created_at: String,
    pub completed: bool,
}

pub fn unsupported<T>() -> anyhow::Result<T> {
    anyhow::bail!("Action non supportée par ce module")
}

#[async_trait]
pub trait Provisioner: Send + Sync {
    fn kind(&self) -> &'static str;
    fn capabilities(&self) -> Capabilities;

    /// Champs de connexion supplémentaires (stockés dans `servers.config`).
    fn server_fields(&self) -> Vec<Field> { vec![] }
    /// Champs de configuration produit (stockés dans `products.module_config`).
    fn product_fields(&self) -> Vec<Field> { vec![] }

    /// Teste la connexion ; renvoie un message lisible (ex: "Proxmox 8.2, 3 nodes").
    async fn test_connection(&self) -> anyhow::Result<String>;

    async fn create(&self, _ctx: &ProvisionCtx) -> anyhow::Result<ProvisionResult> { unsupported() }
    async fn suspend(&self, _svc: &Service) -> anyhow::Result<()> { unsupported() }
    async fn unsuspend(&self, _svc: &Service) -> anyhow::Result<()> { unsupported() }
    async fn terminate(&self, _svc: &Service) -> anyhow::Result<()> { unsupported() }
    /// Changement d'offre (upgrade/downgrade) : appliquer les ressources de ctx.config.
    async fn change_package(&self, _ctx: &ProvisionCtx) -> anyhow::Result<()> { unsupported() }

    async fn power(&self, _svc: &Service, _action: PowerAction) -> anyhow::Result<()> { unsupported() }
    async fn status(&self, _svc: &Service) -> anyhow::Result<ServiceStatus> { unsupported() }
    /// Réinstallation (OS / egg) avec ctx.template, ctx.password, ctx.ips.
    async fn reinstall(&self, _ctx: &ProvisionCtx) -> anyhow::Result<()> { unsupported() }
    async fn list_templates(&self) -> anyhow::Result<Vec<RemoteTemplate>> { unsupported() }
    async fn console(&self, _svc: &Service) -> anyhow::Result<ConsoleInfo> { unsupported() }
    async fn reset_password(&self, _svc: &Service, _new_password: &str) -> anyhow::Result<()> { unsupported() }
    async fn set_hostname(&self, _svc: &Service, _hostname: &str) -> anyhow::Result<()> { unsupported() }
    async fn send_command(&self, _svc: &Service, _command: &str) -> anyhow::Result<()> { unsupported() }

    async fn files_list(&self, _svc: &Service, _dir: &str) -> anyhow::Result<Vec<FileEntry>> { unsupported() }
    async fn file_read(&self, _svc: &Service, _path: &str) -> anyhow::Result<String> { unsupported() }
    async fn file_write(&self, _svc: &Service, _path: &str, _content: &str) -> anyhow::Result<()> { unsupported() }
    async fn file_delete(&self, _svc: &Service, _dir: &str, _names: &[String]) -> anyhow::Result<()> { unsupported() }
    async fn file_mkdir(&self, _svc: &Service, _dir: &str, _name: &str) -> anyhow::Result<()> { unsupported() }
    async fn file_rename(&self, _svc: &Service, _dir: &str, _from: &str, _to: &str) -> anyhow::Result<()> { unsupported() }
    /// URL signée de téléchargement (le navigateur du client l'ouvre directement).
    async fn file_download_url(&self, _svc: &Service, _path: &str) -> anyhow::Result<String> { unsupported() }
    /// URL signée d'upload (POST multipart `files` directement depuis le navigateur).
    async fn file_upload_url(&self, _svc: &Service, _dir: &str) -> anyhow::Result<String> { unsupported() }

    async fn backups_list(&self, _svc: &Service) -> anyhow::Result<Vec<Backup>> { unsupported() }
    async fn backup_create(&self, _svc: &Service, _name: &str) -> anyhow::Result<()> { unsupported() }
    async fn backup_restore(&self, _svc: &Service, _id: &str) -> anyhow::Result<()> { unsupported() }
    async fn backup_delete(&self, _svc: &Service, _id: &str) -> anyhow::Result<()> { unsupported() }
}

/// Client HTTP pour un serveur (respecte `verify_tls`, timeout 30 s).
pub fn http_client(verify_tls: bool) -> reqwest::Client {
    reqwest::Client::builder()
        .danger_accept_invalid_certs(!verify_tls)
        .timeout(std::time::Duration::from_secs(30))
        .user_agent(concat!("Oxibill/", env!("CARGO_PKG_VERSION")))
        .build()
        .expect("client http")
}

/// Instancie le module correspondant à `server.kind`.
pub fn for_server(server: &Server) -> anyhow::Result<Box<dyn Provisioner>> {
    Ok(match server.kind.as_str() {
        "proxmox" => Box::new(proxmox::Proxmox::new(server.clone())),
        "virtualizor" => Box::new(virtualizor::Virtualizor::new(server.clone())),
        "pterodactyl" => Box::new(pterodactyl::Pterodactyl::new(server.clone())),
        "featherpanel" => Box::new(featherpanel::FeatherPanel::new(server.clone())),
        k => anyhow::bail!("Module inconnu : {k}"),
    })
}

/// Champs serveur/produit d'un type de module sans serveur concret (pour les formulaires admin).
pub fn fields_for_kind(kind: &str) -> (Vec<Field>, Vec<Field>) {
    let dummy = Server {
        id: 0, name: String::new(), kind: kind.into(), hostname: String::new(), port: 443,
        username: String::new(), secret: String::new(), secret2: String::new(), verify_tls: true,
        config: Value::Object(Default::default()), max_services: None, active: true,
        created_at: chrono::Utc::now(),
    };
    match for_server(&dummy) {
        Ok(m) => (m.server_fields(), m.product_fields()),
        Err(_) => (vec![], vec![]),
    }
}

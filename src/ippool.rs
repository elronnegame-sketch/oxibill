//! Pools d'IP (agent provisioning).
//!
//! - Les adresses sont stockées en TEXT sous leur forme canonique (`IpAddr::to_string()`),
//!   ce qui garantit l'unicité `(pool_id, address)` et permet `ORDER BY address::inet`.
//! - Statuts : `free` (libre), `assigned` (attribuée à un service), `reserved` (mise de côté par l'admin).
//! - L'attribution (`allocate`) se fait en transaction avec `FOR UPDATE SKIP LOCKED` : deux
//!   provisionings simultanés ne peuvent jamais recevoir la même adresse.
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use anyhow::{anyhow, bail, Context};
use ipnet::IpNet;
use rand::RngCore;
use sqlx::PgPool;

use crate::models::{IpAddress, IpPool};

/// Nombre maximal d'adresses créées en une seule opération (remplissage ou plage).
pub const MAX_BATCH: usize = 65_536;
/// Valeur par défaut du nombre d'adresses IPv6 générées au remplissage.
pub const DEFAULT_V6_MAX: usize = 256;
const INSERT_CHUNK: usize = 5_000;

// ---------------------------------------------------------------------------
// Validation (fonctions pures, testées)
// ---------------------------------------------------------------------------

/// Analyse un CIDR et renvoie le réseau normalisé (ex: `203.0.113.7/24` -> `203.0.113.0/24`).
/// Une adresse seule est acceptée (`/32` ou `/128`).
pub fn parse_cidr(cidr: &str) -> anyhow::Result<IpNet> {
    let s = cidr.trim();
    if s.is_empty() {
        bail!("Le réseau (CIDR) est obligatoire");
    }
    let net: IpNet = if s.contains('/') {
        s.parse().map_err(|_| anyhow!("CIDR invalide : « {s} » (ex : 203.0.113.0/24 ou 2001:db8::/64)"))?
    } else {
        let ip: IpAddr = s.parse().map_err(|_| anyhow!("CIDR invalide : « {s} »"))?;
        IpNet::from(ip)
    };
    Ok(net.trunc())
}

/// Analyse une adresse IP (renvoie une erreur lisible).
pub fn parse_ip(s: &str) -> anyhow::Result<IpAddr> {
    let s = s.trim();
    s.parse::<IpAddr>().map_err(|_| anyhow!("Adresse IP invalide : « {s} »"))
}

fn family_of(ip: &IpAddr) -> i32 {
    if ip.is_ipv4() { 4 } else { 6 }
}

fn net_family(net: &IpNet) -> i32 {
    match net {
        IpNet::V4(_) => 4,
        IpNet::V6(_) => 6,
    }
}

/// Valide la cohérence famille / CIDR / passerelle d'un pool. Renvoie le réseau normalisé
/// et la passerelle (si renseignée).
///
/// La passerelle doit appartenir au réseau, sauf pour les blocs /31, /32 (IPv4) et /127, /128 (IPv6)
/// où une passerelle hors réseau est courante (IP failover).
pub fn validate_pool(family: i32, cidr: &str, gateway: &str) -> anyhow::Result<(IpNet, Option<IpAddr>)> {
    if family != 4 && family != 6 {
        bail!("Famille d'adresses invalide (4 ou 6)");
    }
    let net = parse_cidr(cidr)?;
    if net_family(&net) != family {
        bail!("Le réseau {net} n'est pas un réseau IPv{family}");
    }
    match net {
        IpNet::V4(n) if n.prefix_len() < 8 => bail!("Réseau IPv4 trop large (/8 minimum)"),
        IpNet::V6(n) if n.prefix_len() < 32 => bail!("Réseau IPv6 trop large (/32 minimum)"),
        _ => {}
    }
    let gw = gateway.trim();
    let gw = if gw.is_empty() {
        None
    } else {
        let ip = parse_ip(gw).context("Passerelle invalide")?;
        if family_of(&ip) != family {
            bail!("La passerelle {ip} n'est pas une adresse IPv{family}");
        }
        let small = match net {
            IpNet::V4(n) => n.prefix_len() >= 31,
            IpNet::V6(n) => n.prefix_len() >= 127,
        };
        if !net.contains(&ip) && !small {
            bail!("La passerelle {ip} n'appartient pas au réseau {net}");
        }
        if let IpNet::V4(n) = net {
            if n.prefix_len() < 31 && (IpAddr::V4(n.network()) == ip || IpAddr::V4(n.broadcast()) == ip) {
                bail!("La passerelle ne peut pas être l'adresse réseau ou de broadcast");
            }
        }
        Some(ip)
    };
    Ok((net, gw))
}

/// Valide une liste de DNS séparés par des virgules / espaces et la renvoie normalisée (`a,b`).
pub fn validate_dns(dns: &str) -> anyhow::Result<String> {
    let mut out = vec![];
    for part in dns.split(|c: char| c == ',' || c.is_whitespace() || c == ';').filter(|p| !p.is_empty()) {
        out.push(parse_ip(part).context("Serveur DNS invalide")?.to_string());
    }
    Ok(out.join(","))
}

/// Valide un préfixe MAC (1 à 5 octets hexadécimaux, ex : `52:54:00`). Renvoie la forme normalisée
/// (minuscules, séparateur `:`) ou une chaîne vide.
pub fn validate_mac_prefix(prefix: &str) -> anyhow::Result<String> {
    let p = prefix.trim();
    if p.is_empty() {
        return Ok(String::new());
    }
    let octets: Vec<&str> = p.split([':', '-']).collect();
    if octets.is_empty() || octets.len() > 5 {
        bail!("Préfixe MAC invalide : 1 à 5 octets attendus (ex : 52:54:00)");
    }
    let mut bytes = vec![];
    for o in &octets {
        if o.len() != 2 {
            bail!("Préfixe MAC invalide : « {p} »");
        }
        bytes.push(u8::from_str_radix(o, 16).map_err(|_| anyhow!("Préfixe MAC invalide : « {p} »"))?);
    }
    if bytes[0] & 1 == 1 {
        bail!("Préfixe MAC invalide : le premier octet désigne une adresse multicast");
    }
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":"))
}

/// Valide une adresse MAC complète (renvoie la forme normalisée, ou vide).
pub fn validate_mac(mac: &str) -> anyhow::Result<String> {
    let m = mac.trim();
    if m.is_empty() {
        return Ok(String::new());
    }
    let parts: Vec<&str> = m.split([':', '-']).collect();
    if parts.len() != 6 || parts.iter().any(|p| p.len() != 2 || u8::from_str_radix(p, 16).is_err()) {
        bail!("Adresse MAC invalide : « {m} » (ex : 52:54:00:12:34:56)");
    }
    Ok(parts.iter().map(|p| p.to_ascii_lowercase()).collect::<Vec<_>>().join(":"))
}

/// Génère une adresse MAC aléatoire commençant par `prefix` (déjà validé).
pub fn generate_mac(prefix: &str) -> String {
    let mut bytes: Vec<u8> = prefix
        .split([':', '-'])
        .filter(|s| !s.is_empty())
        .filter_map(|o| u8::from_str_radix(o, 16).ok())
        .take(5)
        .collect();
    let mut rnd = [0u8; 6];
    rand::thread_rng().fill_bytes(&mut rnd);
    if bytes.is_empty() {
        // adresse administrée localement, unicast
        bytes.push((rnd[0] & 0xfc) | 0x02);
    }
    let mut i = 0;
    while bytes.len() < 6 {
        bytes.push(rnd[1 + i % 5]);
        i += 1;
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":")
}

/// Valide un nom rDNS (PTR) : FQDN, 253 caractères max, labels alphanumériques/tirets. Vide = suppression.
pub fn validate_rdns(rdns: &str) -> anyhow::Result<String> {
    let r = rdns.trim().trim_end_matches('.').to_ascii_lowercase();
    if r.is_empty() {
        return Ok(r);
    }
    let ok = r.len() <= 253
        && r.contains('.')
        && r.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        });
    if !ok {
        bail!("Reverse DNS invalide : « {} » (ex : srv1.example.com)", rdns.trim());
    }
    Ok(r)
}

/// Adresses à créer pour remplir un pool.
/// - IPv4 : tous les hôtes du réseau sauf réseau, broadcast (sauf /31, /32) et passerelle ;
/// - IPv6 : au plus `max` adresses à partir de `réseau::2` (tout le bloc pour /127, /128), passerelle exclue.
pub fn pool_hosts(net: &IpNet, gateway: Option<IpAddr>, max: usize) -> Vec<IpAddr> {
    let max = max.min(MAX_BATCH);
    let mut out = vec![];
    match net {
        IpNet::V4(n) => {
            let (mut start, mut end) = (u32::from(n.network()), u32::from(n.broadcast()));
            if n.prefix_len() < 31 {
                start += 1;
                end -= 1;
            }
            let mut a = start;
            loop {
                let ip = IpAddr::V4(Ipv4Addr::from(a));
                if Some(ip) != gateway {
                    out.push(ip);
                    if out.len() >= max {
                        break;
                    }
                }
                if a == end {
                    break;
                }
                a += 1;
            }
        }
        IpNet::V6(n) => {
            let (net_start, end) = (u128::from(n.network()), u128::from(n.broadcast()));
            let start = if n.prefix_len() >= 127 { net_start } else { net_start + 2 };
            let mut a = start;
            loop {
                let ip = IpAddr::V6(Ipv6Addr::from(a));
                if Some(ip) != gateway {
                    if out.len() >= max {
                        break;
                    }
                    out.push(ip);
                }
                if a == end {
                    break;
                }
                a += 1;
            }
        }
    }
    out
}

/// Adresses d'une plage `start..=end` (incluses), validées contre le réseau du pool.
/// Réseau / broadcast (IPv4 < /31) et passerelle sont ignorés.
pub fn range_hosts(net: &IpNet, gateway: Option<IpAddr>, start: &str, end: &str) -> anyhow::Result<Vec<IpAddr>> {
    let s = parse_ip(start).context("Début de plage invalide")?;
    let e = if end.trim().is_empty() { s } else { parse_ip(end).context("Fin de plage invalide")? };
    for ip in [s, e] {
        if family_of(&ip) != net_family(net) {
            bail!("L'adresse {ip} n'est pas de la même famille que le pool ({net})");
        }
        if !net.contains(&ip) {
            bail!("L'adresse {ip} n'appartient pas au réseau {net}");
        }
    }
    let mut out = vec![];
    match (s, e, net) {
        (IpAddr::V4(a), IpAddr::V4(b), IpNet::V4(n)) => {
            let (a, b) = (u32::from(a), u32::from(b));
            if a > b {
                bail!("La fin de plage doit être supérieure ou égale au début");
            }
            if (b - a) as usize >= MAX_BATCH {
                bail!("Plage trop grande ({} adresses maximum)", MAX_BATCH);
            }
            let (netw, bcast) = (u32::from(n.network()), u32::from(n.broadcast()));
            for x in a..=b {
                if n.prefix_len() < 31 && (x == netw || x == bcast) {
                    continue;
                }
                let ip = IpAddr::V4(Ipv4Addr::from(x));
                if Some(ip) != gateway {
                    out.push(ip);
                }
            }
        }
        (IpAddr::V6(a), IpAddr::V6(b), IpNet::V6(_)) => {
            let (a, b) = (u128::from(a), u128::from(b));
            if a > b {
                bail!("La fin de plage doit être supérieure ou égale au début");
            }
            if b - a >= MAX_BATCH as u128 {
                bail!("Plage trop grande ({} adresses maximum)", MAX_BATCH);
            }
            for x in a..=b {
                let ip = IpAddr::V6(Ipv6Addr::from(x));
                if Some(ip) != gateway {
                    out.push(ip);
                }
            }
        }
        _ => bail!("Familles d'adresses incohérentes"),
    }
    Ok(out)
}

/// Vérifie qu'une adresse appartient au pool (famille + réseau). Renvoie la forme canonique.
#[allow(dead_code)]
pub fn validate_in_pool(pool: &IpPool, address: &str) -> anyhow::Result<String> {
    let net = parse_cidr(&pool.cidr)?;
    let ip = parse_ip(address)?;
    if family_of(&ip) != pool.family || !net.contains(&ip) {
        bail!("L'adresse {ip} n'appartient pas au réseau {net} du pool");
    }
    Ok(ip.to_string())
}

/// Deux réseaux se chevauchent-ils ?
pub fn overlaps(a: &IpNet, b: &IpNet) -> bool {
    a.contains(&b.network()) || b.contains(&a.network())
}

// ---------------------------------------------------------------------------
// Base de données
// ---------------------------------------------------------------------------

pub async fn get_pool(db: &PgPool, pool_id: i64) -> anyhow::Result<IpPool> {
    sqlx::query_as::<_, IpPool>("SELECT * FROM ip_pools WHERE id=$1")
        .bind(pool_id)
        .fetch_optional(db)
        .await?
        .ok_or_else(|| anyhow!("Pool d'IP #{pool_id} introuvable"))
}

pub async fn get_address(db: &PgPool, ip_id: i64) -> anyhow::Result<IpAddress> {
    sqlx::query_as::<_, IpAddress>("SELECT * FROM ip_addresses WHERE id=$1")
        .bind(ip_id)
        .fetch_optional(db)
        .await?
        .ok_or_else(|| anyhow!("Adresse IP #{ip_id} introuvable"))
}

async fn insert_addresses(db: &PgPool, pool_id: i64, ips: &[IpAddr]) -> anyhow::Result<u64> {
    let mut added = 0;
    for chunk in ips.chunks(INSERT_CHUNK) {
        let list: Vec<String> = chunk.iter().map(|i| i.to_string()).collect();
        added += sqlx::query(
            "INSERT INTO ip_addresses (pool_id, address) SELECT $1, a FROM unnest($2::text[]) AS a \
             ON CONFLICT (pool_id, address) DO NOTHING",
        )
        .bind(pool_id)
        .bind(&list)
        .execute(db)
        .await?
        .rows_affected();
    }
    Ok(added)
}

/// Remplit le pool avec toutes les adresses du CIDR (IPv4 : hors réseau/broadcast/passerelle ;
/// IPv6 : limité à `max` adresses). Retourne le nombre d'adresses ajoutées.
/// Les adresses déjà présentes sont ignorées. IPv4 est plafonné à `MAX_BATCH` adresses par appel.
pub async fn populate(db: &PgPool, pool_id: i64, max: usize) -> anyhow::Result<u64> {
    let pool = get_pool(db, pool_id).await?;
    let (net, gw) = validate_pool(pool.family, &pool.cidr, &pool.gateway)?;
    let limit = match net {
        IpNet::V4(_) => MAX_BATCH,
        IpNet::V6(_) => if max == 0 { DEFAULT_V6_MAX } else { max },
    };
    let hosts = pool_hosts(&net, gw, limit);
    insert_addresses(db, pool_id, &hosts).await
}

/// Ajoute la plage `start..=end` au pool. Retourne le nombre d'adresses ajoutées.
pub async fn add_range(db: &PgPool, pool_id: i64, start: &str, end: &str) -> anyhow::Result<u64> {
    let pool = get_pool(db, pool_id).await?;
    let (net, gw) = validate_pool(pool.family, &pool.cidr, &pool.gateway)?;
    let hosts = range_hosts(&net, gw, start, end)?;
    insert_addresses(db, pool_id, &hosts).await
}

/// Attribue `count` adresses libres du pool au service (verrouillage FOR UPDATE SKIP LOCKED).
/// La première adresse devient primaire si le service n'en a pas ; une MAC est générée si le
/// pool a un préfixe MAC et que l'adresse n'en a pas.
pub async fn allocate(db: &PgPool, pool_id: i64, service_id: i64, count: i32) -> anyhow::Result<Vec<IpAddress>> {
    if count <= 0 {
        return Ok(vec![]);
    }
    let mut tx = db.begin().await?;
    let pool = sqlx::query_as::<_, IpPool>("SELECT * FROM ip_pools WHERE id=$1")
        .bind(pool_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| anyhow!("Pool d'IP #{pool_id} introuvable"))?;
    let free: Vec<IpAddress> = sqlx::query_as(
        "SELECT * FROM ip_addresses WHERE pool_id=$1 AND status='free' ORDER BY id FOR UPDATE SKIP LOCKED LIMIT $2",
    )
    .bind(pool_id)
    .bind(count as i64)
    .fetch_all(&mut *tx)
    .await?;
    if free.len() < count as usize {
        tx.rollback().await.ok();
        bail!(
            "Pool épuisé : « {} » n'a que {} adresse(s) libre(s) disponible(s), {} demandée(s)",
            pool.name,
            free.len(),
            count
        );
    }
    let has_primary: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM ip_addresses WHERE service_id=$1 AND is_primary)")
            .bind(service_id)
            .fetch_one(&mut *tx)
            .await?;
    let prefix = validate_mac_prefix(&pool.mac_prefix).unwrap_or_default();
    let mut out = Vec::with_capacity(free.len());
    for (i, ip) in free.iter().enumerate() {
        let primary = !has_primary && i == 0;
        let mac = if ip.mac.is_empty() && !prefix.is_empty() { generate_mac(&prefix) } else { ip.mac.clone() };
        let row: IpAddress = sqlx::query_as(
            "UPDATE ip_addresses SET status='assigned', service_id=$2, is_primary=$3, mac=$4 WHERE id=$1 RETURNING *",
        )
        .bind(ip.id)
        .bind(service_id)
        .bind(primary)
        .bind(mac)
        .fetch_one(&mut *tx)
        .await?;
        out.push(row);
    }
    tx.commit().await?;
    Ok(out)
}

/// Libère toutes les adresses d'un service.
pub async fn release_service(db: &PgPool, service_id: i64) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE ip_addresses SET status='free', service_id=NULL, is_primary=FALSE, rdns='' WHERE service_id=$1",
    )
    .bind(service_id)
    .execute(db)
    .await?;
    Ok(())
}

/// Libère une adresse (attribuée ou réservée). Si c'était l'adresse primaire d'un service,
/// une autre adresse du service (IPv4 en priorité) devient primaire.
pub async fn release(db: &PgPool, ip_id: i64) -> anyhow::Result<()> {
    let mut tx = db.begin().await?;
    let ip: IpAddress = sqlx::query_as("SELECT * FROM ip_addresses WHERE id=$1 FOR UPDATE")
        .bind(ip_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| anyhow!("Adresse IP #{ip_id} introuvable"))?;
    sqlx::query("UPDATE ip_addresses SET status='free', service_id=NULL, is_primary=FALSE, rdns='' WHERE id=$1")
        .bind(ip_id)
        .execute(&mut *tx)
        .await?;
    if let (true, Some(sid)) = (ip.is_primary, ip.service_id) {
        sqlx::query(
            "UPDATE ip_addresses SET is_primary=TRUE WHERE id = (SELECT id FROM ip_addresses WHERE service_id=$1 \
             ORDER BY (position(':' in address) > 0), id LIMIT 1)",
        )
        .bind(sid)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Réserve une adresse libre (elle ne sera plus attribuée automatiquement).
pub async fn reserve(db: &PgPool, ip_id: i64, note: Option<&str>) -> anyhow::Result<()> {
    let r = sqlx::query(
        "UPDATE ip_addresses SET status='reserved', note=COALESCE($2, note) WHERE id=$1 AND status='free'",
    )
    .bind(ip_id)
    .bind(note)
    .execute(db)
    .await?;
    if r.rows_affected() == 0 {
        bail!("Seule une adresse libre peut être réservée");
    }
    Ok(())
}

/// Remet une adresse réservée dans le pool libre.
pub async fn unreserve(db: &PgPool, ip_id: i64) -> anyhow::Result<()> {
    let r = sqlx::query("UPDATE ip_addresses SET status='free' WHERE id=$1 AND status='reserved'")
        .bind(ip_id)
        .execute(db)
        .await?;
    if r.rows_affected() == 0 {
        bail!("Cette adresse n'est pas réservée");
    }
    Ok(())
}

/// Attribue manuellement une adresse (libre ou réservée) à un service existant et non résilié.
pub async fn assign(db: &PgPool, ip_id: i64, service_id: i64) -> anyhow::Result<IpAddress> {
    let mut tx = db.begin().await?;
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM services WHERE id=$1")
        .bind(service_id)
        .fetch_optional(&mut *tx)
        .await?;
    match status.as_deref() {
        None => bail!("Service #{service_id} introuvable"),
        Some("terminated") | Some("cancelled") => bail!("Le service #{service_id} est résilié ou annulé"),
        _ => {}
    }
    let ip: IpAddress = sqlx::query_as("SELECT * FROM ip_addresses WHERE id=$1 FOR UPDATE")
        .bind(ip_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| anyhow!("Adresse IP #{ip_id} introuvable"))?;
    if ip.status == "assigned" {
        bail!("L'adresse {} est déjà attribuée au service #{}", ip.address, ip.service_id.unwrap_or_default());
    }
    let pool: IpPool = sqlx::query_as("SELECT * FROM ip_pools WHERE id=$1").bind(ip.pool_id).fetch_one(&mut *tx).await?;
    let has_primary: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM ip_addresses WHERE service_id=$1 AND is_primary)")
            .bind(service_id)
            .fetch_one(&mut *tx)
            .await?;
    let prefix = validate_mac_prefix(&pool.mac_prefix).unwrap_or_default();
    let mac = if ip.mac.is_empty() && !prefix.is_empty() { generate_mac(&prefix) } else { ip.mac.clone() };
    let row: IpAddress = sqlx::query_as(
        "UPDATE ip_addresses SET status='assigned', service_id=$2, is_primary=$3, mac=$4 WHERE id=$1 RETURNING *",
    )
    .bind(ip_id)
    .bind(service_id)
    .bind(!has_primary)
    .bind(mac)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(row)
}

/// Définit l'adresse comme primaire de son service (les autres ne le sont plus).
pub async fn set_primary(db: &PgPool, ip_id: i64) -> anyhow::Result<()> {
    let ip = get_address(db, ip_id).await?;
    let Some(sid) = ip.service_id else { bail!("Cette adresse n'est attribuée à aucun service") };
    let mut tx = db.begin().await?;
    sqlx::query("UPDATE ip_addresses SET is_primary=(id=$2) WHERE service_id=$1")
        .bind(sid)
        .bind(ip_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// Met à jour le reverse DNS (PTR) d'une adresse (validation FQDN ; vide = suppression).
#[allow(dead_code)] // API pour l espace client (rDNS)
pub async fn set_rdns(db: &PgPool, ip_id: i64, rdns: &str) -> anyhow::Result<()> {
    let r = validate_rdns(rdns)?;
    let n = sqlx::query("UPDATE ip_addresses SET rdns=$2 WHERE id=$1").bind(ip_id).bind(r).execute(db).await?;
    if n.rows_affected() == 0 {
        bail!("Adresse IP #{ip_id} introuvable");
    }
    Ok(())
}

/// Met à jour rDNS, MAC et note d'une adresse (édition admin).
pub async fn update_details(db: &PgPool, ip_id: i64, rdns: &str, mac: &str, note: &str) -> anyhow::Result<()> {
    let rdns = validate_rdns(rdns)?;
    let mac = validate_mac(mac)?;
    let note: String = note.trim().chars().take(500).collect();
    let n = sqlx::query("UPDATE ip_addresses SET rdns=$2, mac=$3, note=$4 WHERE id=$1")
        .bind(ip_id)
        .bind(rdns)
        .bind(mac)
        .bind(note)
        .execute(db)
        .await?;
    if n.rows_affected() == 0 {
        bail!("Adresse IP #{ip_id} introuvable");
    }
    Ok(())
}

/// Supprime une adresse du pool (refusé si elle est attribuée).
pub async fn remove(db: &PgPool, ip_id: i64) -> anyhow::Result<()> {
    let n = sqlx::query("DELETE FROM ip_addresses WHERE id=$1 AND status <> 'assigned'")
        .bind(ip_id)
        .execute(db)
        .await?;
    if n.rows_affected() == 0 {
        bail!("Impossible de supprimer une adresse attribuée (libérez-la d'abord)");
    }
    Ok(())
}

/// Supprime toutes les adresses libres d'un pool. Retourne le nombre supprimé.
pub async fn purge_free(db: &PgPool, pool_id: i64) -> anyhow::Result<u64> {
    Ok(sqlx::query("DELETE FROM ip_addresses WHERE pool_id=$1 AND status='free'")
        .bind(pool_id)
        .execute(db)
        .await?
        .rows_affected())
}

/// Statistiques d'un pool : (libres, attribuées, réservées).
pub async fn pool_stats(db: &PgPool, pool_id: i64) -> anyhow::Result<(i64, i64, i64)> {
    Ok(sqlx::query_as(
        "SELECT COUNT(*) FILTER (WHERE status='free'), COUNT(*) FILTER (WHERE status='assigned'), \
         COUNT(*) FILTER (WHERE status='reserved') FROM ip_addresses WHERE pool_id=$1",
    )
    .bind(pool_id)
    .fetch_one(db)
    .await?)
}

/// Pool de la famille donnée rattaché au serveur, ayant le plus d'adresses libres.
pub async fn pool_for_server(db: &PgPool, server_id: i64, family: i32) -> anyhow::Result<Option<IpPool>> {
    Ok(sqlx::query_as(
        "SELECT p.* FROM ip_pools p WHERE p.server_id=$1 AND p.family=$2 \
         ORDER BY (SELECT COUNT(*) FROM ip_addresses a WHERE a.pool_id=p.id AND a.status='free') DESC, p.id LIMIT 1",
    )
    .bind(server_id)
    .bind(family)
    .fetch_optional(db)
    .await?)
}

/// Adresses attribuées à un service (primaire en premier).
pub async fn for_service(db: &PgPool, service_id: i64) -> anyhow::Result<Vec<IpAddress>> {
    Ok(sqlx::query_as("SELECT * FROM ip_addresses WHERE service_id=$1 ORDER BY is_primary DESC, id")
        .bind(service_id)
        .fetch_all(db)
        .await?)
}

/// Famille d'une adresse stockée (4 ou 6).
pub fn address_family(address: &str) -> i32 {
    if address.contains(':') { 6 } else { 4 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn net(s: &str) -> IpNet {
        parse_cidr(s).unwrap()
    }
    fn ips(v: &[IpAddr]) -> Vec<String> {
        v.iter().map(|i| i.to_string()).collect()
    }

    #[test]
    fn cidr_normalise_et_valide() {
        assert_eq!(parse_cidr("203.0.113.7/24").unwrap().to_string(), "203.0.113.0/24");
        assert_eq!(parse_cidr("198.51.100.4").unwrap().to_string(), "198.51.100.4/32");
        assert!(parse_cidr("10.0.0.0/33").is_err());
        assert!(parse_cidr("n'importe quoi").is_err());
        assert!(validate_pool(6, "10.0.0.0/24", "").is_err());
        assert!(validate_pool(4, "10.0.0.0/24", "10.0.1.1").is_err());
        assert!(validate_pool(4, "10.0.0.0/24", "10.0.0.255").is_err());
        assert!(validate_pool(4, "10.0.0.0/24", "2001:db8::1").is_err());
        assert!(validate_pool(4, "10.0.0.0/4", "").is_err());
        assert!(validate_pool(4, "10.0.0.0/24", "10.0.0.1").is_ok());
        // IP failover /32 : passerelle hors réseau autorisée
        assert!(validate_pool(4, "198.51.100.4/32", "198.51.100.254").is_ok());
        assert!(validate_pool(6, "2001:db8::/64", "2001:db8::1").is_ok());
    }

    #[test]
    fn hotes_ipv4() {
        let h = pool_hosts(&net("10.0.0.0/29"), Some("10.0.0.1".parse().unwrap()), usize::MAX);
        assert_eq!(ips(&h), ["10.0.0.2", "10.0.0.3", "10.0.0.4", "10.0.0.5", "10.0.0.6"]);
        let h = pool_hosts(&net("10.0.0.0/24"), None, usize::MAX);
        assert_eq!(h.len(), 254);
        let h = pool_hosts(&net("10.0.0.0/31"), None, usize::MAX);
        assert_eq!(ips(&h), ["10.0.0.0", "10.0.0.1"]);
        let h = pool_hosts(&net("10.0.0.0/31"), Some("10.0.0.0".parse().unwrap()), usize::MAX);
        assert_eq!(ips(&h), ["10.0.0.1"]);
        let h = pool_hosts(&net("198.51.100.4/32"), Some("198.51.100.254".parse().unwrap()), usize::MAX);
        assert_eq!(ips(&h), ["198.51.100.4"]);
        let h = pool_hosts(&net("255.255.255.252/30"), None, usize::MAX);
        assert_eq!(ips(&h), ["255.255.255.253", "255.255.255.254"]);
    }

    #[test]
    fn hotes_ipv6() {
        let h = pool_hosts(&net("2001:db8::/64"), Some("2001:db8::3".parse().unwrap()), 3);
        assert_eq!(ips(&h), ["2001:db8::2", "2001:db8::4", "2001:db8::5"]);
        let h = pool_hosts(&net("2001:db8::5/128"), None, 10);
        assert_eq!(ips(&h), ["2001:db8::5"]);
        let h = pool_hosts(&net("2001:db8::/127"), None, 10);
        assert_eq!(h.len(), 2);
    }

    #[test]
    fn plages() {
        let n = net("10.0.0.0/24");
        let gw = Some("10.0.0.1".parse().unwrap());
        let h = range_hosts(&n, gw, "10.0.0.0", "10.0.0.3").unwrap();
        assert_eq!(ips(&h), ["10.0.0.2", "10.0.0.3"]);
        assert!(range_hosts(&n, gw, "10.0.0.5", "10.0.0.3").is_err());
        assert!(range_hosts(&n, gw, "10.0.1.5", "10.0.1.6").is_err());
        assert!(range_hosts(&n, gw, "2001:db8::1", "").is_err());
        assert_eq!(range_hosts(&n, gw, "10.0.0.9", "").unwrap().len(), 1);
    }

    #[test]
    fn mac_et_rdns() {
        assert_eq!(validate_mac_prefix("52-54-00").unwrap(), "52:54:00");
        assert!(validate_mac_prefix("01:00:5e").is_err());
        assert!(validate_mac_prefix("52:54:00:00:00:00").is_err());
        let m = generate_mac("52:54:00");
        assert!(m.starts_with("52:54:00:"));
        assert!(validate_mac(&m).is_ok());
        assert_eq!(validate_mac("AA:BB:CC:DD:EE:FF").unwrap(), "aa:bb:cc:dd:ee:ff");
        assert!(validate_mac("aa:bb").is_err());
        assert_eq!(validate_rdns("Srv1.Example.com.").unwrap(), "srv1.example.com");
        assert!(validate_rdns("pas valide").is_err());
        assert!(validate_rdns("-a.example.com").is_err());
        assert_eq!(validate_dns("1.1.1.1, 8.8.8.8").unwrap(), "1.1.1.1,8.8.8.8");
        assert!(validate_dns("1.1.1").is_err());
    }

    /// Test d'intégration sur la base locale :
    /// `DATABASE_URL=postgres://oxibill:oxibill@localhost/oxibill cargo test ippool -- --ignored`
    #[tokio::test]
    #[ignore]
    async fn integration_allocation() {
        let url = std::env::var("DATABASE_URL").unwrap_or_else(|_| "postgres://oxibill:oxibill@localhost/oxibill".into());
        let db = PgPool::connect(&url).await.expect("base locale");
        let tag = crate::auth::random_token(8);
        let pool_id: i64 = sqlx::query_scalar(
            "INSERT INTO ip_pools (name, family, cidr, gateway, mac_prefix) VALUES ($1, 4, '192.0.2.0/29', '192.0.2.1', '52:54:00') RETURNING id",
        )
        .bind(format!("test-{tag}"))
        .fetch_one(&db)
        .await
        .unwrap();
        let uid: i64 = sqlx::query_scalar("INSERT INTO users (email, password_hash) VALUES ($1, 'x') RETURNING id")
            .bind(format!("ippool-{tag}@test.local"))
            .fetch_one(&db)
            .await
            .unwrap();
        let sid: i64 = sqlx::query_scalar("INSERT INTO services (user_id) VALUES ($1) RETURNING id")
            .bind(uid)
            .fetch_one(&db)
            .await
            .unwrap();
        let sid2: i64 = sqlx::query_scalar("INSERT INTO services (user_id) VALUES ($1) RETURNING id")
            .bind(uid)
            .fetch_one(&db)
            .await
            .unwrap();

        assert_eq!(populate(&db, pool_id, 0).await.unwrap(), 5);
        assert_eq!(populate(&db, pool_id, 0).await.unwrap(), 0, "doublons ignorés");
        assert_eq!(pool_stats(&db, pool_id).await.unwrap(), (5, 0, 0));

        // réservation
        let first: IpAddress =
            sqlx::query_as("SELECT * FROM ip_addresses WHERE pool_id=$1 ORDER BY id LIMIT 1").bind(pool_id).fetch_one(&db).await.unwrap();
        reserve(&db, first.id, Some("routeur")).await.unwrap();
        assert!(reserve(&db, first.id, None).await.is_err());

        // allocations concurrentes : jamais la même adresse
        let (a, b) = tokio::join!(allocate(&db, pool_id, sid, 2), allocate(&db, pool_id, sid2, 2));
        let (a, b) = (a.unwrap(), b.unwrap());
        assert!(a.iter().all(|x| b.iter().all(|y| x.id != y.id)));
        assert!(a[0].is_primary && !a[1].is_primary);
        assert!(a[0].mac.starts_with("52:54:00:"));
        assert!(allocate(&db, pool_id, sid, 1).await.unwrap_err().to_string().contains("Pool épuisé"));
        assert_eq!(pool_stats(&db, pool_id).await.unwrap(), (0, 4, 1));

        // libération de la primaire : promotion de l'autre
        release(&db, a[0].id).await.unwrap();
        let left = for_service(&db, sid).await.unwrap();
        assert_eq!(left.len(), 1);
        assert!(left[0].is_primary);

        // attribution manuelle d'une réservée
        let r = assign(&db, first.id, sid2).await.unwrap();
        assert_eq!(r.status, "assigned");
        assert!(!r.is_primary);
        set_rdns(&db, r.id, "mail.example.com").await.unwrap();

        release_service(&db, sid2).await.unwrap();
        let after = get_address(&db, r.id).await.unwrap();
        assert_eq!((after.status.as_str(), after.rdns.as_str(), after.service_id), ("free", "", None));

        assert_eq!(add_range(&db, pool_id, "192.0.2.2", "192.0.2.7").await.unwrap(), 0);
        assert!(add_range(&db, pool_id, "192.0.3.2", "").await.is_err());

        sqlx::query("DELETE FROM ip_pools WHERE id=$1").bind(pool_id).execute(&db).await.unwrap();
        sqlx::query("DELETE FROM users WHERE id=$1").bind(uid).execute(&db).await.unwrap();
    }
}

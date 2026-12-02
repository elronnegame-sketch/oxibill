# Oxibill

**Oxibill** est un espace client, un outil de facturation et un moteur de provisioning pour hébergeurs.
Il est écrit en **Rust** et s'inspire de Paymenter. Un seul binaire suffit, avec une base PostgreSQL.
Il pilote **Proxmox VE**, **Virtualizor**, **Pterodactyl** et **FeatherPanel**, et gère vos **pools d'IP**.

> Stack : Rust · Axum · SQLx (PostgreSQL) · Tera. Rendu côté serveur, JavaScript vanilla, aucune étape de build front.
> Licence : AGPL-3.0.

---

## Sommaire

- [Fonctionnalités](#fonctionnalités)
- [Captures d'écran](#captures-décran)
- [Installation rapide (une ligne)](#installation-rapide-une-ligne)
- [Installation manuelle avec Docker](#installation-manuelle-avec-docker)
- [Installation sans Docker (systemd)](#installation-sans-docker-systemd)
- [Configuration des panels](#configuration-des-panels)
  - [Proxmox VE](#proxmox-ve)
  - [Virtualizor](#virtualizor)
  - [Pterodactyl](#pterodactyl)
  - [FeatherPanel](#featherpanel)
- [Pools d'IP](#pools-dip)
- [Paiements : Stripe et PayPal](#paiements--stripe-et-paypal)
- [Thème et création de thèmes](#thème-et-création-de-thèmes)
- [Mise à jour et sauvegardes](#mise-à-jour-et-sauvegardes)
- [Développement local](#développement-local)
- [Licence](#licence)

---

## Fonctionnalités

**Espace client**
- Boutique par catégories, prix par cycle (mensuel → biennal, paiement unique), frais d'installation, stock.
- Options configurables (RAM, cœurs, IP supplémentaires…), choix du système d'exploitation ou de l'egg, coupons.
- Gestion des services : démarrer, arrêter et redémarrer ; console **noVNC** (VPS) ou **terminal** (serveurs de jeux) ; réinstallation, statistiques, gestionnaire de fichiers, sauvegardes, rDNS, changement de mot de passe.
- Factures (paiement par Stripe, PayPal, virement ou crédit du compte), ajout de crédit, tickets de support, authentification à deux facteurs (2FA, TOTP).

**Facturation**
- Commandes, factures et TVA, numérotation configurable, renouvellements automatiques.
- Relances, suspension puis résiliation automatiques des impayés (délais réglables).
- Webhooks Stripe et PayPal idempotents, crédit client, journal des transactions.

**Administration**
- Tableau de bord : CA du mois, MRR, impayés, graphique sur 12 mois, commandes en attente, services en échec.
- Clients : fiche complète, notes internes, crédit, verrouillage, réinitialisation 2FA et mot de passe, connexion en tant que le client (journalisée).
- Serveurs et panels : test de connexion, synchronisation des templates d'OS et des eggs.
- Catalogue : produits, champs de module générés automatiquement, options, duplication.
- Services : provisionner, suspendre, réactiver, résilier, réinstaller, appliquer l'offre, édition manuelle.
- Pools d'IP IPv4 et IPv6, thème et éditeur de templates, pages CMS, annonces, modèles d'e-mails, journal d'activité.

**Déploiement**
- Image Docker multi-architecture (amd64/arm64) publiée sur GHCR.
- Installateur en une ligne avec HTTPS automatique (Caddy + Let's Encrypt).

## Captures d'écran

*À venir.*

---

## Installation rapide (une ligne)

Prérequis :
- un serveur **Debian 11/12/13** ou **Ubuntu 22.04/24.04** (amd64 ou arm64), avec un accès root ;
- **facultatif** : un nom de domaine dont l'enregistrement **A** (et éventuellement AAAA) pointe vers ce serveur ;
- le port **80** libre (et **443** avec un domaine).

**Pas encore de nom de domaine ?** Laissez la question du domaine vide : Oxibill est installé sur
`http://IP-du-serveur` (HTTP, sans certificat). Vous ajouterez le domaine plus tard avec le choix 3
du menu, qui active le HTTPS automatiquement, sans réinstaller ni perdre de données. Le mode sans domaine
convient aux tests : les paiements Stripe/PayPal et les cookies sécurisés demandent en pratique un domaine en HTTPS.

```bash
bash <(curl -fsSL https://raw.githubusercontent.com/elronnegame-sketch/oxibill/main/install.sh)
```

Le script affiche un menu :

| Choix | Action |
|---|---|
| 1 | **Installer** : installe Docker et le plugin Compose si besoin, demande le domaine (facultatif), l'e-mail Let's Encrypt et le compte administrateur, génère `APP_KEY` et le mot de passe PostgreSQL, écrit `/opt/oxibill/{.env,docker-compose.yml,Caddyfile}`, démarre les conteneurs puis crée l'administrateur |
| 2 | **Mettre à jour** : sauvegarde la base, télécharge la nouvelle image et redémarre ; termine aussi une installation interrompue (crée l'administrateur s'il manque) |
| 3 | **Configurer le nom de domaine** : ajoute un domaine (HTTPS automatique), en change, ou revient à l'accès par IP |
| 4 | **Sauvegarder** : crée `/opt/oxibill/backups/oxibill-AAAAMMJJ-HHMMSS.sql.gz` (base) et `oxibill-files-….tar.gz` (fichiers envoyés, templates personnalisés) ; les 14 dernières de chaque sont conservées |
| 5 | **Désinstaller** : avec ou sans suppression des données (la suppression demande de taper `OUI`, ou `OXIBILL_PURGE=1`) |

**Mode non interactif** (provisioning automatisé, Ansible…) :

```bash
curl -fsSLo install.sh https://raw.githubusercontent.com/elronnegame-sketch/oxibill/main/install.sh
OXIBILL_ACTION=install \
OXIBILL_DOMAIN=billing.example.com \
OXIBILL_LE_EMAIL=admin@example.com \
OXIBILL_ADMIN_EMAIL=admin@example.com \
OXIBILL_ADMIN_PASSWORD='un-mot-de-passe-solide' \
bash install.sh

# Sans domaine (site sur http://IP) :
OXIBILL_ACTION=install OXIBILL_NO_DOMAIN=1 \
OXIBILL_ADMIN_EMAIL=admin@example.com OXIBILL_ADMIN_PASSWORD='un-mot-de-passe-solide' \
bash install.sh

# Ajouter le domaine plus tard :
OXIBILL_ACTION=domain OXIBILL_DOMAIN=billing.example.com OXIBILL_LE_EMAIL=admin@example.com bash install.sh
```

Autres variables : `OXIBILL_REPO` (dépôt de l'image, `elronnegame-sketch/oxibill` par défaut), `OXIBILL_TAG` (`latest` ;
à la mise à jour, remplace le tag du `.env`), `OXIBILL_DIR` (`/opt/oxibill`), `OXIBILL_PURGE=1` (désinstallation avec
suppression des données), `OXIBILL_YES=1` (répond oui aux confirmations, **jamais** à la suppression des données),
`OXIBILL_SKIP_PORT_CHECK=1`, `OXIBILL_PUBLIC_IP` (IP à utiliser sans domaine, détectée sinon), `OXIBILL_WAIT` (attente
maximale du démarrage, 180 s), `OXIBILL_SKIP_BACKUP=1` (mise à jour sans sauvegarde préalable).

En mode non interactif, un domaine dont le DNS ne pointe pas encore vers le serveur ne bloque pas l'installation
(avertissement seulement : Caddy obtient le certificat dès que le DNS est à jour).

**En cas d'échec au démarrage**, le script affiche l'état des conteneurs et la fin du journal d'Oxibill (il détecte
tout de suite un conteneur qui redémarre en boucle). Une fois le problème corrigé, relancez le script et choisissez
« Mettre à jour » : la configuration (`APP_KEY`, mot de passe PostgreSQL) est conservée et l'administrateur est créé
s'il n'existe pas encore. Si vous avez supprimé `/opt/oxibill` sans désinstaller, l'installation refuse de réutiliser
l'ancienne base (mot de passe différent) : restaurez l'ancien `.env`, ou relancez avec `OXIBILL_PURGE=1`.

> **Sauvegardez le fichier `/opt/oxibill/.env`.** Sa clé `APP_KEY` chiffre les mots de passe des services.
> Si vous la perdez, ces mots de passe ne peuvent plus être déchiffrés.

---

## Installation manuelle avec Docker

```bash
git clone https://github.com/elronnegame-sketch/oxibill.git && cd oxibill
cp .env.example .env              # renseignez OXIBILL_REPO (minuscules), OXIBILL_DOMAIN, ACME_EMAIL, APP_URL, APP_KEY, POSTGRES_PASSWORD
cp Caddyfile.example Caddyfile
sed -i "s/^APP_KEY=.*/APP_KEY=$(openssl rand -hex 32)/" .env
sed -i "s/^POSTGRES_PASSWORD=.*/POSTGRES_PASSWORD=$(openssl rand -hex 16)/" .env

docker compose pull               # ou : docker compose build
docker compose up -d
docker compose exec oxibill oxibill create-admin admin@example.com 'MotDePasse'
```

Services :
- `oxibill` : l'application, sur le port 8080 interne ;
- `postgres` : PostgreSQL 16 ;
- `caddy` : reverse proxy, avec certificat HTTPS automatique et relais WebSocket des consoles.

Volumes : `pgdata`, `uploads` (logos et fichiers envoyés), `overrides` (templates modifiés depuis l'admin), `caddy_data`.

Pour compiler l'image vous-même : `docker build -t oxibill .`.

---

## Installation sans Docker (systemd)

Prérequis : Rust stable (via [rustup](https://rustup.rs)) et PostgreSQL 14 ou plus récent.

```bash
# 1. Base de données
sudo -u postgres psql -c "CREATE USER oxibill WITH PASSWORD 'motdepasse';"
sudo -u postgres psql -c "CREATE DATABASE oxibill OWNER oxibill;"

# 2. Compilation
git clone https://github.com/elronnegame-sketch/oxibill.git && cd oxibill
cargo build --release

# 3. Installation dans /opt/oxibill
sudo useradd --system --home /opt/oxibill --shell /usr/sbin/nologin oxibill
sudo mkdir -p /opt/oxibill/uploads /opt/oxibill/themes/_overrides
sudo cp target/release/oxibill /opt/oxibill/
sudo cp -r templates static themes migrations /opt/oxibill/
sudo cp .env.example /opt/oxibill/.env     # DATABASE_URL, BIND=127.0.0.1:8080, APP_URL, APP_KEY
sudo chown -R oxibill:oxibill /opt/oxibill && sudo chmod 600 /opt/oxibill/.env

# 4. Service systemd
sudo cp install/oxibill.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now oxibill
sudo -u oxibill sh -c 'cd /opt/oxibill && set -a && . ./.env && ./oxibill create-admin admin@example.com MotDePasse'
```

Placez ensuite un reverse proxy HTTPS devant `127.0.0.1:8080`, par exemple Caddy (`reverse_proxy 127.0.0.1:8080`) ou Nginx.
Avec Nginx, pensez aux en-têtes `Upgrade` et `Connection` pour les consoles WebSocket.
Les migrations SQL sont appliquées automatiquement au démarrage (`oxibill migrate` les applique sans démarrer le serveur).

Variables d'environnement :

| Variable | Défaut | Rôle |
|---|---|---|
| `DATABASE_URL` | — (obligatoire) | `postgres://user:pass@hôte/base` |
| `BIND` | `0.0.0.0:8080` | adresse d'écoute |
| `APP_URL` | `http://localhost:8080` | URL publique (callbacks, e-mails ; `https` ⇒ cookies Secure) |
| `APP_KEY` | *(à changer)* | clé de chiffrement des secrets, 32 caractères minimum |
| `TEMPLATES_DIR`, `THEMES_DIR`, `STATIC_DIR`, `UPLOADS_DIR` | `templates`, `themes`, `static`, `uploads` | chemins |
| `RUST_LOG` | `oxibill=info,…` | niveau de journalisation |

---

## Configuration des panels

Tout se passe dans **Admin → Serveurs & panels → Ajouter**. Les libellés des champs s'adaptent au type de serveur.
Les secrets ne sont jamais réaffichés : un champ laissé vide conserve la valeur enregistrée.
Après l'enregistrement, utilisez **Tester la connexion**, puis **Synchroniser les templates**.
Choisissez ensuite les templates visibles par les clients, avec leur nom, leur famille et leur ordre.

### Proxmox VE

1. **Créez un utilisateur et un jeton API.** Dans *Datacenter → Permissions → Users*, créez `oxibill@pve`.
   Puis, dans *API Tokens*, ajoutez un jeton (par exemple `billing`). Décochez « Privilege Separation »,
   ou attribuez les droits au jeton lui-même.
2. **Créez un rôle** (*Permissions → Roles*), par exemple `OxibillRole`, avec les privilèges suivants :

   ```
   VM.Allocate VM.Clone VM.Config.CDROM VM.Config.CPU VM.Config.Cloudinit VM.Config.Disk
   VM.Config.HWType VM.Config.Memory VM.Config.Network VM.Config.Options VM.PowerMgmt
   VM.Console VM.Audit Datastore.AllocateSpace Datastore.Audit Sys.Audit SDN.Use
   ```

   En ligne de commande :

   ```bash
   pveum role add OxibillRole -privs "VM.Allocate VM.Clone VM.Config.CDROM VM.Config.CPU VM.Config.Cloudinit VM.Config.Disk VM.Config.HWType VM.Config.Memory VM.Config.Network VM.Config.Options VM.PowerMgmt VM.Console VM.Audit Datastore.AllocateSpace Datastore.Audit Sys.Audit SDN.Use"
   pveum user add oxibill@pve
   pveum aclmod / -user oxibill@pve -role OxibillRole
   pveum user token add oxibill@pve billing --privsep 0
   ```

   Les sauvegardes demandent en plus `VM.Backup` et `Datastore.AllocateTemplate` sur le stockage de sauvegarde.
3. Dans Oxibill, renseignez :
   - **ID du jeton** : `oxibill@pve!billing` ;
   - **Secret du jeton** : l'UUID affiché une seule fois à la création ;
   - **Hôte** et **port** (`8006`).

   Décochez « Vérifier le certificat TLS » si Proxmox utilise encore son certificat auto-signé.
4. Options du serveur : node par défaut, stockage, bridge (`vmbr0`), début de la plage de VMID, stockage des templates LXC, domaine DNS.
5. **Template cloud-init (QEMU)**. Créez une VM modèle par système, par exemple Debian 12 :

   ```bash
   wget https://cloud.debian.org/images/cloud/bookworm/latest/debian-12-genericcloud-amd64.qcow2
   qm create 9000 --name debian-12 --memory 1024 --net0 virtio,bridge=vmbr0 --agent enabled=1
   qm importdisk 9000 debian-12-genericcloud-amd64.qcow2 local-lvm
   qm set 9000 --scsihw virtio-scsi-pci --scsi0 local-lvm:vm-9000-disk-0 \
     --ide2 local-lvm:cloudinit --boot order=scsi0 --serial0 socket --vga serial0
   qm template 9000
   ```

   Lancez ensuite **Synchroniser les templates** : la VM 9000 apparaît dans la liste. Oxibill la clone, puis injecte
   le mot de passe, les clés SSH, le nom d'hôte et les IP du pool via cloud-init. Il redimensionne aussi le disque selon l'offre.
6. Dans le produit, choisissez le module **Proxmox VE** et renseignez :
   - le type (QEMU ou LXC), les cœurs, la mémoire, le disque ;
   - les options : cloud-init, QEMU Guest Agent, démarrage automatique…

   Choisissez enfin les pools d'IP dans l'onglet *Réseau*.

### Virtualizor

1. Dans le panel admin Virtualizor : *Configuration → Server Info / API Credentials*, générez une **clé API** et un **mot de passe API**.
2. Dans Oxibill, renseignez :
   - **Hôte** : l'adresse du master, **port** `4085` ;
   - **Clé API** et **Mot de passe API** ;
   - les options : virtualisation par défaut (KVM, OpenVZ…), serveur ou groupe (serid / sgid), plan par défaut, mode console.
3. **Synchroniser les templates** importe les OS disponibles (osid).

### Pterodactyl

Deux clés sont nécessaires :

| Clé | Où la créer | Usage |
|---|---|---|
| **Clé Application** `ptla_…` | *Administration → Application API*, avec lecture et écriture sur Users, Servers, Nodes, Allocations, Locations, Nests, Eggs | création, suspension et suppression des serveurs et des comptes |
| **Clé Client admin** `ptlc_…` | *Compte → API Credentials* d'un **administrateur** | console WebSocket, alimentation, fichiers, sauvegardes, commandes |

Options du serveur : location(s) de déploiement et nest par défaut.
Options du produit : nest, egg, mémoire, swap, disque, I/O, CPU, threads, bases de données, allocations, sauvegardes, ainsi que l'image Docker et la commande de démarrage (en remplacement de celles de l'egg).
La synchronisation importe les **eggs**, qui peuvent ensuite être proposés au client à la commande.

### FeatherPanel

1. Dans FeatherPanel : *Administration → API Keys*, créez une **clé API admin**.
2. Dans Oxibill, renseignez :
   - l'**hôte** du panel et la **Clé API admin** ;
   - la **Clé API client** (optionnelle), utilisée pour la console et les fichiers si besoin ;
   - l'**URL publique du panel**.
3. La synchronisation importe les *spells* (équivalent des eggs).

---

## Pools d'IP

*Admin → Pools d'IP* : créez un pool par réseau, en IPv4 ou en IPv6. Chaque pool comprend :
- le CIDR, la passerelle et les DNS ;
- le bridge, le VLAN et un préfixe MAC éventuel ;
- un serveur de rattachement (optionnel).

Les adresses sont générées automatiquement. Pour un pool IPv6, le nombre d'adresses est limité.
Vous pouvez réserver une adresse ou renseigner son rDNS.

Dans chaque produit, onglet **Réseau**, choisissez le pool IPv4 et/ou IPv6 et le nombre d'adresses.
À la création d'un service, les adresses libres sont attribuées de façon atomique ; la première est l'adresse principale.
Elles sont injectées par cloud-init ou par le panel, puis libérées à la résiliation.

---

## Paiements : Stripe et PayPal

*Admin → Paramètres → Paiements* :

**Stripe**
1. Renseignez la clé publiable `pk_…` et la clé secrète `sk_…`. Une clé restreinte `rk_…` convient aussi.
2. Dans le tableau de bord Stripe, sous *Développeurs → Webhooks*, ajoutez un endpoint :
   - URL : `https://VOTRE-DOMAINE/webhooks/stripe` ;
   - événements : `checkout.session.completed` et `checkout.session.async_payment_succeeded`.
3. Copiez le **secret de signature** `whsec_…` dans Oxibill.

**PayPal**
1. Sur [developer.paypal.com](https://developer.paypal.com), créez une application REST. Récupérez son **Client ID** et son **Secret**.
2. Cochez *Sandbox* pour vos tests.
3. Facultatif : déclarez le webhook `https://VOTRE-DOMAINE/webhooks/paypal` (événement `PAYMENT.CAPTURE.COMPLETED`)
   et reportez son ID dans Oxibill.

**Virement** : saisissez les instructions affichées sur la facture (IBAN, BIC, référence). Marquez ensuite les factures payées depuis l'admin.

**Crédit du compte** : réglez les montants minimum et maximum d'un ajout.

Configurez enfin le **SMTP** dans l'onglet *E-mail* et vérifiez-le avec le bouton **Envoyer un e-mail de test**.

---

## Thème et création de thèmes

*Admin → Thème* permet de régler :
- les couleurs et les modes clair et sombre ;
- la police, l'arrondi, le logo et le favicon ;
- la disposition : barre latérale, barre supérieure ou compacte ;
- les textes de l'accueil, ainsi que le CSS, le JS et le `<head>` personnalisés.

L'**éditeur de templates** enregistre vos modifications dans `themes/_overrides/`. Elles sont prioritaires et conservées lors des mises à jour.

Pour **créer un thème** :
1. Créez un dossier `themes/mon-theme/` avec un `theme.json` (nom, description, couleurs recommandées).
2. Ajoutez un sous-dossier `templates/` et copiez-y **uniquement** les fichiers à remplacer, en gardant leur chemin relatif.
   Par exemple, `templates/site/home.html` remplace la page d'accueil.
3. Activez le thème dans l'administration : il est rechargé à chaud.

Les blocs Tera, les classes CSS et les filtres disponibles sont décrits dans [`themes/README.md`](themes/README.md) et [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md).
Deux thèmes servent d'exemples : `aurora` et `neon`.

Avec Docker, pour installer un thème, montez-le dans le conteneur. Par exemple, dans `docker-compose.override.yml` :
`./themes/mon-theme:/app/themes/mon-theme:ro`.

---

## Mise à jour et sauvegardes

Avec l'installateur :

```bash
bash <(curl -fsSL https://raw.githubusercontent.com/elronnegame-sketch/oxibill/main/install.sh)   # choix 2 (choix 3 : domaine)
# ou
OXIBILL_ACTION=update bash install.sh
```

Manuellement : `cd /opt/oxibill && docker compose pull && docker compose up -d`.
Les migrations s'appliquent au démarrage. Pour figer une version : `OXIBILL_TAG=1.2.0 OXIBILL_ACTION=update bash install.sh`
(ou `OXIBILL_TAG=1.2.0` dans `.env`). Tags publiés : `latest` (branche `main`), `sha-xxxxxxx`, et `1.2.0` / `1.2`
pour chaque tag git `v1.2.0`.

Pour sauvegarder la base et les fichiers : `OXIBILL_ACTION=backup bash install.sh`, ou bien :

```bash
docker compose exec -T postgres pg_dump -U oxibill oxibill | gzip > oxibill.sql.gz
gunzip -c oxibill.sql.gz | docker compose exec -T postgres psql -U oxibill -d oxibill   # restauration
```

Pensez aussi à sauvegarder `.env` (qui contient `APP_KEY`) et les volumes `uploads` et `overrides`.

---

## Développement local

```bash
# PostgreSQL local
docker run -d --name oxibill-pg -e POSTGRES_USER=oxibill -e POSTGRES_PASSWORD=oxibill -e POSTGRES_DB=oxibill -p 5432:5432 postgres:16-alpine

cat > .env <<'EOF'
DATABASE_URL=postgres://oxibill:oxibill@localhost/oxibill
APP_URL=http://localhost:8080
APP_KEY=dev-key-dev-key-dev-key-dev-key-0123
BIND=127.0.0.1:8080
EOF

cargo run -- create-admin admin@test.local admin1234
cargo run                                    # http://localhost:8080 — admin sur /admin
```

- Les templates (`templates/`) sont lus au démarrage : relancez après une modification, ou utilisez `cargo watch -x run`.
- Les requêtes SQL sont dynamiques : la compilation n'a pas besoin de base de données.
- Conventions de code : voir [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md).
- Intégration continue : `cargo fmt --check`, `cargo check` et `cargo test` sur chaque PR.
  L'image Docker (amd64 et arm64) est publiée sur `ghcr.io/elronnegame-sketch/oxibill` à chaque push sur `main` et à chaque tag `v*`.

---

## Licence

Oxibill est distribué sous licence **GNU AGPL-3.0**, voir [`LICENSE`](LICENSE).
Si vous proposez une version modifiée d'Oxibill comme service en ligne, vous devez en publier le code source.

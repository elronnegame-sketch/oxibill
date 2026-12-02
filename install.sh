#!/usr/bin/env bash
# =============================================================================
#  Oxibill — installateur (Debian 11/12, Ubuntu 22.04/24.04)
#
#  Installation en une ligne :
#    bash <(curl -sSL https://raw.githubusercontent.com/elronnegame-sketch/oxibill/main/install.sh)
#
#  Mode non interactif (exemple) :
#    OXIBILL_ACTION=install OXIBILL_DOMAIN=billing.example.com \
#    OXIBILL_LE_EMAIL=admin@example.com OXIBILL_ADMIN_EMAIL=admin@example.com \
#    OXIBILL_ADMIN_PASSWORD='MotDePasseSolide' bash install.sh
#
#  Sans nom de domaine (site sur http://IP-du-serveur, domaine ajoutable plus tard) :
#    OXIBILL_ACTION=install OXIBILL_NO_DOMAIN=1 OXIBILL_ADMIN_EMAIL=admin@example.com \
#    OXIBILL_ADMIN_PASSWORD='MotDePasseSolide' bash install.sh
#
#  Variables reconnues :
#    OXIBILL_REPO            dépôt GitHub « owner/nom » (image ghcr.io/<repo>, URL raw)
#    OXIBILL_TAG             tag de l'image (défaut : latest)
#    OXIBILL_DIR             dossier d'installation (défaut : /opt/oxibill)
#    OXIBILL_ACTION          install | update | domain | backup | uninstall (=> pas de menu)
#    OXIBILL_DOMAIN          domaine public (ex : billing.example.com) — facultatif
#    OXIBILL_NO_DOMAIN=1     installer sans domaine : site en HTTP sur l'IP du serveur
#    OXIBILL_PUBLIC_IP       IP publique à utiliser sans domaine (défaut : détectée)
#    OXIBILL_LE_EMAIL        e-mail Let's Encrypt (seulement avec un domaine)
#    OXIBILL_ADMIN_EMAIL     e-mail du premier administrateur
#    OXIBILL_ADMIN_PASSWORD  mot de passe du premier administrateur (10 caractères min.)
#    OXIBILL_PURGE=1         désinstallation : supprime aussi les données (base, fichiers)
#    OXIBILL_SKIP_PORT_CHECK=1  ne pas vérifier que 80/443 sont libres
#    OXIBILL_YES=1           répond « oui » aux confirmations
# =============================================================================
set -Eeuo pipefail

OXIBILL_REPO="${OXIBILL_REPO:-elronnegame-sketch/oxibill}"
OXIBILL_TAG="${OXIBILL_TAG:-latest}"
OXIBILL_DIR="${OXIBILL_DIR:-/opt/oxibill}"
OXIBILL_IMAGE="ghcr.io/${OXIBILL_REPO,,}"
RAW_URL="https://raw.githubusercontent.com/${OXIBILL_REPO}/main"

# ----------------------------------------------------------------- affichage
if [[ -t 1 ]]; then
  C_RESET=$'\e[0m'; C_BOLD=$'\e[1m'; C_RED=$'\e[31m'; C_GREEN=$'\e[32m'; C_YELLOW=$'\e[33m'; C_BLUE=$'\e[34m'; C_CYAN=$'\e[36m'
else
  C_RESET=""; C_BOLD=""; C_RED=""; C_GREEN=""; C_YELLOW=""; C_BLUE=""; C_CYAN=""
fi
info()  { printf '%s[i]%s %s\n' "$C_BLUE" "$C_RESET" "$*"; }
ok()    { printf '%s[✓]%s %s\n' "$C_GREEN" "$C_RESET" "$*"; }
warn()  { printf '%s[!]%s %s\n' "$C_YELLOW" "$C_RESET" "$*" >&2; }
die()   { printf '%s[✗]%s %s\n' "$C_RED" "$C_RESET" "$*" >&2; exit 1; }
trap 'die "Erreur inattendue ligne $LINENO (commande : $BASH_COMMAND)."' ERR

banner() {
  printf '%s%s' "$C_CYAN" "$C_BOLD"
  cat <<'EOF'
   ___       _ _     _ _ _
  / _ \__  _(_) |__ (_) | |
 | | | \ \/ / | '_ \| | | |
 | |_| |>  <| | |_) | | | |
  \___//_/\_\_|_.__/|_|_|_|
EOF
  printf '%s' "$C_RESET"
  printf '  Espace client · Facturation · Provisioning\n'
  printf '  Image : %s:%s — dossier : %s\n\n' "$OXIBILL_IMAGE" "$OXIBILL_TAG" "$OXIBILL_DIR"
}

# Lecture interactive (fonctionne aussi via « curl | bash » grâce à /dev/tty).
TTY=/dev/tty
has_tty() { [[ -r $TTY && -w $TTY ]] && { : <"$TTY"; } 2>/dev/null; }
ask() { # ask VAR "Question" [défaut]
  local __var=$1 __q=$2 __def=${3:-} __ans
  if [[ -n ${!__var:-} ]]; then return; fi
  has_tty || die "Valeur requise : $__var (mode non interactif)."
  if [[ -n $__def ]]; then read -r -p "$__q [$__def] : " __ans <"$TTY"; else read -r -p "$__q : " __ans <"$TTY"; fi
  printf -v "$__var" '%s' "${__ans:-$__def}"
}
ask_secret() { # ask_secret VAR "Question"
  local __var=$1 __q=$2 __a __b
  if [[ -n ${!__var:-} ]]; then return; fi
  has_tty || die "Valeur requise : $__var (mode non interactif)."
  while true; do
    read -r -s -p "$__q : " __a <"$TTY"; echo
    read -r -s -p "Confirmez : " __b <"$TTY"; echo
    [[ $__a == "$__b" ]] && break
    warn "Les deux saisies ne correspondent pas."
  done
  printf -v "$__var" '%s' "$__a"
}
confirm() { # confirm "Question" -> 0 si oui
  [[ ${OXIBILL_YES:-0} == 1 ]] && return 0
  has_tty || return 1
  local a; read -r -p "$1 [o/N] : " a <"$TTY"
  [[ $a =~ ^[oOyY]$ ]]
}
rand() { # rand LONGUEUR -> chaîne alphanumérique
  local n=$1
  if command -v openssl >/dev/null; then openssl rand -base64 $((n * 2)) | tr -dc 'A-Za-z0-9' | head -c "$n"
  else tr -dc 'A-Za-z0-9' </dev/urandom | head -c "$n"; fi
}

# ----------------------------------------------------------------- vérifications
check_root() { [[ $EUID -eq 0 ]] || die "Ce script doit être exécuté en root (sudo -i)."; }

check_os() {
  [[ -r /etc/os-release ]] || die "Système non reconnu (/etc/os-release absent)."
  # shellcheck disable=SC1091
  . /etc/os-release
  case "${ID}:${VERSION_ID}" in
    debian:11|debian:12|ubuntu:22.04|ubuntu:24.04) ok "Système supporté : ${PRETTY_NAME}" ;;
    debian:*|ubuntu:*) warn "Version non testée : ${PRETTY_NAME}. Poursuite à vos risques."
                       confirm "Continuer quand même ?" || exit 1 ;;
    *) die "Système non supporté : ${PRETTY_NAME:-inconnu} (Debian 11/12 ou Ubuntu 22.04/24.04 requis)." ;;
  esac
  case "$(uname -m)" in
    x86_64|aarch64|arm64) ;;
    *) die "Architecture non supportée : $(uname -m) (amd64 ou arm64 requis)." ;;
  esac
}

check_ports() { # check_ports PORT...
  [[ ${OXIBILL_SKIP_PORT_CHECK:-0} == 1 ]] && return
  command -v ss >/dev/null || apt-get install -y -qq iproute2 >/dev/null
  local busy=()
  for p in "$@"; do
    if ss -H -ltn "sport = :$p" 2>/dev/null | grep -q .; then busy+=("$p"); fi
  done
  if ((${#busy[@]})); then
    # Ports déjà pris par notre propre Caddy : c'est une réinstallation, pas un conflit.
    if docker ps --format '{{.Names}}' 2>/dev/null | grep -q '^oxibill-caddy'; then return; fi
    die "Port(s) ${busy[*]} déjà utilisé(s) (Apache, Nginx… ?). Libérez-les : Caddy doit pouvoir les écouter."
  fi
  ok "Port(s) $* libre(s)"
}

install_docker() {
  apt-get update -qq
  apt-get install -y -qq ca-certificates curl openssl iproute2 >/dev/null
  if ! command -v docker >/dev/null; then
    info "Installation de Docker (script officiel get.docker.com)…"
    curl -fsSL https://get.docker.com | sh
  else
    ok "Docker présent : $(docker --version)"
  fi
  if ! docker compose version >/dev/null 2>&1; then
    info "Installation du plugin docker compose…"
    apt-get install -y -qq docker-compose-plugin >/dev/null || die "Impossible d'installer docker-compose-plugin."
  fi
  systemctl enable --now docker >/dev/null 2>&1 || true
  ok "Docker Compose : $(docker compose version --short)"
}

dc() { (cd "$OXIBILL_DIR" && docker compose "$@"); }

# ----------------------------------------------------------------- fichiers
write_compose() {
  cat >"$OXIBILL_DIR/docker-compose.yml" <<'EOF'
# Généré par install.sh — régénéré à chaque mise à jour (modifiez plutôt docker-compose.override.yml).
name: oxibill

services:
  oxibill:
    image: ghcr.io/${OXIBILL_REPO}:${OXIBILL_TAG:-latest}
    restart: unless-stopped
    env_file: .env
    environment:
      DATABASE_URL: postgres://oxibill:${POSTGRES_PASSWORD}@postgres:5432/oxibill
      BIND: 0.0.0.0:8080
    depends_on:
      postgres:
        condition: service_healthy
    volumes:
      - uploads:/app/uploads
      - overrides:/app/themes/_overrides
    expose:
      - "8080"
    networks: [internal]

  postgres:
    image: postgres:16-alpine
    restart: unless-stopped
    environment:
      POSTGRES_DB: oxibill
      POSTGRES_USER: oxibill
      POSTGRES_PASSWORD: ${POSTGRES_PASSWORD}
    volumes:
      - pgdata:/var/lib/postgresql/data
    healthcheck:
      test: ["CMD-SHELL", "pg_isready -U oxibill -d oxibill"]
      interval: 10s
      timeout: 5s
      retries: 10
    networks: [internal]

  caddy:
    image: caddy:2
    restart: unless-stopped
    depends_on:
      - oxibill
    ports:
      - "80:80"
__HTTPS_PORTS__
    volumes:
      - ./Caddyfile:/etc/caddy/Caddyfile:ro
      - caddy_data:/data
      - caddy_config:/config
    networks: [internal]

volumes:
  pgdata:
  uploads:
  overrides:
  caddy_data:
  caddy_config:

networks:
  internal:
EOF
  # Ports 443 uniquement quand un domaine est configuré (HTTPS automatique).
  if [[ -n ${DOMAIN:-} ]]; then
    sed -i 's|^__HTTPS_PORTS__$|      - "443:443"\n      - "443:443/udp"|' "$OXIBILL_DIR/docker-compose.yml"
  else
    sed -i '/^__HTTPS_PORTS__$/d' "$OXIBILL_DIR/docker-compose.yml"
  fi
}

write_caddyfile() {
  if [[ -z ${DOMAIN:-} ]]; then
    # Sans domaine : HTTP simple sur le port 80, toutes adresses (accès par http://IP).
    cat >"$OXIBILL_DIR/Caddyfile" <<EOF
# Généré par install.sh — mode sans domaine (HTTP sur l'IP du serveur).
# Pour passer en HTTPS avec un domaine : relancez install.sh et choisissez « Configurer le nom de domaine ».
{
	auto_https off
}

:80 {
	encode zstd gzip
	@static path /static/*
	header @static Cache-Control "public, max-age=604800"
	header {
		X-Content-Type-Options "nosniff"
		Referrer-Policy "strict-origin-when-cross-origin"
		-Server
	}
	reverse_proxy oxibill:8080
}
EOF
    return
  fi
  cat >"$OXIBILL_DIR/Caddyfile" <<EOF
# Généré par install.sh
{
	email ${LE_EMAIL}
}

${DOMAIN} {
	encode zstd gzip
	@static path /static/*
	header @static Cache-Control "public, max-age=604800"
	header {
		Strict-Transport-Security "max-age=31536000; includeSubDomains"
		X-Content-Type-Options "nosniff"
		Referrer-Policy "strict-origin-when-cross-origin"
		-Server
	}
	reverse_proxy oxibill:8080
}
EOF
}

write_env() {
  umask 077
  cat >"$OXIBILL_DIR/.env" <<EOF
# Généré par install.sh le $(date -u +%Y-%m-%dT%H:%M:%SZ) — À SAUVEGARDER (APP_KEY chiffre les secrets).
OXIBILL_REPO=${OXIBILL_REPO,,}
OXIBILL_TAG=${OXIBILL_TAG}
OXIBILL_DOMAIN=${DOMAIN}
ACME_EMAIL=${LE_EMAIL:-}
PUBLIC_IP=${PUBLIC_IP:-}
APP_URL=${SITE_URL}
APP_KEY=${APP_KEY}
POSTGRES_PASSWORD=${PG_PASSWORD}
RUST_LOG=oxibill=info,tower_http=warn,sqlx=warn
EOF
  chmod 600 "$OXIBILL_DIR/.env"
}

env_get() { grep -E "^$1=" "$OXIBILL_DIR/.env" 2>/dev/null | tail -n1 | cut -d= -f2-; }
env_set() { # env_set CLÉ VALEUR (ajoute ou remplace)
  if grep -qE "^$1=" "$OXIBILL_DIR/.env"; then
    local tmp; tmp=$(mktemp); awk -v k="$1" -v v="$2" 'BEGIN{FS=OFS="="} $1==k{print k"="v; next} {print}' "$OXIBILL_DIR/.env" >"$tmp"
    cat "$tmp" >"$OXIBILL_DIR/.env"; rm -f "$tmp"
  else echo "$1=$2" >>"$OXIBILL_DIR/.env"; fi
}

detect_ip() {
  local ip
  ip=$(curl -fsS4 --max-time 5 https://api.ipify.org 2>/dev/null || true)
  [[ -n $ip ]] || ip=$(hostname -I 2>/dev/null | awk '{print $1}')
  printf '%s' "$ip"
}

# Demande le domaine (facultatif). Remplit DOMAIN, LE_EMAIL, PUBLIC_IP, SITE_URL.
ask_domain() {
  DOMAIN="${OXIBILL_DOMAIN:-}"; LE_EMAIL="${OXIBILL_LE_EMAIL:-}"; PUBLIC_IP="${OXIBILL_PUBLIC_IP:-}"
  if [[ -z $DOMAIN && ${OXIBILL_NO_DOMAIN:-0} != 1 ]]; then
    if has_tty; then
      info "Pas encore de nom de domaine ? Laissez vide : le site sera accessible sur http://IP-du-serveur"
      info "et vous pourrez ajouter un domaine plus tard (menu « Configurer le nom de domaine »)."
      read -r -p "Nom de domaine (ex : billing.example.com, vide = aucun) : " DOMAIN <"$TTY"
    else
      die "Indiquez OXIBILL_DOMAIN, ou OXIBILL_NO_DOMAIN=1 pour installer sans domaine."
    fi
  fi
  DOMAIN="${DOMAIN#http://}"; DOMAIN="${DOMAIN#https://}"; DOMAIN="${DOMAIN%%/*}"; DOMAIN="${DOMAIN,,}"
  if [[ -z $DOMAIN ]]; then
    [[ -n $PUBLIC_IP ]] || PUBLIC_IP=$(detect_ip)
    ask PUBLIC_IP "Adresse IP publique du serveur" "$PUBLIC_IP"
    [[ $PUBLIC_IP =~ ^[0-9]{1,3}(\.[0-9]{1,3}){3}$ ]] || die "Adresse IP invalide : $PUBLIC_IP"
    LE_EMAIL=""
    SITE_URL="http://${PUBLIC_IP}"
    warn "Sans domaine, le site est en HTTP (non chiffré) : à réserver aux tests ou à un réseau de confiance."
    warn "Les paiements Stripe/PayPal exigent en pratique un domaine en HTTPS."
    return
  fi
  [[ $DOMAIN =~ ^[a-z0-9.-]+\.[a-z]{2,}$ ]] || die "Domaine invalide : $DOMAIN"
  ask LE_EMAIL "E-mail pour Let's Encrypt (certificat HTTPS)"
  [[ $LE_EMAIL == *@*.* ]] || die "E-mail Let's Encrypt invalide."
  SITE_URL="https://${DOMAIN}"
  # Vérification DNS (avertissement seulement : Caddy réessaiera).
  local ip_pub ip_dns
  ip_pub=$(detect_ip)
  ip_dns=$(getent ahostsv4 "$DOMAIN" 2>/dev/null | awk 'NR==1{print $1}' || true)
  if [[ -n $ip_pub && $ip_dns != "$ip_pub" ]]; then
    warn "Le domaine $DOMAIN pointe vers « ${ip_dns:-aucune IP} » mais ce serveur est $ip_pub : le certificat HTTPS échouera tant que le DNS n'est pas à jour."
    confirm "Continuer ?" || exit 1
  fi
}

# Reporte l'URL publique dans les réglages en base (liens des e-mails, etc.).
set_site_url() {
  dc exec -T postgres psql -q -U oxibill -d oxibill -c \
    "UPDATE settings SET value = jsonb_set(value, '{site_url}', to_jsonb('$1'::text)) WHERE key = 'general';" >/dev/null \
    || warn "Impossible de mettre à jour l'URL du site en base (à corriger dans Paramètres → Général)."
}

wait_healthy() {
  info "Attente du démarrage d'Oxibill (migrations, jusqu'à 3 min)…"
  local cid status i
  for i in $(seq 1 90); do
    cid=$(dc ps -q oxibill 2>/dev/null || true)
    if [[ -n $cid ]]; then
      status=$(docker inspect -f '{{if .State.Health}}{{.State.Health.Status}}{{else}}{{.State.Status}}{{end}}' "$cid" 2>/dev/null || echo unknown)
      [[ $status == healthy ]] && { ok "Oxibill est opérationnel"; return 0; }
      [[ $status == exited || $status == dead ]] && break
    fi
    sleep 2
  done
  warn "Oxibill ne répond pas. État des conteneurs :"
  dc ps -a 2>&1 || true
  warn "Dernières lignes du journal d'Oxibill :"
  dc logs --no-color --tail 60 oxibill 2>&1 || true
  die "Démarrage échoué. Consultez : cd $OXIBILL_DIR && docker compose logs oxibill"
}

# ----------------------------------------------------------------- actions
do_install() {
  check_root; check_os
  if [[ -f $OXIBILL_DIR/.env ]]; then
    warn "Une installation existe déjà dans $OXIBILL_DIR."
    confirm "Utiliser plutôt « Mettre à jour » ? (Non = abandon)" && { do_update; return; }
    exit 1
  fi
  install_docker

  echo; info "${C_BOLD}Configuration${C_RESET}"
  ask_domain
  if [[ -n $DOMAIN ]]; then check_ports 80 443; else check_ports 80; fi
  ADMIN_EMAIL="${OXIBILL_ADMIN_EMAIL:-}"; ADMIN_PASSWORD="${OXIBILL_ADMIN_PASSWORD:-}"
  ask ADMIN_EMAIL "E-mail du compte administrateur" "${LE_EMAIL:-}"
  [[ $ADMIN_EMAIL == *@*.* ]] || die "E-mail administrateur invalide."
  ask_secret ADMIN_PASSWORD "Mot de passe administrateur (10 caractères min.)"
  ((${#ADMIN_PASSWORD} >= 10)) || die "Mot de passe administrateur trop court (10 caractères minimum)."

  APP_KEY=$(rand 64); PG_PASSWORD=$(rand 32)
  mkdir -p "$OXIBILL_DIR/backups"
  write_env; write_compose; write_caddyfile
  ok "Fichiers écrits dans $OXIBILL_DIR"

  info "Téléchargement des images…"
  dc pull
  info "Démarrage des conteneurs…"
  dc up -d
  wait_healthy

  info "Création du compte administrateur…"
  dc exec -T oxibill oxibill create-admin "$ADMIN_EMAIL" "$ADMIN_PASSWORD" >/dev/null
  ok "Administrateur $ADMIN_EMAIL créé"
  set_site_url "$SITE_URL"

  echo
  printf '%s%s════════════════════════════════════════════════════════%s\n' "$C_GREEN" "$C_BOLD" "$C_RESET"
  printf '  %sOxibill est installé !%s\n\n' "$C_BOLD" "$C_RESET"
  printf '  Site            : %s\n' "$SITE_URL"
  printf '  Administration  : %s/admin\n' "$SITE_URL"
  printf '  Administrateur  : %s\n' "$ADMIN_EMAIL"
  printf '  Dossier         : %s  (fichier .env à sauvegarder !)\n\n' "$OXIBILL_DIR"
  printf '  Prochaines étapes : Paramètres → E-mail / Paiements, puis Serveurs & panels.\n'
  printf '  Mise à jour : relancez ce script et choisissez « Mettre à jour ».\n'
  if [[ -z $DOMAIN ]]; then
    printf '  Domaine plus tard : relancez ce script → « Configurer le nom de domaine » (HTTPS auto).\n'
  fi
  printf '%s%s════════════════════════════════════════════════════════%s\n' "$C_GREEN" "$C_BOLD" "$C_RESET"
}

do_update() {
  check_root
  [[ -f $OXIBILL_DIR/.env ]] || die "Aucune installation trouvée dans $OXIBILL_DIR."
  command -v docker >/dev/null || die "Docker est absent."
  # Mise à niveau de l'ancien .env si besoin, puis régénération du compose.
  grep -q '^OXIBILL_REPO=' "$OXIBILL_DIR/.env" || echo "OXIBILL_REPO=${OXIBILL_REPO,,}" >>"$OXIBILL_DIR/.env"
  grep -q '^OXIBILL_TAG=' "$OXIBILL_DIR/.env" || echo "OXIBILL_TAG=${OXIBILL_TAG}" >>"$OXIBILL_DIR/.env"
  if [[ -n ${OXIBILL_TAG_OVERRIDE:-} ]]; then sed -i "s/^OXIBILL_TAG=.*/OXIBILL_TAG=${OXIBILL_TAG_OVERRIDE}/" "$OXIBILL_DIR/.env"; fi
  info "Sauvegarde préalable de la base…"
  do_backup quiet
  DOMAIN=$(env_get OXIBILL_DOMAIN)
  write_compose
  info "Téléchargement de la nouvelle version…"
  dc pull
  dc up -d --remove-orphans
  wait_healthy
  docker image prune -f >/dev/null 2>&1 || true
  ok "Mise à jour terminée ($(env_get OXIBILL_REPO):$(env_get OXIBILL_TAG))."
}

do_domain() {
  check_root
  [[ -f $OXIBILL_DIR/.env ]] || die "Aucune installation trouvée dans $OXIBILL_DIR. Installez d'abord Oxibill."
  local current; current=$(env_get OXIBILL_DOMAIN)
  info "Actuellement : $(env_get APP_URL)"
  if [[ -z ${OXIBILL_DOMAIN:-} && ${OXIBILL_NO_DOMAIN:-0} != 1 ]] && has_tty; then
    read -r -p "Nouveau nom de domaine (vide = accès par IP en HTTP) [${current:-aucun}] : " OXIBILL_DOMAIN <"$TTY" || true
    if [[ -z $OXIBILL_DOMAIN ]]; then
      if [[ -z $current ]]; then
        OXIBILL_NO_DOMAIN=1
      elif confirm "Retirer le domaine $current et revenir à http://IP ?"; then
        OXIBILL_NO_DOMAIN=1
      else
        OXIBILL_DOMAIN=$current
      fi
    fi
  fi
  [[ -n ${OXIBILL_LE_EMAIL:-} ]] || OXIBILL_LE_EMAIL=$(env_get ACME_EMAIL)
  [[ -n ${OXIBILL_PUBLIC_IP:-} ]] || OXIBILL_PUBLIC_IP=$(env_get PUBLIC_IP)
  ask_domain
  if [[ -n $DOMAIN ]]; then check_ports 80 443; fi
  env_set OXIBILL_DOMAIN "$DOMAIN"
  env_set ACME_EMAIL "${LE_EMAIL:-}"
  env_set PUBLIC_IP "${PUBLIC_IP:-}"
  env_set APP_URL "$SITE_URL"
  write_compose; write_caddyfile
  info "Redémarrage avec la nouvelle adresse…"
  dc up -d --remove-orphans --force-recreate oxibill caddy
  wait_healthy
  set_site_url "$SITE_URL"
  ok "Oxibill est maintenant accessible sur $SITE_URL"
  [[ -n $DOMAIN ]] && info "Le certificat HTTPS est obtenu automatiquement (quelques secondes, si le DNS pointe bien ici)."
  return 0
}

do_backup() {
  check_root
  [[ -f $OXIBILL_DIR/.env ]] || die "Aucune installation trouvée dans $OXIBILL_DIR."
  mkdir -p "$OXIBILL_DIR/backups"
  local file
  file="$OXIBILL_DIR/backups/oxibill-$(date +%Y%m%d-%H%M%S).sql.gz"
  dc exec -T postgres pg_dump -U oxibill -d oxibill --no-owner --clean --if-exists | gzip -9 >"$file"
  chmod 600 "$file"
  [[ -s $file ]] || die "La sauvegarde est vide : vérifiez que PostgreSQL tourne."
  # Conserve les 14 dernières sauvegardes.
  ls -1t "$OXIBILL_DIR"/backups/oxibill-*.sql.gz 2>/dev/null | tail -n +15 | xargs -r rm -f
  ok "Sauvegarde : $file ($(du -h "$file" | cut -f1))"
  [[ ${1:-} == quiet ]] || info "Restauration : gunzip -c $file | docker compose exec -T postgres psql -U oxibill -d oxibill"
}

do_uninstall() {
  check_root
  [[ -d $OXIBILL_DIR ]] || die "Aucune installation trouvée dans $OXIBILL_DIR."
  warn "Cette action arrête et supprime Oxibill."
  confirm "Confirmer la désinstallation ?" || exit 1
  local purge=${OXIBILL_PURGE:-}
  if [[ -z $purge ]]; then
    if confirm "Supprimer AUSSI les données (base, fichiers envoyés, certificats) ? IRRÉVERSIBLE"; then purge=1; else purge=0; fi
  fi
  if [[ $purge == 1 ]]; then
    do_backup quiet || warn "Sauvegarde finale impossible."
    dc down -v --remove-orphans || true
    local keep="/root/oxibill-backups-$(date +%Y%m%d-%H%M%S)"
    if compgen -G "$OXIBILL_DIR/backups/*.sql.gz" >/dev/null; then
      mkdir -p "$keep"; cp "$OXIBILL_DIR"/backups/*.sql.gz "$OXIBILL_DIR/.env" "$keep/" 2>/dev/null || true
      info "Sauvegardes et .env conservés dans $keep"
    fi
    rm -rf "$OXIBILL_DIR"
    ok "Oxibill et ses données ont été supprimés."
  else
    dc down --remove-orphans || true
    ok "Conteneurs arrêtés et supprimés. Données conservées (volumes Docker + $OXIBILL_DIR)."
  fi
}

menu() {
  echo "  1) Installer"
  echo "  2) Mettre à jour"
  echo "  3) Configurer le nom de domaine (ajouter / changer / retirer)"
  echo "  4) Sauvegarder la base"
  echo "  5) Désinstaller"
  echo "  0) Quitter"
  local choice=""
  ask choice "Votre choix" "1"
  case $choice in
    1) do_install ;;
    2) do_update ;;
    3) do_domain ;;
    4) do_backup ;;
    5) do_uninstall ;;
    0) exit 0 ;;
    *) die "Choix invalide." ;;
  esac
}

main() {
  banner
  case "${OXIBILL_ACTION:-${1:-}}" in
    install) do_install ;;
    update) do_update ;;
    domain) do_domain ;;
    backup) do_backup ;;
    uninstall) do_uninstall ;;
    "") menu ;;
    *) die "Action inconnue : ${OXIBILL_ACTION:-$1} (install | update | domain | backup | uninstall)" ;;
  esac
}

# Le script peut servir de source pour récupérer d'autres fichiers du dépôt si besoin.
export RAW_URL
main "$@"

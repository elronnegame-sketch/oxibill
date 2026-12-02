#!/usr/bin/env bash
# =============================================================================
#  Oxibill — installateur (Debian 11/12/13, Ubuntu 22.04/24.04)
#
#  Installation en une ligne :
#    bash <(curl -fsSL https://raw.githubusercontent.com/elronnegame-sketch/oxibill/main/install.sh)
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
#    OXIBILL_TAG             tag de l'image (défaut : latest ; à la mise à jour, remplace celui du .env)
#    OXIBILL_DIR             dossier d'installation (défaut : /opt/oxibill)
#    OXIBILL_ACTION          install | update | domain | backup | uninstall | info | reset-admin (=> pas de menu)
#    OXIBILL_DOMAIN          domaine public (ex : billing.example.com) — facultatif
#    OXIBILL_NO_DOMAIN=1     installer sans domaine : site en HTTP sur l'IP du serveur
#    OXIBILL_PUBLIC_IP       IP à utiliser sans domaine (défaut : IP locale du serveur, ex. 192.168.1.42)
#    OXIBILL_HTTP_PORT       port HTTP sans domaine (défaut : 80 ; ex. 8080 → http://IP:8080)
#    OXIBILL_LE_EMAIL        e-mail Let's Encrypt (seulement avec un domaine)
#    OXIBILL_ADMIN_EMAIL     e-mail du premier administrateur
#    OXIBILL_ADMIN_PASSWORD  mot de passe du premier administrateur (10 caractères min.)
#    OXIBILL_PURGE=1         désinstallation : supprime aussi les données (base, fichiers)
#    OXIBILL_SKIP_PORT_CHECK=1  ne pas vérifier que 80/443 sont libres
#    OXIBILL_YES=1           répond « oui » aux confirmations (jamais à la suppression des données)
#    OXIBILL_WAIT=180        délai max. (secondes) d'attente du démarrage d'Oxibill
# =============================================================================
set -Eeuo pipefail

# Valeurs explicitement fournies par l'utilisateur (prioritaires sur le .env existant).
USER_REPO="${OXIBILL_REPO:-}"
USER_TAG="${OXIBILL_TAG:-}"
OXIBILL_DIR="${OXIBILL_DIR:-/opt/oxibill}"
OXIBILL_DIR="${OXIBILL_DIR%/}"
# Réglages existants (mise à jour, domaine…) : on reprend le dépôt et le tag du .env.
if [[ -z $USER_REPO && -r $OXIBILL_DIR/.env ]]; then
  OXIBILL_REPO=$(grep -E '^OXIBILL_REPO=' "$OXIBILL_DIR/.env" | tail -n1 | cut -d= -f2- || true)
fi
if [[ -z $USER_TAG && -r $OXIBILL_DIR/.env ]]; then
  OXIBILL_TAG=$(grep -E '^OXIBILL_TAG=' "$OXIBILL_DIR/.env" | tail -n1 | cut -d= -f2- || true)
fi
OXIBILL_REPO="${OXIBILL_REPO:-elronnegame-sketch/oxibill}"
OXIBILL_TAG="${OXIBILL_TAG:-latest}"
OXIBILL_IMAGE="ghcr.io/${OXIBILL_REPO,,}"
# apt sans questions (needrestart d'Ubuntu ouvre sinon une fenêtre bloquante).
export DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=a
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
  # Pas de « tr </dev/urandom | head » : avec pipefail, le SIGPIPE de tr ferait échouer le script.
  local n=$1 s=""
  while ((${#s} < n)); do
    s+=$(openssl rand -base64 96 2>/dev/null | tr -dc 'A-Za-z0-9' || true)
    s+=$(head -c 256 /dev/urandom | tr -dc 'A-Za-z0-9' || true)
  done
  printf '%s' "${s:0:n}"
}

# ----------------------------------------------------------------- vérifications
check_root() {
  [[ $EUID -eq 0 ]] || die "Ce script doit être exécuté en root (sudo -i)."
  [[ $OXIBILL_DIR == /?* && $OXIBILL_DIR != *[[:space:]]* ]] || die "OXIBILL_DIR doit être un chemin absolu sans espace (actuel : « $OXIBILL_DIR »)."
}

check_os() {
  [[ -r /etc/os-release ]] || die "Système non reconnu (/etc/os-release absent)."
  # shellcheck disable=SC1091
  . /etc/os-release
  # VERSION_ID est absent sur Debian testing/sid : « :- » évite l'arrêt par set -u.
  case "${ID:-}:${VERSION_ID:-}" in
    debian:11|debian:12|debian:13|ubuntu:22.04|ubuntu:24.04) ok "Système supporté : ${PRETTY_NAME:-$ID}" ;;
    debian:*|ubuntu:*)
      warn "Version non testée : ${PRETTY_NAME:-${ID:-}}. Poursuite à vos risques."
      confirm "Continuer quand même ?" || die "Abandon (OXIBILL_YES=1 pour forcer en mode non interactif)." ;;
    *) die "Système non supporté : ${PRETTY_NAME:-inconnu} (Debian 11/12/13 ou Ubuntu 22.04/24.04 requis)." ;;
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
    # Ports déjà publiés par notre propre Caddy : ce n'est pas un conflit.
    local ours conflict=()
    ours=$(docker ps --filter 'label=com.docker.compose.project=oxibill' --filter 'label=com.docker.compose.service=caddy' \
             --format '{{.Ports}}' 2>/dev/null || true)
    for p in "${busy[@]}"; do
      [[ $ours == *":$p->"* ]] || conflict+=("$p")
    done
    ((${#conflict[@]} == 0)) && { ok "Port(s) $* déjà servis par le Caddy d'Oxibill"; return 0; }
    die "Port(s) ${conflict[*]} déjà utilisé(s) (Apache, Nginx… ?). Libérez-les : Caddy doit pouvoir les écouter (ou OXIBILL_SKIP_PORT_CHECK=1)."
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
    # docker-compose-plugin : dépôt Docker ; docker-compose-v2 : Ubuntu ; docker-compose (v2) : Debian 13.
    info "Installation du plugin docker compose…"
    apt-get install -y -qq docker-compose-plugin >/dev/null 2>&1 \
      || apt-get install -y -qq docker-compose-v2 >/dev/null 2>&1 \
      || apt-get install -y -qq docker-compose >/dev/null 2>&1 || true
    docker compose version >/dev/null 2>&1 \
      || die "Plugin « docker compose » introuvable. Installez Docker depuis https://docs.docker.com/engine/install/ puis relancez."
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
      DATABASE_URL: postgres://oxibill:${POSTGRES_PASSWORD:?POSTGRES_PASSWORD manquant dans .env}@postgres:5432/oxibill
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
      POSTGRES_PASSWORD: ${POSTGRES_PASSWORD:?POSTGRES_PASSWORD manquant dans .env}
    volumes:
      - pgdata:/var/lib/postgresql/data
    healthcheck:
      # En TCP : pendant l'initialisation, le serveur temporaire n'écoute que sur le socket Unix.
      test: ["CMD-SHELL", "pg_isready -h 127.0.0.1 -U oxibill -d oxibill"]
      interval: 5s
      timeout: 5s
      retries: 20
      start_period: 30s
    networks: [internal]

  caddy:
    image: caddy:2
    restart: unless-stopped
    depends_on:
      - oxibill
    ports:
      - "${HTTP_PORT:-80}:80"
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
    # Sans domaine : HTTP simple (port HTTP_PORT de l'hôte → 80 du conteneur), accès par http://IP[:PORT].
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
  (umask 077; : >"$OXIBILL_DIR/.env")
  cat >"$OXIBILL_DIR/.env" <<EOF
# Généré par install.sh le $(date -u +%Y-%m-%dT%H:%M:%SZ) — À SAUVEGARDER (APP_KEY chiffre les secrets).
OXIBILL_REPO=${OXIBILL_REPO,,}
OXIBILL_TAG=${OXIBILL_TAG}
OXIBILL_DOMAIN=${DOMAIN}
ACME_EMAIL=${LE_EMAIL:-}
PUBLIC_IP=${PUBLIC_IP:-}
HTTP_PORT=${HTTP_PORT:-80}
APP_URL=${SITE_URL}
APP_KEY=${APP_KEY}
POSTGRES_PASSWORD=${PG_PASSWORD}
RUST_LOG=oxibill=info,tower_http=warn,sqlx=warn
EOF
  chmod 600 "$OXIBILL_DIR/.env"
}

# Toujours 0 : une clé absente (ancien .env) ne doit pas déclencher set -e / le piège ERR.
env_get() { grep -E "^$1=" "$OXIBILL_DIR/.env" 2>/dev/null | tail -n1 | cut -d= -f2- || true; }
env_set() { # env_set CLÉ VALEUR (ajoute ou remplace)
  if grep -qE "^$1=" "$OXIBILL_DIR/.env"; then
    local tmp; tmp=$(mktemp); awk -v k="$1" -v v="$2" 'BEGIN{FS=OFS="="} $1==k{print k"="v; next} {print}' "$OXIBILL_DIR/.env" >"$tmp"
    cat "$tmp" >"$OXIBILL_DIR/.env"; rm -f "$tmp"
  else
    # Ajoute un saut de ligne si le fichier n'en a pas à la fin (sinon deux clés fusionneraient).
    if [[ -s $OXIBILL_DIR/.env && -n $(tail -c1 "$OXIBILL_DIR/.env") ]]; then echo >>"$OXIBILL_DIR/.env"; fi
    echo "$1=$2" >>"$OXIBILL_DIR/.env"
  fi
}

# IP de ce serveur sur son réseau (celle de l'interface de sortie : 192.168.x.x sur un NAS / réseau local).
detect_ip() {
  local ip
  ip=$(ip -4 route get 1.1.1.1 2>/dev/null | awk '{for (i = 1; i < NF; i++) if ($i == "src") {print $(i + 1); exit}}' || true)
  [[ -n $ip ]] || ip=$(hostname -I 2>/dev/null | awk '{print $1}')
  printf '%s' "$ip"
}

# IP publique (celle de la box / du routeur vue depuis Internet).
detect_public_ip() {
  curl -fsS4 --max-time 5 https://api.ipify.org 2>/dev/null || true
}

# Demande le domaine (facultatif). Remplit DOMAIN, LE_EMAIL, PUBLIC_IP, HTTP_PORT, SITE_URL.
ask_domain() {
  DOMAIN="${OXIBILL_DOMAIN:-}"; LE_EMAIL="${OXIBILL_LE_EMAIL:-}"; PUBLIC_IP="${OXIBILL_PUBLIC_IP:-}"
  HTTP_PORT="${OXIBILL_HTTP_PORT:-}"
  if [[ -z $DOMAIN && ${OXIBILL_NO_DOMAIN:-0} != 1 ]]; then
    if has_tty; then
      info "Pas encore de nom de domaine ? Laissez vide : le site sera accessible sur http://IP-du-serveur"
      info "et vous pourrez ajouter un domaine plus tard (menu « Configurer le nom de domaine »)."
      read -r -p "Nom de domaine (ex : billing.example.com, vide = aucun) : " DOMAIN <"$TTY" || DOMAIN=""
    else
      die "Indiquez OXIBILL_DOMAIN, ou OXIBILL_NO_DOMAIN=1 pour installer sans domaine."
    fi
  fi
  DOMAIN="${DOMAIN#http://}"; DOMAIN="${DOMAIN#https://}"; DOMAIN="${DOMAIN%%/*}"; DOMAIN="${DOMAIN,,}"
  if [[ -z $DOMAIN ]]; then
    if [[ -z $PUBLIC_IP ]]; then
      local detected pub def_ip
      detected=$(detect_ip)
      def_ip=${CURRENT_IP:-$detected}
      if has_tty; then
        pub=$(detect_public_ip)
        info "IP locale de ce serveur : ${detected:-?} (accès depuis votre réseau)"
        [[ -z $pub || $pub == "$detected" ]] || info "IP publique (box/routeur) : $pub (accès depuis Internet : redirection de port nécessaire sur la box)"
        read -r -p "Adresse IP à utiliser pour le site [${def_ip:-?}] : " PUBLIC_IP <"$TTY" || PUBLIC_IP=""
      fi
      PUBLIC_IP=${PUBLIC_IP:-$def_ip}
    fi
    [[ -n $PUBLIC_IP ]] || die "Adresse IP non détectée : précisez OXIBILL_PUBLIC_IP."
    [[ $PUBLIC_IP =~ ^[0-9]{1,3}(\.[0-9]{1,3}){3}$ ]] || die "Adresse IP invalide : $PUBLIC_IP"
    if [[ -z $HTTP_PORT ]]; then
      local def_port=${CURRENT_HTTP_PORT:-80}
      if has_tty; then read -r -p "Port HTTP du site (ex : 8080 si le 80 est déjà pris) [${def_port}] : " HTTP_PORT <"$TTY" || HTTP_PORT=""; fi
      HTTP_PORT=${HTTP_PORT:-$def_port}
    fi
    [[ $HTTP_PORT =~ ^[0-9]{1,5}$ ]] || die "Port invalide : $HTTP_PORT"
    HTTP_PORT=$((10#$HTTP_PORT))
    if ((HTTP_PORT < 1 || HTTP_PORT > 65535)); then die "Port invalide : $HTTP_PORT"; fi
    LE_EMAIL=""
    if [[ $HTTP_PORT == 80 ]]; then SITE_URL="http://${PUBLIC_IP}"; else SITE_URL="http://${PUBLIC_IP}:${HTTP_PORT}"; fi
    warn "Sans domaine, le site est en HTTP (non chiffré) : à réserver aux tests ou à un réseau de confiance."
    warn "Les paiements Stripe/PayPal exigent en pratique un domaine en HTTPS."
    return
  fi
  [[ $DOMAIN =~ ^([a-z0-9-]+\.)+([a-z]{2,}|xn--[a-z0-9-]+)$ ]] || die "Domaine invalide : $DOMAIN"
  # Let's Encrypt valide le domaine sur les ports 80/443 : pas de port personnalisé avec un domaine.
  [[ -z $HTTP_PORT || $HTTP_PORT == 80 ]] || warn "Avec un domaine, le site utilise les ports 80 et 443 (exigés pour le certificat HTTPS) : port $HTTP_PORT ignoré."
  HTTP_PORT=80
  ask LE_EMAIL "E-mail pour Let's Encrypt (certificat HTTPS)"
  [[ $LE_EMAIL == *@*.* ]] || die "E-mail Let's Encrypt invalide."
  SITE_URL="https://${DOMAIN}"
  # Vérification DNS (avertissement seulement : Caddy réessaiera).
  local ip_pub ip_dns
  ip_pub=$(detect_public_ip)
  ip_dns=$(getent ahostsv4 "$DOMAIN" 2>/dev/null | awk 'NR==1{print $1}' || true)
  if [[ -n $ip_pub && $ip_dns != "$ip_pub" ]]; then
    warn "Le domaine $DOMAIN pointe vers « ${ip_dns:-aucune IP} » mais ce serveur est $ip_pub : le certificat HTTPS échouera tant que le DNS n'est pas à jour."
    # Non interactif : simple avertissement (Caddy réessaie tout seul une fois le DNS à jour).
    if has_tty && [[ ${OXIBILL_YES:-0} != 1 ]]; then confirm "Continuer ?" || die "Abandon."; fi
  fi
}

# Reporte l'URL publique dans les réglages en base (liens des e-mails, etc.).
set_site_url() {
  dc exec -T postgres psql -q -U oxibill -d oxibill -c \
    "UPDATE settings SET value = jsonb_set(value, '{site_url}', to_jsonb('$1'::text)) WHERE key = 'general';" >/dev/null \
    || warn "Impossible de mettre à jour l'URL du site en base (à corriger dans Paramètres → Général)."
}

# Demande dangereuse : jamais acceptée automatiquement par OXIBILL_YES, exige un terminal.
confirm_danger() { # confirm_danger "Question" -> 0 si l'utilisateur tape OUI
  has_tty || return 1
  local a; read -r -p "$1 [tapez OUI pour confirmer] : " a <"$TTY" || return 1
  [[ $a == OUI || $a == oui ]]
}

# Attend que PostgreSQL accepte les connexions (TCP, comme le healthcheck).
wait_postgres() {
  local i
  for ((i = 0; i < 60; i++)); do
    dc exec -T postgres pg_isready -q -h 127.0.0.1 -U oxibill -d oxibill >/dev/null 2>&1 && return 0
    sleep 2
  done
  return 1
}

ensure_postgres() {
  local running
  running=$(dc ps -q --status running postgres 2>/dev/null || true)
  if [[ -z $running ]]; then
    info "Démarrage de PostgreSQL…"
    dc up -d postgres >/dev/null 2>&1 || return 1
  fi
  wait_postgres
}

wait_healthy() {
  local timeout=${OXIBILL_WAIT:-180}
  [[ $timeout =~ ^[0-9]+$ ]] || timeout=180
  info "Attente du démarrage d'Oxibill (migrations ; jusqu'à ${timeout} s)…"
  local cid="" state="" restarts=0 health="" restarts0="" reason="" start=$SECONDS last=$SECONDS
  while ((SECONDS - start < timeout)); do
    cid=$(dc ps -aq oxibill 2>/dev/null || true); cid=${cid%%$'\n'*}
    if [[ -n $cid ]]; then
      read -r state restarts health <<<"$(docker inspect -f \
        '{{.State.Status}} {{.RestartCount}} {{if .State.Health}}{{.State.Health.Status}}{{else}}none{{end}}' \
        "$cid" 2>/dev/null || echo "absent 0 none")"
      [[ $restarts =~ ^[0-9]+$ ]] || restarts=0
      [[ -n $restarts0 ]] || restarts0=$restarts
      if [[ $health == healthy ]]; then ok "Oxibill est opérationnel ($((SECONDS - start)) s)"; return 0; fi
      if [[ $health == none && $state == running ]] && ((SECONDS - start >= 20)); then
        ok "Oxibill est démarré (image sans contrôle de santé)"; return 0
      fi
      if [[ $health == unhealthy ]]; then reason="le contrôle de santé /health échoue"; break; fi
      if [[ $state == exited || $state == dead ]]; then reason="le conteneur s'est arrêté (état : $state)"; break; fi
      # Plantage au démarrage + « restart: unless-stopped » = boucle de redémarrages : inutile d'attendre.
      if ((restarts - restarts0 >= 3)); then reason="le conteneur redémarre en boucle ($((restarts - restarts0)) redémarrages)"; break; fi
    fi
    if ((SECONDS - last >= 15)); then
      info "… toujours en attente (état : ${state:-création}, santé : ${health:-?}, $((SECONDS - start)) s)"
      last=$SECONDS
    fi
    sleep 2
  done
  [[ -n $reason ]] || reason="pas prêt après ${timeout} s (OXIBILL_WAIT=… pour attendre plus)"
  warn "Oxibill ne démarre pas : $reason."
  warn "État des conteneurs :"
  dc ps -a >&2 || true
  warn "Dernières lignes du journal d'Oxibill :"
  dc logs --no-color --tail 80 oxibill >&2 || true
  die "Démarrage échoué. Journal complet : cd $OXIBILL_DIR && docker compose logs oxibill"
}

pull_images() {
  dc pull || die "Téléchargement des images impossible. Vérifiez que l'image ${OXIBILL_IMAGE}:${OXIBILL_TAG} existe et est publique (GitHub → Packages → oxibill → Package settings → Public)."
}

# Une ancienne installation supprimée sans « down -v » laisse sa base : le nouveau mot de passe
# PostgreSQL ne correspondrait pas et Oxibill planterait en boucle.
check_leftover_volumes() {
  local -a vols
  mapfile -t vols < <(docker volume ls -q --filter label=com.docker.compose.project=oxibill 2>/dev/null || true)
  ((${#vols[@]})) || return 0
  warn "Des volumes Docker d'une ancienne installation d'Oxibill existent : ${vols[*]}"
  warn "Le nouveau mot de passe PostgreSQL ne correspondrait pas à l'ancienne base."
  if [[ ${OXIBILL_PURGE:-0} == 1 ]] || confirm_danger "Supprimer ces anciennes données (base, fichiers, certificats) ? IRRÉVERSIBLE"; then
    local -a ctrs
    mapfile -t ctrs < <(docker ps -aq --filter label=com.docker.compose.project=oxibill 2>/dev/null || true)
    ((${#ctrs[@]} == 0)) || docker rm -f "${ctrs[@]}" >/dev/null
    docker volume rm "${vols[@]}" >/dev/null
    ok "Anciennes données supprimées."
  else
    die "Abandon. Restaurez l'ancien fichier $OXIBILL_DIR/.env puis choisissez « Mettre à jour », ou relancez avec OXIBILL_PURGE=1."
  fi
}

create_admin() { # create_admin EMAIL MOT_DE_PASSE
  printf '%s\n' "$2" | dc exec -T oxibill oxibill create-admin "$1" - >/dev/null \
    || die "Création de l'administrateur impossible. Réessayez : cd $OXIBILL_DIR && docker compose exec oxibill oxibill create-admin EMAIL MOT_DE_PASSE"
  ok "Administrateur $1 créé"
}

# Après une installation interrompue (ex. échec au démarrage), « Mettre à jour » termine le travail.
ensure_admin() {
  local n
  n=$(dc exec -T postgres psql -tAq -U oxibill -d oxibill -c "SELECT count(*) FROM users WHERE role = 'admin'" 2>/dev/null || true)
  n=${n//[^0-9]/}
  [[ $n == 0 ]] || return 0
  warn "Aucun compte administrateur : l'installation précédente n'était sans doute pas terminée."
  ADMIN_EMAIL="${OXIBILL_ADMIN_EMAIL:-}"; ADMIN_PASSWORD="${OXIBILL_ADMIN_PASSWORD:-}"
  if [[ -z $ADMIN_EMAIL || -z $ADMIN_PASSWORD ]] && ! has_tty; then
    warn "Créez-le : cd $OXIBILL_DIR && docker compose exec oxibill oxibill create-admin EMAIL MOT_DE_PASSE"
    return 0
  fi
  ask ADMIN_EMAIL "E-mail du compte administrateur" "$(env_get ACME_EMAIL)"
  [[ $ADMIN_EMAIL == *@*.* ]] || die "E-mail administrateur invalide."
  ask_secret ADMIN_PASSWORD "Mot de passe administrateur (10 caractères min.)"
  ((${#ADMIN_PASSWORD} >= 10)) || die "Mot de passe administrateur trop court (10 caractères minimum)."
  create_admin "$ADMIN_EMAIL" "$ADMIN_PASSWORD"
  set_site_url "$(env_get APP_URL)"
  CREATED_EMAIL=$ADMIN_EMAIL; CREATED_PASSWORD=$ADMIN_PASSWORD
}

# Récapitulatif affiché à la fin de chaque action : adresse du site, compte(s) admin.
print_summary() { # print_summary [EMAIL_CRÉÉ MOT_DE_PASSE_CRÉÉ]
  local url admins
  url=$(env_get APP_URL); url=${url%/}
  admins=$(dc exec -T postgres psql -tAq -U oxibill -d oxibill -c \
    "SELECT string_agg(email, ', ' ORDER BY id) FROM users WHERE role = 'admin'" 2>/dev/null || true)
  admins=${admins//$'\r'/}; admins=${admins//$'\n'/}
  echo
  printf '%s%s════════════════════════════════════════════════════════%s\n' "$C_GREEN" "$C_BOLD" "$C_RESET"
  printf '  %sOxibill est prêt !%s\n\n' "$C_BOLD" "$C_RESET"
  printf '  Site            : %s\n' "${url:-?}"
  printf '  Espace client   : %s/login\n' "${url:-?}"
  printf '  Administration  : %s/admin\n' "${url:-?}"
  printf '  Administrateur  : %s\n' "${admins:-aucun (menu 6 pour en créer un)}"
  if [[ -n ${2:-} ]]; then
    printf '  Mot de passe    : %s\n' "$2"
    printf '  %s(notez-le : il ne sera plus jamais affiché)%s\n' "$C_YELLOW" "$C_RESET"
  else
    printf '  Mot de passe    : celui choisi à l'"'"'installation (oublié ? menu 6)\n'
  fi
  printf '  Dossier         : %s  (fichier .env à sauvegarder !)\n\n' "$OXIBILL_DIR"
  printf '  Prochaines étapes : Paramètres → E-mail / Paiements, puis Serveurs & panels.\n'
  printf '  Relancez ce script pour : mettre à jour, ajouter un domaine, sauvegarder…\n'
  if [[ -z $(env_get OXIBILL_DOMAIN) ]]; then
    printf '  Changer de port ou ajouter un domaine (HTTPS auto) : menu 3 « Nom de domaine ou IP:port ».\n'
  fi
  printf '%s%s════════════════════════════════════════════════════════%s\n' "$C_GREEN" "$C_BOLD" "$C_RESET"
}

do_reset_admin() {
  check_root
  [[ -f $OXIBILL_DIR/.env ]] || die "Aucune installation trouvée dans $OXIBILL_DIR."
  has_tty || [[ -n ${OXIBILL_ADMIN_EMAIL:-} && -n ${OXIBILL_ADMIN_PASSWORD:-} ]] \
    || die "Précisez OXIBILL_ADMIN_EMAIL et OXIBILL_ADMIN_PASSWORD."
  ensure_postgres || die "PostgreSQL ne démarre pas."
  local first
  first=$(dc exec -T postgres psql -tAq -U oxibill -d oxibill -c \
    "SELECT email FROM users WHERE role = 'admin' ORDER BY id LIMIT 1" 2>/dev/null || true)
  first=${first//[$'\r\n']/}
  ADMIN_EMAIL="${OXIBILL_ADMIN_EMAIL:-}"; ADMIN_PASSWORD="${OXIBILL_ADMIN_PASSWORD:-}"
  ask ADMIN_EMAIL "E-mail de l'administrateur (existant ou nouveau)" "${first:-$(env_get ACME_EMAIL)}"
  [[ $ADMIN_EMAIL == *@*.* ]] || die "E-mail invalide."
  ask_secret ADMIN_PASSWORD "Nouveau mot de passe (10 caractères min.)"
  ((${#ADMIN_PASSWORD} >= 10)) || die "Mot de passe trop court (10 caractères minimum)."
  dc up -d oxibill >/dev/null 2>&1 || true
  wait_healthy
  create_admin "$ADMIN_EMAIL" "$ADMIN_PASSWORD"
  print_summary "$ADMIN_EMAIL" "$ADMIN_PASSWORD"
}

# ----------------------------------------------------------------- actions
do_install() {
  check_root; check_os
  if [[ -f $OXIBILL_DIR/.env ]]; then
    warn "Une installation existe déjà dans $OXIBILL_DIR."
    if confirm "Lancer plutôt « Mettre à jour » (termine aussi une installation interrompue) ?"; then do_update; return; fi
    die "Abandon. (OXIBILL_ACTION=update pour mettre à jour ; désinstallez avec OXIBILL_PURGE=1 pour repartir de zéro.)"
  fi
  install_docker
  check_leftover_volumes

  echo; info "${C_BOLD}Configuration${C_RESET}"
  ask_domain
  if [[ -n $DOMAIN ]]; then check_ports 80 443; else check_ports "$HTTP_PORT"; fi
  ADMIN_EMAIL="${OXIBILL_ADMIN_EMAIL:-}"; ADMIN_PASSWORD="${OXIBILL_ADMIN_PASSWORD:-}"
  ask ADMIN_EMAIL "E-mail du compte administrateur" "${LE_EMAIL:-}"
  [[ $ADMIN_EMAIL == *@*.* ]] || die "E-mail administrateur invalide."
  ask_secret ADMIN_PASSWORD "Mot de passe administrateur (10 caractères min.)"
  ((${#ADMIN_PASSWORD} >= 10)) || die "Mot de passe administrateur trop court (10 caractères minimum)."

  APP_KEY=$(rand 64); PG_PASSWORD=$(rand 32)
  mkdir -p "$OXIBILL_DIR/backups"
  chmod 700 "$OXIBILL_DIR/backups"
  write_env; write_compose; write_caddyfile
  ok "Fichiers écrits dans $OXIBILL_DIR"

  info "Téléchargement des images…"
  pull_images
  info "Démarrage des conteneurs…"
  dc up -d
  wait_healthy

  info "Création du compte administrateur…"
  create_admin "$ADMIN_EMAIL" "$ADMIN_PASSWORD"
  set_site_url "$SITE_URL"

  print_summary "$ADMIN_EMAIL" "$ADMIN_PASSWORD"
}

do_update() {
  check_root
  [[ -f $OXIBILL_DIR/.env ]] || die "Aucune installation trouvée dans $OXIBILL_DIR."
  command -v docker >/dev/null || die "Docker est absent."
  docker compose version >/dev/null 2>&1 || die "Le plugin « docker compose » est absent."
  # Mise à niveau de l'ancien .env si besoin ; OXIBILL_REPO / OXIBILL_TAG fournis => remplacent le .env.
  [[ -n $(env_get OXIBILL_REPO) && -z $USER_REPO ]] || env_set OXIBILL_REPO "${OXIBILL_REPO,,}"
  [[ -n $(env_get OXIBILL_TAG) && -z $USER_TAG ]] || env_set OXIBILL_TAG "$OXIBILL_TAG"
  if [[ -n ${OXIBILL_TAG_OVERRIDE:-} ]]; then env_set OXIBILL_TAG "$OXIBILL_TAG_OVERRIDE"; OXIBILL_TAG=$OXIBILL_TAG_OVERRIDE; fi
  if [[ ${OXIBILL_SKIP_BACKUP:-0} == 1 ]]; then
    warn "Sauvegarde préalable ignorée (OXIBILL_SKIP_BACKUP=1)."
  else
    info "Sauvegarde préalable de la base…"
    do_backup quiet || die "Sauvegarde préalable impossible : mise à jour annulée (OXIBILL_SKIP_BACKUP=1 pour passer outre)."
  fi
  DOMAIN=$(env_get OXIBILL_DOMAIN)
  write_compose
  if [[ ! -f $OXIBILL_DIR/Caddyfile ]]; then
    LE_EMAIL=$(env_get ACME_EMAIL); write_caddyfile
  fi
  info "Téléchargement de la nouvelle version ($(env_get OXIBILL_REPO):$(env_get OXIBILL_TAG))…"
  pull_images
  dc up -d --remove-orphans
  wait_healthy
  ensure_admin
  docker image prune -f >/dev/null 2>&1 || true
  ok "Mise à jour terminée ($(env_get OXIBILL_REPO):$(env_get OXIBILL_TAG))."
  print_summary "${CREATED_EMAIL:-}" "${CREATED_PASSWORD:-}"
}

do_domain() {
  check_root
  [[ -f $OXIBILL_DIR/.env ]] || die "Aucune installation trouvée dans $OXIBILL_DIR. Installez d'abord Oxibill."
  local current; current=$(env_get OXIBILL_DOMAIN)
  info "Actuellement : $(env_get APP_URL)"
  if [[ -z ${OXIBILL_DOMAIN:-} && ${OXIBILL_NO_DOMAIN:-0} != 1 ]] && has_tty; then
    read -r -p "Nouveau nom de domaine (vide = accès par IP en HTTP, port au choix) [${current:-aucun}] : " OXIBILL_DOMAIN <"$TTY" || true
    if [[ -z $OXIBILL_DOMAIN ]]; then
      if [[ -z $current ]]; then
        OXIBILL_NO_DOMAIN=1
      elif confirm "Retirer le domaine $current et revenir à http://IP[:PORT] ?"; then
        OXIBILL_NO_DOMAIN=1
      else
        OXIBILL_DOMAIN=$current
      fi
    fi
  fi
  [[ -n ${OXIBILL_LE_EMAIL:-} ]] || OXIBILL_LE_EMAIL=$(env_get ACME_EMAIL)
  # Valeurs actuelles proposées par défaut (mais redemandées : on peut changer d'IP ou de port).
  CURRENT_IP=$(env_get PUBLIC_IP)
  CURRENT_HTTP_PORT=$(env_get HTTP_PORT)
  ask_domain
  if [[ -n $DOMAIN ]]; then check_ports 80 443; else check_ports "$HTTP_PORT"; fi
  env_set HTTP_PORT "$HTTP_PORT"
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

# Garde les 14 fichiers les plus récents d'un motif (noms horodatés => ordre du glob = ordre chronologique).
prune_backups() { # prune_backups MOTIF
  local -a all
  local i
  shopt -s nullglob
  # shellcheck disable=SC2206
  all=($1)
  shopt -u nullglob
  for ((i = 0; i < ${#all[@]} - 14; i++)); do rm -f -- "${all[i]}"; done
}

# Retourne 1 (sans quitter) en cas d'échec : l'appelant décide.
do_backup() {
  check_root
  [[ -f $OXIBILL_DIR/.env ]] || die "Aucune installation trouvée dans $OXIBILL_DIR."
  mkdir -p "$OXIBILL_DIR/backups"; chmod 700 "$OXIBILL_DIR/backups"
  ensure_postgres || { warn "PostgreSQL ne répond pas : sauvegarde impossible."; return 1; }
  local stamp file files running
  stamp=$(date +%Y%m%d-%H%M%S)
  file="$OXIBILL_DIR/backups/oxibill-$stamp.sql.gz"
  files="$OXIBILL_DIR/backups/oxibill-files-$stamp.tar.gz"
  if ! (umask 077; dc exec -T postgres pg_dump -U oxibill -d oxibill --no-owner --clean --if-exists | gzip -9 >"$file"); then
    rm -f -- "$file"
    warn "Échec de pg_dump : sauvegarde impossible."
    return 1
  fi
  ok "Sauvegarde de la base : $file ($(du -h "$file" | cut -f1))"
  # Fichiers envoyés (logos…) et templates personnalisés, si Oxibill tourne.
  running=$(dc ps -q --status running oxibill 2>/dev/null || true)
  if [[ -n $running ]] && (umask 077; dc exec -T oxibill tar -czf - -C /app uploads themes/_overrides >"$files" 2>/dev/null); then
    ok "Sauvegarde des fichiers : $files ($(du -h "$files" | cut -f1))"
  else
    rm -f -- "$files"; files=""
  fi
  prune_backups "$OXIBILL_DIR/backups/oxibill-[0-9]*.sql.gz"
  prune_backups "$OXIBILL_DIR/backups/oxibill-files-[0-9]*.tar.gz"
  if [[ ${1:-} != quiet ]]; then
    info "Restauration de la base : cd $OXIBILL_DIR && gunzip -c $file | docker compose exec -T postgres psql -U oxibill -d oxibill"
    [[ -z $files ]] || info "Restauration des fichiers : cd $OXIBILL_DIR && docker compose exec -T oxibill tar -xzf - -C /app < $files"
    info "Conservez aussi $OXIBILL_DIR/.env (APP_KEY) en lieu sûr."
  fi
  return 0
}

do_uninstall() {
  check_root
  [[ -d $OXIBILL_DIR ]] || die "Aucune installation trouvée dans $OXIBILL_DIR."
  warn "Cette action arrête et supprime Oxibill."
  confirm "Confirmer la désinstallation ?" || die "Abandon (OXIBILL_YES=1 pour confirmer en mode non interactif)."
  # La suppression des données n'est JAMAIS déduite de OXIBILL_YES : OXIBILL_PURGE=1 ou réponse explicite.
  local purge=${OXIBILL_PURGE:-}
  if [[ -z $purge ]]; then
    if confirm_danger "Supprimer AUSSI les données (base, fichiers envoyés, certificats) ? IRRÉVERSIBLE"; then purge=1; else purge=0; fi
  fi
  if [[ $purge == 1 ]]; then
    if [[ -f $OXIBILL_DIR/.env ]]; then do_backup quiet || warn "Sauvegarde finale impossible."; fi
    dc down -v --remove-orphans || true
    # Si le compose manquait, on retire quand même les volumes du projet.
    local -a vols
    mapfile -t vols < <(docker volume ls -q --filter label=com.docker.compose.project=oxibill 2>/dev/null || true)
    ((${#vols[@]} == 0)) || docker volume rm "${vols[@]}" >/dev/null 2>&1 || true
    local keep
    keep="/root/oxibill-backups-$(date +%Y%m%d-%H%M%S)"
    if compgen -G "$OXIBILL_DIR/backups/oxibill-*" >/dev/null || [[ -f $OXIBILL_DIR/.env ]]; then
      (umask 077; mkdir -p "$keep")
      cp -- "$OXIBILL_DIR"/backups/oxibill-* "$OXIBILL_DIR/.env" "$keep/" 2>/dev/null || true
      info "Sauvegardes et .env conservés dans $keep"
    fi
    rm -rf -- "$OXIBILL_DIR"
    ok "Oxibill et ses données ont été supprimés."
  else
    dc down --remove-orphans || true
    ok "Conteneurs arrêtés et supprimés. Données conservées (volumes Docker + $OXIBILL_DIR)."
  fi
}

menu() {
  has_tty || die "Aucun terminal disponible : précisez OXIBILL_ACTION=install | update | domain | backup | uninstall | info | reset-admin."
  echo "  1) Installer"
  echo "  2) Mettre à jour"
  echo "  3) Nom de domaine ou IP:port (ajouter / changer / retirer)"
  echo "  4) Sauvegarder la base et les fichiers"
  echo "  5) Désinstaller"
  echo "  6) Afficher les accès / réinitialiser le mot de passe admin"
  echo "  0) Quitter"
  local choice=""
  ask choice "Votre choix" "1"
  case $choice in
    1) do_install ;;
    2) do_update ;;
    3) do_domain ;;
    4) do_backup || die "Sauvegarde échouée." ;;
    5) do_uninstall ;;
    6) if [[ -f $OXIBILL_DIR/.env ]] && ! confirm "Changer le mot de passe d'un administrateur ? (non = juste afficher les accès)"; then
         print_summary
       else
         do_reset_admin
       fi ;;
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
    backup) do_backup || die "Sauvegarde échouée." ;;
    uninstall) do_uninstall ;;
    info) [[ -f $OXIBILL_DIR/.env ]] || die "Aucune installation trouvée dans $OXIBILL_DIR."; print_summary ;;
    reset-admin) do_reset_admin ;;
    "") menu ;;
    *) die "Action inconnue : ${OXIBILL_ACTION:-$1} (install | update | domain | backup | uninstall | info | reset-admin)" ;;
  esac
}

# Le script peut servir de source pour récupérer d'autres fichiers du dépôt si besoin.
export RAW_URL
# OXIBILL_NO_MAIN=1 : charge les fonctions sans rien exécuter (tests).
[[ ${OXIBILL_NO_MAIN:-0} == 1 ]] || main "$@"

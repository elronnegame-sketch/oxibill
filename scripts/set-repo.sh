#!/usr/bin/env bash
# Remplace le dépôt GitHub par défaut (elronnegame-sketch/oxibill) par le vôtre.
# Usage : ./scripts/set-repo.sh mon-pseudo/oxibill
# Les noms d'image Docker (ghcr.io/…, OXIBILL_REPO) sont écrits en minuscules, comme l'exige GHCR ;
# les URL GitHub gardent la casse indiquée.
set -euo pipefail
old="elronnegame-sketch/oxibill"
repo="${1:?usage: $0 utilisateur/depot}"
[[ "$repo" =~ ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ ]] || { echo "Format attendu : utilisateur/depot" >&2; exit 1; }
lower="${repo,,}"
cd "$(dirname "$0")/.."
mapfile -t files < <(grep -rlI --exclude-dir=target --exclude-dir=.git --exclude=set-repo.sh -e "$old" . || true)
if ((${#files[@]} == 0)); then
  echo "Aucune occurrence de ${old} : dépôt déjà personnalisé ?" >&2
  exit 1
fi
sed -i \
  -e "s#ghcr.io/${old}#ghcr.io/${lower}#g" \
  -e "s#OXIBILL_REPO=${old}#OXIBILL_REPO=${lower}#g" \
  -e "s#OXIBILL_REPO:-${old}#OXIBILL_REPO:-${lower}#g" \
  -e "s#${old}#${repo}#g" \
  "${files[@]}"
printf 'Dépôt mis à jour : %s (image ghcr.io/%s) dans %d fichier(s).\n' "$repo" "$lower" "${#files[@]}"

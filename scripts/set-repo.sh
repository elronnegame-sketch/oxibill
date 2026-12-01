#!/usr/bin/env bash
# Remplace le dépôt GitHub par défaut (elronnegame-sketch/oxibill) par le vôtre.
# Usage : ./scripts/set-repo.sh mon-pseudo/oxibill
set -euo pipefail
repo="${1:?usage: $0 utilisateur/depot}"
[[ "$repo" =~ ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ ]] || { echo "Format attendu : utilisateur/depot"; exit 1; }
cd "$(dirname "$0")/.."
grep -rl "elronnegame-sketch/oxibill" --exclude-dir=target --exclude-dir=.git . | xargs sed -i "s#elronnegame-sketch/oxibill#${repo}#g"
echo "Dépôt mis à jour : ${repo}"

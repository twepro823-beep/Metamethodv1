#!/usr/bin/env bash
# Abre o cliente Tipsy direto numa experiência (default: 189707 = Natural Disaster Survival).
# Uso: tools/launch.sh [placeId]
set -euo pipefail
cd "$(dirname "$0")/.."
exec ./scripts/abrir_tipsy.sh --restart "${1:-189707}"

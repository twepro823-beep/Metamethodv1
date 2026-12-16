#!/usr/bin/env bash
# Abre o Sober direto em uma experiência (default: 189707 = Natural Disaster Survival)
# e aguarda entrar no jogo (Join snapshot / onGameLoaded).
# Uso: tools/launch_sober.sh [placeId]
set -euo pipefail

PLACE_ID="${1:-189707}"
LOG="${SOBER_LOG:-$HOME/.var/app/org.vinegarhq.Sober/data/sober/sober_logs/latest.log}"
URI="roblox://experiences/start?placeId=$PLACE_ID"

echo "[sober] encerrando instâncias anteriores..."
flatpak kill org.vinegarhq.Sober >/dev/null 2>&1 || true
sleep 1

echo "[sober] abrindo $URI"
nohup flatpak run org.vinegarhq.Sober -- "$URI" >/tmp/sober-launch.log 2>&1 </dev/null &

PID=""
for _ in $(seq 1 40); do
    for p in /proc/[0-9]*; do
        [ -r "$p/maps" ] || continue
        if grep -q "/memfd:sober" "$p/maps" 2>/dev/null && grep -q "/memfd: (deleted)" "$p/maps" 2>/dev/null; then
            PID="${p#/proc/}"
            break
        fi
    done
    [ -n "$PID" ] && break
    sleep 0.5
done

if [ -z "$PID" ]; then
    echo "[sober] ERRO: processo do Sober com payload não subiu" >&2
    tail -n 20 /tmp/sober-launch.log >&2 || true
    exit 1
fi
echo "[sober] processo vivo (pid=$PID)"

echo "[sober] aguardando entrar no placeId=$PLACE_ID..."
for _ in $(seq 1 60); do
    if [ -r "$LOG" ] && grep -qE "onGameLoaded.*placeId:$PLACE_ID|Join snapshot timer" "$LOG" 2>/dev/null; then
        echo "[sober] em jogo (pid=$PID, log=$LOG)"
        exit 0
    fi
    if ! kill -0 "$PID" 2>/dev/null; then
        echo "[sober] ERRO: processo $PID fechou antes de entrar no jogo" >&2
        tail -n 30 "$LOG" >&2 || true
        exit 1
    fi
    sleep 1
done

echo "[sober] AVISO: timeout aguardando onGameLoaded (pid=$PID ainda vivo)" >&2
exit 0

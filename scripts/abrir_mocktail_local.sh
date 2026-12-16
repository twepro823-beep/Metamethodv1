#!/usr/bin/env bash
# Abre o cliente com o Mocktail *buildado localmente* (tag `continuous`),
# não com o /usr/bin/mocktail de 1.0.5.
#
# Uso:
#   scripts/abrir_mocktail_local.sh            # abre e espera entrar no jogo
#   scripts/abrir_mocktail_local.sh --status   # só diz se o cliente está vivo
#
# Variáveis:
#   MOCKTAIL_LOCAL   binário a usar (default: /tmp/op/mocktail-src/build/mocktail)
#   PLACE_ID         jogo (default: 123974602339071)
#   ESPERA           segundos máximos para o cliente subir (default: 120)
#   ENTRAR           segundos máximos esperando o servidor (default: 90)
#   HOST_ABI_REF     sidecar de referência (default: o do pacote do sistema)
#
# Diferente do reabrir_mocktail.sh, este não mata nada: se já houver cliente
# vivo, ele só avisa. O objetivo é comparar o build local com o do sistema, um
# de cada vez, sem que um atrapalhe o outro.

set -u

MOCKTAIL_LOCAL="${MOCKTAIL_LOCAL:-/tmp/op/mocktail-src/build/mocktail}"
PLACE_ID="${PLACE_ID:-123974602339071}"
ESPERA="${ESPERA:-120}"
ENTRAR="${ENTRAR:-90}"
# O build local procura os metadados relativos ao próprio executável
# (/tmp/op/mocktail-src/share/mocktail/metadata, que não existe). Sem apontar
# este sidecar, o `derive-host-abi` responde "no HostAbi reference sidecar
# matches a supported Roblox profile" — um erro que o pacote instalado não dá.
HOST_ABI_REF="${HOST_ABI_REF:-/usr/share/mocktail/metadata/roblox_host_abi_reference.json}"
export MOCKTAIL_UPDATE_HOST_ABI_REFERENCE="$HOST_ABI_REF"
URI="roblox://experiences/start?placeId=$PLACE_ID"
DIR_LOGS="${XDG_STATE_HOME:-$HOME/.local/state}/mocktail/logs/sessions"
LOG="/tmp/mocktail_local.log"

diz() { printf '[local %s] %s\n' "$(date +%H:%M:%S)" "$*"; }
erro() { printf '[local %s] ERRO: %s\n' "$(date +%H:%M:%S)" "$*" >&2; }

if [ "${1:-}" = "--status" ]; then
    if pid=$(pgrep -x Main | head -1); then
        echo "cliente vivo (pid $pid)"
        if [ -r "/proc/$pid/exe" ]; then
            echo "executável: $(readlink "/proc/$pid/exe")"
        fi
    else
        echo "cliente parado"
        exit 1
    fi
    exit 0
fi

if ! [ -x "$MOCKTAIL_LOCAL" ]; then
    erro "binário não encontrado: $MOCKTAIL_LOCAL (compile com tools/build_mocktail_local.sh)"
    exit 1
fi

if pgrep -x Main >/dev/null 2>&1; then
    erro "já existe cliente vivo (pid $(pgrep -x Main | head -1)); feche antes de comparar builds"
    exit 1
fi

diz "abrindo $MOCKTAIL_LOCAL -> $URI"
inicio=$(date +%s)
setsid "$MOCKTAIL_LOCAL" --launch-uri "$URI" >"$LOG" 2>&1 </dev/null &
lancador=$!

decorrido=0
while ! pgrep -x Main >/dev/null 2>&1; do
    if [ "$decorrido" -ge "$ESPERA" ]; then
        erro "o cliente não subiu em ${ESPERA}s"
        tail -20 "$LOG" | sed 's/^/    /'
        exit 1
    fi
    if ! kill -0 "$lancador" 2>/dev/null && [ "$decorrido" -gt 3 ]; then
        erro "o lançador saiu; veja $LOG"
        tail -20 "$LOG" | sed 's/^/    /'
        exit 1
    fi
    sleep 1
    decorrido=$((decorrido + 1))
done
diz "cliente vivo (pid $(pgrep -x Main | head -1))"

log=$(find "$DIR_LOGS" -maxdepth 1 -name '*.log' -newermt "@$((inicio - 2))" -printf '%T@ %p\n' 2>/dev/null |
    sort -n | tail -1 | cut -d' ' -f2-)
# "place_id=" aparece no *pedido* de join, não no join feito; por isso o teste é
# o handshake com o servidor de jogo (o RCC manda o próprio prefixo) ou o
# onGameLoaded que o Mocktail reporta.
while [ "$decorrido" -lt "$ENTRAR" ]; do
    if [ -n "$log" ]; then
        if grep -aq "Server RobloxGitHash\|onGameLoaded()" "$log"; then
            diz "no jogo: place $PLACE_ID"
            grep -ah "Server RobloxGitHash\|Server Prefix\|onGameLoaded()" "$log" |
                tail -3 | sed 's/^/    /'
            exit 0
        fi
        if grep -aq "\[FATAL\]\|window closed, shutting down" "$log"; then
            erro "o cliente abortou antes de entrar no jogo:"
            grep -ah "\[FATAL\]" "$log" | tail -3 | sed 's/^/    /'
            exit 1
        fi
    fi
    if ! pgrep -x Main >/dev/null 2>&1; then
        erro "o processo do cliente morreu; veja $log"
        exit 1
    fi
    sleep 1
    decorrido=$((decorrido + 1))
done

erro "cliente abriu mas não entrou no jogo em ${ENTRAR}s"
if [ -n "$log" ]; then
    diz "últimas linhas de $log:"
    tail -25 "$log" | sed 's/^/    /'
fi
exit 1

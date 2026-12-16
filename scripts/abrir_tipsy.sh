#!/usr/bin/env bash
# Abre o Tipsy e entra direto no Natural Disaster Survival (ou outro placeId).
#
# Uso:
#   scripts/abrir_tipsy.sh                  # abre e entra no place 189707 (Natural Disaster Survival)
#   scripts/abrir_tipsy.sh 123974602339071  # abre outro placeId
#   scripts/abrir_tipsy.sh --restart        # fecha instância anterior e abre de novo
#   scripts/abrir_tipsy.sh --status         # mostra se o cliente está vivo
#
# Variáveis de ambiente:
#   PLACE_ID   placeId alvo (default: 189707 = Natural Disaster Survival)
#   ESPERA     segundos máximos para carregar libroblox.so (default: 90)
#   ENTRAR     segundos máximos esperando entrar no servidor (default: 90)
#   TIPSY_BIN  caminho do binário tipsy (default: tipsy no PATH)
#   LOG_TIPSY  arquivo de saída do launcher (default: /tmp/tipsy_launch.log)

set -u

PLACE_ID="${PLACE_ID:-189707}"
ESPERA="${ESPERA:-90}"
ENTRAR="${ENTRAR:-90}"
TIPSY_BIN="${TIPSY_BIN:-$(command -v tipsy || echo /usr/bin/tipsy)}"
LOG_TIPSY="${LOG_TIPSY:-/tmp/tipsy_launch.log}"
DIR_APP_LOGS="${XDG_DATA_HOME:-$HOME/.local/share}/tipsy/app-data/com.roblox.client/files/appData/logs"

REINICIAR=0
ESPERAR_JOIN=1

diz() { printf '[tipsy %s] %s\n' "$(date +%H:%M:%S)" "$*"; }
erro() { printf '[tipsy %s] ERRO: %s\n' "$(date +%H:%M:%S)" "$*" >&2; }

pid_cliente() {
    local p
    for p in /proc/[0-9]*/maps; do
        [ -r "$p" ] || continue
        if grep -q "libroblox\.so" "$p" 2>/dev/null; then
            p=${p#/proc/}
            echo "${p%/maps}"
            return 0
        fi
    done
    return 1
}

matar_cliente() {
    local pid exe killed=0
    for p in /proc/[0-9]*; do
        pid=${p#/proc/}
        [ "$pid" = "$$" ] && continue
        exe=$(readlink "$p/exe" 2>/dev/null) || continue
        case "$exe" in
            */tipsy|*/tipsy-gui)
                kill -TERM "$pid" 2>/dev/null && killed=1
                ;;
            *)
                if grep -q "libroblox\.so" "$p/maps" 2>/dev/null; then
                    kill -TERM "$pid" 2>/dev/null && killed=1
                fi
                ;;
        esac
    done
    if [ "$killed" = 1 ]; then
        sleep 2
        for p in /proc/[0-9]*; do
            pid=${p#/proc/}
            [ "$pid" = "$$" ] && continue
            exe=$(readlink "$p/exe" 2>/dev/null) || continue
            case "$exe" in
                */tipsy|*/tipsy-gui)
                    kill -KILL "$pid" 2>/dev/null
                    ;;
                *)
                    if grep -q "libroblox\.so" "$p/maps" 2>/dev/null; then
                        kill -KILL "$pid" 2>/dev/null
                    fi
                    ;;
            esac
        done
        sleep 1
    fi
}

log_app_recente() {
    local desde=$1
    find "$DIR_APP_LOGS" -maxdepth 1 -name '*.log' -newermt "@$desde" -printf '%T@ %p\n' 2>/dev/null |
        sort -n | tail -1 | cut -d' ' -f2-
}

while [ $# -gt 0 ]; do
    case "$1" in
        --status)
            if pid=$(pid_cliente); then
                exe=$(readlink "/proc/$pid/exe" 2>/dev/null || echo "?")
                echo "cliente vivo (pid $pid, exe $exe)"
                exit 0
            else
                echo "cliente parado"
                exit 1
            fi
            ;;
        -r|--restart)
            REINICIAR=1
            ;;
        --no-wait-join)
            ESPERAR_JOIN=0
            ;;
        -h|--help)
            sed -n '2,15p' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        [0-9]*)
            PLACE_ID="$1"
            ;;
        *)
            erro "opção desconhecida: $1"
            exit 2
            ;;
    esac
    shift
done

if ! [ -x "$TIPSY_BIN" ]; then
    erro "binário tipsy não encontrado: $TIPSY_BIN"
    exit 1
fi

if pid=$(pid_cliente); then
    if [ "$REINICIAR" = 1 ]; then
        diz "fechando instância anterior (pid $pid)"
        matar_cliente
    else
        diz "cliente já está rodando (pid $pid); use --restart para reabrir"
        exit 0
    fi
fi

URI="roblox://experiences/start?placeId=$PLACE_ID"
inicio=$(date +%s)
diz "abrindo $TIPSY_BIN launch \"$URI\""
: > "$LOG_TIPSY"
setsid "$TIPSY_BIN" launch "$URI" >"$LOG_TIPSY" 2>&1 </dev/null &
lancador=$!

decorrido=0
pid=""
while [ "$decorrido" -lt "$ESPERA" ]; do
    if pid=$(pid_cliente); then
        break
    fi
    if ! kill -0 "$lancador" 2>/dev/null && [ "$decorrido" -gt 2 ]; then
        erro "tipsy saiu antes de carregar libroblox.so (veja $LOG_TIPSY):"
        tail -20 "$LOG_TIPSY" | sed 's/^/    /' >&2
        exit 1
    fi
    sleep 1
    decorrido=$((decorrido + 1))
done

if [ -z "$pid" ]; then
    erro "libroblox.so não carregou em ${ESPERA}s (veja $LOG_TIPSY):"
    tail -20 "$LOG_TIPSY" | sed 's/^/    /' >&2
    exit 1
fi

diz "cliente vivo (pid $pid, libroblox.so carregado em ${decorrido}s)"

if [ "$ESPERAR_JOIN" = 0 ]; then
    exit 0
fi

decorrido_join=0
while [ "$decorrido_join" -lt "$ENTRAR" ]; do
    app_log=$(log_app_recente $((inicio - 2)))
    if [ -n "$app_log" ]; then
        if grep -aq "onGameLoaded: placeId:${PLACE_ID}\." "$app_log" &&
           grep -aq "Server RobloxGitHash" "$app_log"; then
            diz "entrou no jogo! placeId=$PLACE_ID (log: $app_log)"
            grep -ah "Server RobloxGitHash\|Server Prefix\|onGameLoaded: placeId:${PLACE_ID}\." "$app_log" |
                tail -3 | sed 's/^/    /'
            exit 0
        fi
    fi
    if ! kill -0 "$pid" 2>/dev/null; then
        erro "o processo do cliente (pid $pid) fechou antes de entrar no jogo"
        [ -n "$app_log" ] && tail -20 "$app_log" | sed 's/^/    /' >&2
        tail -20 "$LOG_TIPSY" | sed 's/^/    /' >&2
        exit 1
    fi
    sleep 1
    decorrido_join=$((decorrido_join + 1))
done

erro "cliente abriu (pid $pid), mas não confirmou entrada no place $PLACE_ID em ${ENTRAR}s"
[ -n "${app_log:-}" ] && tail -20 "$app_log" | sed 's/^/    /' >&2
exit 1

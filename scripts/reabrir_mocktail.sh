#!/usr/bin/env bash
# Reabre o Mocktail e entra no jogo depois que o cliente cai.
#
# Uso:
#   scripts/reabrir_mocktail.sh            # uma vez: abre só se o cliente estiver fechado
#   scripts/reabrir_mocktail.sh --watch    # vigia e reabre a cada queda
#   scripts/reabrir_mocktail.sh --status   # só diz se o cliente está vivo
#
# Variáveis de ambiente:
#   PLACE_ID=123974602339071   jogo em que entrar
#   COOLDOWN=15                segundos entre detectar a queda e reabrir (só no --watch)
#   MAX_QUEDAS=10              reaberturas seguidas antes de desistir (só no --watch)
#   ESPERA=180                 segundos máximos para entrar no jogo
#
# Por que não é só `mocktail roblox://...`: o processo do cliente se chama `Main`,
# o launcher fica como `mocktail` e o diálogo de falha
# (`mocktail_failure_dialog --monitor`) sobrevive ao crash. Sem limpar esses restos
# a instância única recusa a nova abertura. O script confirma a entrada pelo log
# de sessão (`first game frame published ... place_id=`), não pela janela.

set -u

PLACE_ID="${PLACE_ID:-123974602339071}"
COOLDOWN="${COOLDOWN:-15}"
MAX_QUEDAS="${MAX_QUEDAS:-10}"
ESPERA="${ESPERA:-180}"

DIR_LOGS="${XDG_STATE_HOME:-$HOME/.local/state}/mocktail/logs/sessions"
LOG_SCRIPT="/tmp/mocktail_reabrir.log"
URI="roblox://experiences/start?placeId=$PLACE_ID"

VIGIAR=0
QUIETO=0

diz() {
    [ "$QUIETO" = 1 ] && return 0
    printf '[reabrir %s] %s\n' "$(date +%H:%M:%S)" "$*"
}

erro() {
    printf '[reabrir %s] ERRO: %s\n' "$(date +%H:%M:%S)" "$*" >&2
}

cliente_vivo() {
    pgrep -x Main >/dev/null 2>&1
}

pid_cliente() {
    pgrep -x Main 2>/dev/null | head -1
}

# O cliente é o processo `Main`; o diálogo de falha e o launcher órfão continuam
# vivos depois do crash e seguram a instância única. Só chamar com `Main` morto.
limpar_restos() {
    if pkill -f 'mocktail_failure_dialog' 2>/dev/null; then
        diz "fechei o diálogo de falha"
    fi
    local p
    for p in $(pgrep -x mocktail 2>/dev/null); do
        [ "$p" = "$$" ] && continue
        if kill "$p" 2>/dev/null; then
            diz "encerrei resto do mocktail (pid $p)"
        fi
    done
    sleep 1
}

# Log de sessão criado/atualizado depois de $1 (epoch), o mais novo.
log_da_tentativa() {
    find "$DIR_LOGS" -maxdepth 1 -name '*.log' -newermt "@$1" -printf '%T@ %p\n' 2>/dev/null |
        sort -n | tail -1 | cut -d' ' -f2-
}

entrou_no_jogo() {
    local log=$1
    [ -n "$log" ] || return 1
    grep -aq "first game frame published to presence" "$log" &&
        grep -aq "place_id=$PLACE_ID" "$log"
}

entrada_rejeitada() {
    local log=$1
    [ -n "$log" ] || return 1
    grep -aq "launch request rejected" "$log"
}

# Abre o Mocktail, espera o processo `Main` e confirma a entrada pelo log.
abrir_e_entrar() {
    local inicio decorrido log pid_lancador

    inicio=$(date +%s)
    diz "abrindo Mocktail -> $URI"
    if command -v setsid >/dev/null 2>&1; then
        setsid /usr/bin/mocktail --launch-uri "$URI" >"$LOG_SCRIPT" 2>&1 </dev/null &
    else
        nohup /usr/bin/mocktail --launch-uri "$URI" >"$LOG_SCRIPT" 2>&1 </dev/null &
    fi
    pid_lancador=$!

    decorrido=0
    while ! cliente_vivo; do
        if [ "$decorrido" -ge "$ESPERA" ]; then
            erro "o cliente não subiu em ${ESPERA}s (veja $LOG_SCRIPT)"
            return 1
        fi
        # Se o lançador sair, só é falha quando o log diz por quê. Uma instância
        # já aberta recebe o pedido e o launcher sai com sucesso.
        if ! kill -0 "$pid_lancador" 2>/dev/null; then
            if grep -aqi "already running" "$LOG_SCRIPT"; then
                erro "ainda há uma instância segurando o lock (veja $LOG_SCRIPT)"
                return 1
            fi
            if grep -aqi "fatal\|invalid Roblox\|error:" "$LOG_SCRIPT"; then
                erro "o Mocktail recusou abrir (veja $LOG_SCRIPT)"
                return 1
            fi
        fi
        sleep 1
        decorrido=$((decorrido + 1))
    done
    diz "cliente vivo (pid $(pid_cliente))"

    while [ "$decorrido" -lt "$ESPERA" ]; do
        log=$(log_da_tentativa $((inicio - 2)))
        if entrou_no_jogo "$log"; then
            diz "no jogo: place $PLACE_ID"
            return 0
        fi
        if entrada_rejeitada "$log"; then
            erro "o jogo recusou a entrada: $(grep -a 'launch request rejected' "$log" | tail -1 | sed 's/.*rejected: //')"
            return 1
        fi
        sleep 1
        decorrido=$((decorrido + 1))
    done

    erro "cliente abriu mas não entrou no jogo em ${ESPERA}s"
    return 1
}

# Fica de plantão: quando o `Main` some, limpa os restos e reabre.
vigiar() {
    local quedas=0 estabiliza=0 agora

    diz "vigiando o cliente (place $PLACE_ID); Ctrl-C para parar"
    while :; do
        if cliente_vivo; then
            agora=$(date +%s)
            if [ "$estabiliza" -gt 0 ] && [ "$agora" -ge "$estabiliza" ]; then
                quedas=0
                estabiliza=0
            fi
            sleep 2
            continue
        fi

        diz "cliente caiu"
        if command -v coredumpctl >/dev/null 2>&1; then
            coredumpctl list 2>/dev/null | tail -1 | sed 's/^/  último coredump: /'
        fi

        quedas=$((quedas + 1))
        if [ "$quedas" -gt "$MAX_QUEDAS" ]; then
            erro "$MAX_QUEDAS reaberturas sem o cliente se manter de pé; desisto"
            return 1
        fi
        diz "reabertura $quedas/$MAX_QUEDAS em ${COOLDOWN}s"
        sleep "$COOLDOWN"
        limpar_restos
        if abrir_e_entrar; then
            # 90s de jogo contam como recuperação; uma queda depois disso não é loop
            estabiliza=$(( $(date +%s) + 90 ))
        fi
    done
}

while [ $# -gt 0 ]; do
    case "$1" in
        -w|--watch) VIGIAR=1 ;;
        -q|--quiet) QUIETO=1 ;;
        -h|--help)
            sed -n '2,24p' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        --status)
            if cliente_vivo; then
                echo "cliente vivo (pid $(pid_cliente))"
            else
                echo "cliente parado"
                exit 1
            fi
            exit 0
            ;;
        *) erro "opção desconhecida: $1"; exit 2 ;;
    esac
    shift
done

if [ "$VIGIAR" = 1 ]; then
    vigiar
    exit $?
fi

if cliente_vivo; then
    diz "cliente já está rodando (pid $(pid_cliente)); nada a fazer"
    exit 0
fi

diz "cliente parado; reabrindo"
limpar_restos
abrir_e_entrar

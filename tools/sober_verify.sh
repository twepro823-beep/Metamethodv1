#!/usr/bin/env bash
# Abre o Sober, espera entrar no jogo e roda a bateria de verificação do
# sober_missing_features.md. Só termina com 0 quando TODAS as checagens passam.
# Uso: tools/sober_verify.sh [--retry N] [placeId]
#   --retry N   repete a bateria até N vezes (default 1) antes de desistir.
set -uo pipefail
cd "$(dirname "$0")/.."

RETRY=1
PLACE=189707
while [ $# -gt 0 ]; do
    case "$1" in
        --retry) RETRY="$2"; shift 2 ;;
        *) PLACE="$1"; shift ;;
    esac
done

BIN="${LUARIA_CLI:-$HOME/.cache/luaria-target/release/luaria-cli}"
LOG="${SOBER_LOG:-$HOME/.var/app/org.vinegarhq.Sober/data/sober/sober_logs/latest.log}"
TMP="$(mktemp -d /tmp/sober-verify.XXXXXX)"
trap 'rm -rf "$TMP"' EXIT
FAIL=0

nota() { printf '%s\n' "$*"; }
falha() { printf 'FALHOU  %s\n' "$*" >&2; FAIL=1; }

# PID do processo com o payload (memfd:sober). Pega o primeiro.
payload_pid() {
    for p in /proc/[0-9]*; do
        [ -r "$p/maps" ] || continue
        if grep -q "/memfd:sober" "$p/maps" 2>/dev/null; then
            echo "${p#/proc/}"
            return 0
        fi
    done
    return 1
}

PID=""
abrir_sober() {
    nota "[sober] encerrando instâncias anteriores..."
    flatpak kill org.vinegarhq.Sober >/dev/null 2>&1 || true
    sleep 1
    # setsid: o flatpak não pode morrer junto com este shell.
    setsid flatpak run org.vinegarhq.Sober -- "roblox://experiences/start?placeId=$PLACE" \
        >/tmp/sober-verify-launch.log 2>&1 </dev/null &
    local pid=""
    for _ in $(seq 1 120); do
        pid="$(payload_pid)" && break
        sleep 0.5
    done
    [ -n "$pid" ] || { falha "processo do Sober com payload não subiu"; return 1; }
    nota "[sober] processo vivo (pid=$pid)"
    for _ in $(seq 1 120); do
        if [ -r "$LOG" ] && tail -n 200 "$LOG" | grep -q "AvatarJoinMetrics"; then
            nota "[sober] em jogo"
            PID="$pid"
            return 0
        fi
        kill -0 "$pid" 2>/dev/null || { falha "processo $pid fechou antes de entrar no jogo"; return 1; }
        sleep 1
    done
    falha "timeout aguardando entrar no jogo"
    return 1
}

# Roda um script e devolve as linhas novas do log do cliente em $TMP/saida.
executar() {
    local script="$1" pid="$2"
    local antes
    antes=$(wc -l < "$LOG" 2>/dev/null || echo 0)
    timeout 120 "$BIN" exec "$script" --pid="$pid" >"$TMP/exec.out" 2>&1
    local rc=$?
    sleep 1.5
    tail -n +"$((antes + 1))" "$LOG" >"$TMP/saida" 2>/dev/null || : >"$TMP/saida"
    return $rc
}

esperar() { # esperar <marcador> [vezes]
    local marca="$1" n="${2:-1}"
    local achados
    achados=$(grep -c "$marca" "$TMP/saida" 2>/dev/null || true)
    [ "${achados:-0}" -ge "$n" ]
}

bateria() {
    FAIL=0
    abrir_sober || return 1
    local pid="$PID"

    nota "[1] impressão"
    if executar scripts/teste_print.lua "$pid" && esperar "LUARIA_OK_1"; then
        nota "    ok"
    else
        falha "print não apareceu no log"
    fi

    nota "[2] execução serial (GetService/Instance.new fora e dentro de callback)"
    if executar "$TMP/serial.lua" "$pid" && esperar "LUARIA_SERIAL_RESULT true" && esperar "LUARIA_CALLBACK true"; then
        nota "    ok"
    else
        falha "chamada serial falhou (GetService/Instance.new)"
    fi

    nota "[3] nativas 29/29 no Sober"
    if executar scripts/teste_nativas.lua "$pid" \
        && grep -q "sober natives: 29/29 enabled" "$TMP/exec.out" \
        && ! grep -q "missing=\[" "$TMP/exec.out" \
        && esperar "LUARIA_NATIVAS_FIM" 1 \
        && ! grep -q "FALHA" "$TMP/saida"; then
        nota "    ok"
    else
        falha "nativas incompletas: $(grep -o 'sober natives:.*' "$TMP/exec.out" | head -1)"
    fi

    nota "[4] ponte host↔jogo (sem Permission denied)"
    if executar scripts/teste_request.lua "$pid" \
        && ! grep -q "did not start" "$TMP/exec.out" \
        && esperar "LUARIA_REQ_FIM falhas=0"; then
        nota "    ok"
    else
        falha "ponte não subiu ou request falhou: $(grep -o '\[ponte\].*' "$TMP/exec.out" | head -1)"
    fi

    kill -0 "$pid" 2>/dev/null && nota "[sober] cliente vivo" || falha "cliente morreu durante a bateria"
    return $FAIL
}

cat > "$TMP/serial.lua" <<'LUA'
local P = game:GetService("Players")
local RS = game:GetService("RunService")
local t = Instance.new("Part")
local ok1 = P ~= nil and RS ~= nil and t ~= nil
local ok2 = false
RS.Heartbeat:Connect(function()
    local ok = pcall(function()
        local x = game:GetService("Players")
        local y = Instance.new("Part")
    end)
    ok2 = ok
end)
task.wait(0.5)
print("LUARIA_SERIAL_RESULT " .. tostring(ok1))
print("LUARIA_CALLBACK " .. tostring(ok2))
LUA

for tentativa in $(seq 1 "$RETRY"); do
    nota "== tentativa $tentativa/$RETRY"
    bateria && break
    [ "$tentativa" -lt "$RETRY" ] && { nota "== reiniciando"; sleep 2; }
done

if [ "$FAIL" -eq 0 ]; then
    nota "TUDO OK"
    exit 0
fi
nota "AINDA FALHA"
exit 1

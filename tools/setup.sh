#!/usr/bin/env bash
# Setup único do Luaria.
#
# Instala o executor no perfil do usuário (bin, ícone, atalho) e, com UM único
# pedido de pkexec, deixa o sistema pronto para o ptrace do cliente:
#   - kernel.yama.ptrace_scope=0  (/etc/sysctl.d/99-luaria-ptrace.conf)
#   - /etc/sudoers.d/luaria       (NOPASSWD do luaria-cli, para Sober/Flatpak)
#
# É idempotente: rodar de novo só refaz o que faltou.
#
# Uso: tools/setup.sh              (instala e oferece a parte do sistema)
#      tools/setup.sh --sem-sistema  (só o perfil do usuário, sem root)
#      tools/setup.sh --sim          (mostra o que faria, sem fazer)
#      BIN=/outro/dir tools/setup.sh (destino dos binários)
set -euo pipefail
cd "$(dirname "$0")/.."

SEM_SISTEMA=0
SIM=0
for arg in "$@"; do
    case "$arg" in
        --sem-sistema) SEM_SISTEMA=1 ;;
        --sim) SIM=1 ;;
        -h|--ajuda) sed -n '2,16p' "$0"; exit 0 ;;
        *) echo "argumento desconhecido: $arg" >&2; exit 2 ;;
    esac
done

# ------------------------------- estilo -----------------------------------
if [ -t 1 ] && [ -z "${NO_COLOR:-}" ]; then
    AZUL=$'\033[38;5;117m'   # o accent do projeto (#8CC4D4) aproximado em 256 cores
    NEG=$'\033[1m' DIM=$'\033[2m' OK=$'\033[32m'
    AVISO=$'\033[33m' ERRO=$'\033[31m' FIM=$'\033[0m'
else
    AZUL='' NEG='' DIM='' OK='' AVISO='' ERRO='' FIM=''
fi

logo() {
    cat <<EOF

${AZUL}${NEG}    L U A R I A${FIM}
    ${DIM}executor Luau · Roblox no Mocktail · Linux${FIM}
    ${DIM}setup único${FIM}
EOF
}

passo() { printf '\n  %s▸%s %s%s%s\n' "$AZUL" "$FIM" "$NEG" "$1" "$FIM"; }
feito() { printf '    %s✓%s %s\n' "$OK" "$FIM" "$1"; }
pulado() { printf '    %s·%s %s\n' "$DIM" "$FIM" "$1"; }
aviso() { printf '    %s!%s %s\n' "$AVISO" "$FIM" "$1"; }
falha() { printf '    %s✗%s %s\n' "$ERRO" "$FIM" "$1" >&2; }
rodar() {
    # mostra e executa (ou só mostra, em --sim)
    printf '    %s$ %s%s\n' "$DIM" "$*" "$FIM"
    if [ "$SIM" = 0 ]; then "$@"; fi
}

ORIGEM="${CARGO_TARGET_DIR:-$HOME/.cache/luaria-target}/release"
BIN="${BIN:-$HOME/.local/bin}"
DADOS="${XDG_DATA_HOME:-$HOME/.local/share}"
APPS="$DADOS/applications"
ICONES="$DADOS/icons/hicolor/scalable/apps"
CLI="$BIN/luaria-cli"
USUARIO="$(id -un)"

logo

# --------------------------- 1. pré-requisitos -----------------------------
passo "1/4  pré-requisitos"

for b in luaria luaria-cli; do
    if [ ! -x "$ORIGEM/$b" ]; then
        falha "falta $ORIGEM/$b"
        echo "    rode tools/build.sh primeiro" >&2
        exit 1
    fi
done
feito "binários compilados em $ORIGEM"

if [ "$SEM_SISTEMA" = 0 ]; then
    if command -v pkexec >/dev/null 2>&1; then
        feito "pkexec disponível (o pedido de senha aparece uma vez só)"
    elif command -v sudo >/dev/null 2>&1; then
        aviso "pkexec não existe; a parte do sistema vai usar sudo"
    else
        aviso "nem pkexec nem sudo; a parte do sistema será pulada"
        SEM_SISTEMA=1
    fi
fi

# ------------------------- 2. perfil do usuário ----------------------------
passo "2/4  instalando no perfil do usuário"

rodar install -d "$BIN" "$APPS" "$ICONES"
rodar install -m 0755 "$ORIGEM/luaria" "$BIN/luaria"
rodar install -m 0755 "$ORIGEM/luaria-cli" "$BIN/luaria-cli"
if [ -x "$ORIGEM/luaria-gtk" ]; then
    rodar install -m 0755 "$ORIGEM/luaria-gtk" "$BIN/luaria-gtk"
else
    pulado "luaria-gtk não compilado; a UI GTK pura fica de fora"
fi
if [ -x "$ORIGEM/luaria-mcp" ]; then
    rodar install -m 0755 "$ORIGEM/luaria-mcp" "$BIN/luaria-mcp"
else
    pulado "luaria-mcp não compilado; a aba MCP das configurações fica sem servidor"
fi
rodar install -m 0644 assets/luaria.svg "$ICONES/luaria.svg"

# PNGs para menus/docks que não leem SVG
converter_svg() { # $1 origem, $2 destino, $3 lado em px
    local origem="$1" destino="$2" lado="$3"
    if command -v rsvg-convert >/dev/null 2>&1; then
        rsvg-convert -w "$lado" -h "$lado" "$origem" -o "$destino"
    elif command -v magick >/dev/null 2>&1; then
        magick -background none "$origem" -resize "${lado}x${lado}" "$destino"
    elif command -v inkscape >/dev/null 2>&1; then
        inkscape "$origem" -w "$lado" -h "$lado" -o "$destino"
    elif python3 -c 'import cairosvg' >/dev/null 2>&1; then
        python3 -c 'import cairosvg,sys; cairosvg.svg2png(url=sys.argv[1], write_to=sys.argv[2], output_width=int(sys.argv[3]), output_height=int(sys.argv[3]))' "$origem" "$destino" "$lado"
    else
        return 1
    fi
}

PNGS=0
if [ "$SIM" = 0 ]; then
    for lado in 48 64 128 256; do
        destino="$DADOS/icons/hicolor/${lado}x${lado}/apps"
        install -d "$destino"
        if converter_svg assets/luaria.svg "$destino/luaria.png" "$lado" 2>/dev/null; then
            PNGS=$((PNGS + 1))
        else
            pulado "sem conversor de SVG; só o SVG cobre os ícones"
            break
        fi
    done
else
    printf '    %s$ converter SVG em PNG 48/64/128/256%s\n' "$DIM" "$FIM"
fi

# o .desktop tem que usar o application-id: é assim que o compositor associa
# a janela ao atalho e ao ícone (app_id no Wayland, StartupWMClass no X11)
DESKTOP="$APPS/dev.luaria.executor.desktop"
if [ "$SIM" = 0 ]; then
    rm -f "$APPS/luaria.desktop"
    cat > "$DESKTOP" <<EOF
[Desktop Entry]
Type=Application
Name=Luaria
GenericName=Script executor
Comment=Runs Luau scripts in the open Roblox client
Exec=$BIN/luaria
TryExec=$BIN/luaria
Icon=luaria
Terminal=false
Categories=Development;
Keywords=roblox;luau;script;executor;
StartupNotify=true
StartupWMClass=dev.luaria.executor
EOF
    chmod 0644 "$DESKTOP"
    command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database -q "$APPS" || true
    command -v gtk-update-icon-cache >/dev/null 2>&1 && gtk-update-icon-cache -q -t -f "$DADOS/icons/hicolor" || true
fi
feito "binários, ícone e atalho em ~/.local"

# ------------------------- 3. parte do sistema -----------------------------
passo "3/4  preparando o sistema (uma vez)"

precisa_yama=0
precisa_sudo=0
if [ -e /proc/sys/kernel/yama/ptrace_scope ]; then
    if [ "$(cat /proc/sys/kernel/yama/ptrace_scope)" != "0" ]; then
        precisa_yama=1
        pulado "Yama ptrace_scope=$(cat /proc/sys/kernel/yama/ptrace_scope) (precisa ser 0)"
    else
        feito "Yama ptrace_scope já está 0"
    fi
else
    pulado "kernel sem Yama; nada a ajustar"
fi
if [ -f /etc/sudoers.d/luaria ] && grep -Fqs "$CLI" /etc/sudoers.d/luaria; then
    feito "regra NOPASSWD do luaria-cli já existe"
else
    precisa_sudo=1
    pulado "regra NOPASSWD do luaria-cli ainda não existe"
fi

if [ "$SEM_SISTEMA" = 1 ]; then
    if [ $((precisa_yama + precisa_sudo)) -gt 0 ]; then
        aviso "parte do sistema pulada (--sem-sistema)"
    fi
elif [ $((precisa_yama + precisa_sudo)) -eq 0 ]; then
    feito "nada a fazer"
elif [ "$SIM" = 1 ]; then
    rodar pkexec bash -c '<ajustes do sistema>'
else
    if [ -t 0 ]; then
        printf '    %sAplicar agora com um único pedido de senha? [S/n]%s ' "$NEG" "$FIM"
        read -r resposta || resposta="s"
        case "$resposta" in
            n|N|nao|não|Não) SEM_SISTEMA=1 ;;
        esac
    fi
    if [ "$SEM_SISTEMA" = 0 ]; then
        # um único processo privilegiado faz tudo: uma senha só.
        helper=$(cat <<'HELPER'
set -eu
usuario="$1"; cli="$2"; yama="$3"; sudo_="$4"
if [ "$yama" = 1 ]; then
    printf '%s\n' 'kernel.yama.ptrace_scope = 0' > /etc/sysctl.d/99-luaria-ptrace.conf
    if command -v sysctl >/dev/null 2>&1; then
        sysctl -q -w kernel.yama.ptrace_scope=0
    else
        echo 0 > /proc/sys/kernel/yama/ptrace_scope
    fi
    echo "yama ok"
fi
if [ "$sudo_" = 1 ]; then
    printf '%s\n' "Defaults:$usuario !requiretty" "$usuario ALL=(root) NOPASSWD: $cli" > /etc/sudoers.d/luaria
    chmod 0440 /etc/sudoers.d/luaria
    if ! visudo -cf /etc/sudoers.d/luaria >/dev/null 2>&1; then
        rm -f /etc/sudoers.d/luaria
        echo "arquivo sudoers inválido; removido" >&2
        exit 3
    fi
    echo "sudoers ok"
fi
HELPER
        )
        if command -v pkexec >/dev/null 2>&1; then
            if pkexec bash -c "$helper" bash "$USUARIO" "$CLI" "$precisa_yama" "$precisa_sudo"; then
                feito "sistema configurado (Yama e/ou sudoers)"
            else
                aviso "pkexec não concluiu; rode de novo com sudo:"
                echo "      sudo bash -c '$helper' bash $USUARIO $CLI $precisa_yama $precisa_sudo"
            fi
        else
            if sudo bash -c "$helper" bash "$USUARIO" "$CLI" "$precisa_yama" "$precisa_sudo"; then
                feito "sistema configurado (Yama e/ou sudoers)"
            else
                aviso "sudo não concluiu"
            fi
        fi
    fi
fi

# ------------------------------- resumo ------------------------------------
passo "4/4  pronto"

printf '    %sluaria%s      UI webview      %s\n' "$NEG" "$FIM" "$BIN/luaria"
if [ -x "$BIN/luaria-gtk" ] 2>/dev/null; then
    printf '    %sluaria-gtk%s  UI GTK pura     %s\n' "$NEG" "$FIM" "$BIN/luaria-gtk"
fi
printf '    %sluaria-cli%s  linha de comando %s\n' "$NEG" "$FIM" "$BIN/luaria-cli"
if [ "$PNGS" -gt 0 ]; then
    printf '    %sícones%s      SVG + PNG 48/64/128/256\n' "$NEG" "$FIM"
fi

case ":$PATH:" in
    *":$BIN:"*) ;;
    *) aviso "$BIN não está no PATH; chame por caminho absoluto ou ajuste o PATH" ;;
esac

printf '\n    %sAbra um jogo no Mocktail e rode:%s %slaunch.sh <PlaceId>%s\n\n' \
    "$DIM" "$FIM" "$AZUL" "$FIM"

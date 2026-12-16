//! Motor do executor: conecta no cliente, resolve as âncoras, instala o hook e
//! executa scripts. É o que a CLI e a UI compartilham.

use std::path::PathBuf;

use crate::elf::Elf;
use crate::estado_jogo::{checar_folga, Identidade, MAX_NCCALLS, MAX_REJEITADOS, SLOTS_CARGA};
use crate::hook::Hook;
use crate::nativas;
use crate::ponte_layout;
use crate::ponte_nativas;
use crate::process::Alvo;
use crate::remote::Sessao;
use crate::vm::Anchors;
use crate::xref::XrefTable;

// Layout de `lua_State`: `stack` (base do array), o contador de chamadas C
// (u16) e o `tt` do TValue (+0xc) são iguais nos builds medidos; FUNÇÃO é 8.
// Os demais campos andam entre builds — ver `LayoutL`.
pub(crate) const OFF_TT: u64 = 0xC;
pub(crate) const TT_FUNCAO: u32 = 8;

/// Campos de `lua_State` que mudam de lugar entre builds. Medidos no
/// desassembly do próprio payload: em `luaD_call` o precallC grava
/// `L->base = func+1` e `ci->top = L->top + numparams*16`, o poscall grava
/// `L->top = res` / `L->base = ci->base`, e o teste de folga usa
/// `stack_last - top`. No 2.742 (3222) e no 2.746 (20836/Tipsy) os campos
/// mudam de lugar.
#[derive(Clone, Copy)]
pub(crate) struct LayoutL {
    pub stack: u64,
    pub nccalls: u64,
    pub global: u64,
    pub top: u64,
    pub base: u64,
    pub stack_last: u64,
    pub ci: u64,
    pub ci_func: u64,
    pub ci_savedpc: u64,
    pub gc_threshold: Option<u64>,
}
pub(crate) const LAYOUT_3222: LayoutL = LayoutL {
    stack: 0x30,
    nccalls: 0x58,
    global: 0x18,
    top: 0x20,
    base: 0x28,
    stack_last: 0x10,
    ci: 0x08,
    ci_func: 0x18,
    ci_savedpc: 0x10,
    gc_threshold: Some(0x8),
};
pub(crate) const LAYOUT_2746: LayoutL = LayoutL {
    stack: 0x48,
    nccalls: 0x38,
    global: 0x50,
    top: 0x60,
    base: 0x58,
    stack_last: 0x68,
    ci: 0x70,
    ci_func: 0x10,
    ci_savedpc: 0x18,
    gc_threshold: None,
};
pub(crate) const LAYOUT_2748: LayoutL = LayoutL {
    stack: 0x70,
    nccalls: 0x30,
    global: 0x68,
    top: 0x80,
    base: 0x78,
    stack_last: 0x60,
    ci: 0x58,
    ci_func: 0x10,
    ci_savedpc: 0x18,
    gc_threshold: Some(0x30),
};
pub(crate) const LAYOUT_PADRAO: LayoutL = LayoutL {
    stack: 0x30,
    nccalls: 0x58,
    global: 0x18,
    top: 0x28,
    base: 0x20,
    stack_last: 0x08,
    ci: 0x10,
    ci_func: 0x08,
    ci_savedpc: 0x20,
    gc_threshold: None,
};
/// Roblox 2.749.1427 (payload 24086), medido offline por desmonte de
/// `luaD_call`/`luau_precall`/`luaD_reallocstack`. Ainda NÃO validado ao vivo:
/// só é usado com `LUARIA_LAYOUT_24086=1`. `gc_threshold` ainda não medido.
pub(crate) const LAYOUT_24086: LayoutL = LayoutL {
    stack: 0x50,
    nccalls: 0x18,
    global: 0x48,
    top: 0x60,
    base: 0x58,
    stack_last: 0x40,
    ci: 0x38,
    ci_func: 0x08,
    ci_savedpc: 0x20,
    gc_threshold: None,
};

/// Restaura `identity` e `capabilities` da thread do jogo ao sair de
/// `fase_remota`, para não deixar a thread sequestrada rodando com identidade 8.
struct RestaurarCaps<'a> {
    alvo: &'a Alvo,
    addr_caps: u64,
    addr_id: u64,
    caps_antes: u64,
    id_antes: u32,
}

impl Drop for RestaurarCaps<'_> {
    fn drop(&mut self) {
        let _ = self.alvo.escrever(self.addr_caps, &self.caps_antes.to_le_bytes());
        let _ = self.alvo.escrever(self.addr_id, &self.id_antes.to_le_bytes());
    }
}

/// Eleva temporariamente `G->GCthreshold` para impedir `luaC_step` ->
/// `luaD_shrinkstack(L)` enquanto `L->stack` não pode ser realocado.
struct PausaGc<'a> {
    alvo: &'a Alvo,
    addr: u64,
    anterior: u64,
}

impl<'a> PausaGc<'a> {
    fn entrar(alvo: &'a Alvo, g: u64, off_gc: Option<u64>, log: &mut Vec<String>) -> Option<Self> {
        let off = off_gc?;
        if g <= 0x1000 {
            return None;
        }
        let addr = g + off;
        let anterior = alvo.u64_em(addr).ok()?;
        let teto = 0x7fff_ffff_ffff_ffffu64;
        if let Err(e) = alvo.escrever(addr, &teto.to_le_bytes()) {
            log.push(format!("gc pause skipped ({addr:#x}): {e}"));
            return None;
        }
        Some(Self { alvo, addr, anterior })
    }
}

impl Drop for PausaGc<'_> {
    fn drop(&mut self) {
        let _ = self.alvo.escrever(self.addr, &self.anterior.to_le_bytes());
    }
}

// Capability neste build (medida por payload, ver docs/architecture.md): o Proto
// guarda em +0x40 um PONTEIRO para a máscara, e a VM calcula as caps efetivas do
// código em execução como `caps_da_thread & *[proto+0x40]`. O chunk sai do
// `luau_load` com o campo zerado em todos os Protos e o cliente então usa a
// máscara padrão — que neste payload é 0, negando toda capability. O motor grava
// `u64::MAX` no slot abaixo e aponta cada Proto do chunk para ele.
pub(crate) const OFF_CAPS_OBJ: u64 = 0x758;
// Endereço do mmap do chunk, gravado na página do stub: um Motor novo no mesmo
// processo (UI reaberta, reconexão) readota a região em vez de vazar 2 MB por anexo.
pub(crate) const OFF_REGIAO: u64 = 0x760;
// Página de código e anel da ponte host→jogo (`ponte_nativas`/`ponte_layout`). Ficam no
// stub para a adoção de um hook já instalado reencontrar os mesmos endereços.
pub(crate) const OFF_PONTE_PAGINA: u64 = 0x768;
pub(crate) const OFF_PONTE_ANEL: u64 = 0x770;

/// Identidade/elevação pedida por `LUARIA_IDENTIDADE`. Sem a variável, eleva para 8
/// (validado ao vivo em 25/10: `GetService("Players")` e `Instance.new` passam a
/// funcionar). `0` desliga e mantém o chunk sandboxed.
pub(crate) fn identidade_pedida() -> u32 {
    identidade_de(std::env::var("LUARIA_IDENTIDADE").ok().as_deref())
}

const IDENTIDADE_PADRAO: u32 = 8;

/// Valor ilegível vira 0 (sem elevação): nunca liga escrita em memória por engano.
fn resolver_simbolo_modulo(pid: i32, substr: &str, simbolo: &str) -> Option<u64> {
    let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).ok()?;
    let mut base_mod = None;
    let mut path_mod = None;
    for linha in maps.lines() {
        if !linha.contains(substr) {
            continue;
        }
        let mut partes = linha.split_whitespace();
        let range = partes.next()?;
        let _perms = partes.next()?;
        let offset = partes.next()?;
        let _dev = partes.next()?;
        let _inode = partes.next()?;
        let path = partes.collect::<Vec<_>>().join(" ");
        if offset == "00000000" && !path.is_empty() {
            let ini = range.split('-').next()?;
            base_mod = u64::from_str_radix(ini, 16).ok();
            path_mod = Some(path);
            break;
        }
    }
    let base = base_mod?;
    let elf = crate::elf::Elf::open(&path_mod?).ok()?;
    let first_vaddr = elf.load_segments().next().map_or(0, |s| s.vaddr);
    let dynsym = elf.section(".dynsym")?;
    let dynstr = elf.section(".dynstr")?;
    let sym_off = dynsym.offset as usize;
    let sym_end = sym_off + dynsym.size as usize;
    let str_off = dynstr.offset as usize;
    let mut pos = sym_off;
    while pos + 24 <= sym_end && pos + 24 <= elf.data.len() {
        let st_name = u32::from_le_bytes(elf.data[pos..pos + 4].try_into().ok()?) as usize;
        let st_value = u64::from_le_bytes(elf.data[pos + 8..pos + 16].try_into().ok()?);
        if st_value != 0 {
            if let Some(nome) = crate::elf::read_cstr(&elf.data, str_off + st_name) {
                if nome == simbolo {
                    return Some(base + st_value - first_vaddr);
                }
            }
        }
        pos += 24;
    }
    None
}

fn identidade_de(v: Option<&str>) -> u32 {
    let Some(v) = v else { return IDENTIDADE_PADRAO };
    v.trim().parse::<u32>().unwrap_or(0)
}

/// Na 2.742 (`3222`), a entrada 8 (`0x203fffffffffff3f`) não inclui o bit alto de
/// `RobloxScript` (`0x1000000000000000`) presente nas identidades 3/6; combinamos
/// com a entrada 6 quando `pedida == 8` para liberar APIs como `GetPlatform`.
fn caps_para_executor(caps: &crate::caps::Caps, pedida: u32) -> Option<u64> {
    let base = caps.para_identidade(pedida)?;
    if pedida == 8 {
        Some(base | caps.para_identidade(6).unwrap_or(0))
    } else {
        Some(base)
    }
}

// Nome do chunk (C string): o f_parser faz strlen nele.
pub(crate) const OFF_NOME: u64 = 0x780;
// Fonte do probe de "estou num jogo?" — área livre antes do descritor.
pub(crate) const OFF_PROBE: u64 = 0x200;
pub(crate) const TAM_PROBE: usize = 0x100;

/// Primeira linha do chunk que pertence ao script do usuário (1-based).
///
/// O chunk é `wrapper(1) + instantâneo de arquivos(1) + prelude + código`. A UI usa isso para converter o
/// número de linha de um erro de volta para a linha do editor.
pub fn linha_do_usuario() -> usize {
    crate::prelude::completo().lines().count() + 3
}

/// Tamanho da região de dados mapeada no cliente para o chunk.
pub(crate) const TAM_REGIAO: usize = 0x80_0000;

/// Quantas vezes o motor reaproveita o freio quando a thread freada não serve
/// (o cliente sobrevive ao SIGSEGV: a chamada remota roda na thread do hook).
const TENTATIVAS: u32 = 3;

/// `LUA_MINSTACK` do Luau: slots que o `luaD_precall` de uma função C exige
/// livres acima do topo, senão cresce a pilha (e crescer no meio da chamada
/// remota deixa ponteiros do cliente para a pilha antiga).
const LUA_MINSTACK_SLOTS: u64 = 20;

// Endereços medidos no payload de referência; usados **só** pelas estratégias
// 1 e 3 de `LUARIA_EST`, sempre conferidos por prólogo antes do uso
// (`conferir_prologo`), então payload novo falha alto. O caminho padrão
// (estratégia 2) usa só âncoras resolvidas dinamicamente de cada payload.
pub(crate) const FN_CORPO_CALL: u64 = 0x66e_8721; // corpo de luaD_call: luaD_precall + luaV_execute
pub(crate) const FN_PRECALL: u64 = 0x27_31d87; // luaD_precall(L, func, nresults)
pub(crate) const FN_EXECUTAR: u64 = 0x27_356c3; // luaV_execute(L)

// No `loadsafe` o resultado do verificador de assinatura é comparado com 1 e, se bater, o load morre com "bytecode corrupted". Chunks
// abaixo de 0x118 bytes nunca chegam à verificação de verdade; a partir daí ela
// roda e recusa qualquer bytecode sem assinatura da Roblox. Como não dá para
// assinar, trocamos a constante do compare por um valor que o verificador nunca
// devolve (ele só retorna 0 ou 1) e o undump segue normalmente. O endereço do
// compare é achado por `achar_site_verificacao` em cada payload.
const BYTES_VERIFICACAO: [u8; 4] = [0x83, 0xf8, 0x01, 0x75];
const BYTES_VERIFICACAO_PATCH: [u8; 4] = [0x83, 0xf8, 0x7f, 0x75];
/// Tamanho a partir do qual o `loadsafe` executa a verificação de assinatura.
const TAM_MIN_VERIFICACAO: usize = 0x118;

/// Estratégia de chamada remota pedida por `LUARIA_EST`. Padrão 2: chama a
/// `luaD_call` que foi resolvida do payload ativo (âncora dinâmica). 1 e 3
/// dependem de endereços medidos por payload e falham alto em payload novo.
pub(crate) fn estrategia_pedida() -> u32 {
    std::env::var("LUARIA_EST").ok().and_then(|v| v.parse::<u32>().ok()).unwrap_or(2)
}

pub(crate) fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect::<Vec<_>>().join(" ")
}

/// Acha o VA do compare do verificador de assinatura no payload ativo.
///
/// Estrutura medida (ver `dispensar_verificacao`): na cadeia de chamadas do
/// `luau_load`, uma função chama o verificador — que tem **um único** chamador
/// em todo o binário — e faz `cmp eax,1; jne` logo em seguida; a mesma função
/// compara o tamanho do chunk com 0x118, o teto a partir do qual a verificação
/// roda. Achado por estrutura, não por offset: payload novo resolve sozinho
/// (ou não acha nada e a conexão falha alto, em vez de patchear endereço
/// errado).
pub fn achar_site_verificacao(elf: &Elf, tabela: &XrefTable, indice: &crate::eh_frame::Indice) -> Option<u64> {
    const PROFUNDIDADE: usize = 4;
    const LIMITE: usize = 300;
    let Some((load, wrapper)) = crate::vm::resolve_luau_load(elf, tabela) else {
        return None;
    };
    let mut fila: std::collections::VecDeque<(u64, usize)> =
        std::collections::VecDeque::from([(load, 0), (wrapper, 0)]);
    let mut vistos: std::collections::HashSet<u64> = std::collections::HashSet::new();
    let mut achados: Vec<u64> = Vec::new();
    while let Some((f, d)) = fila.pop_front() {
        if !vistos.insert(f) || d >= PROFUNDIDADE || vistos.len() > LIMITE {
            continue;
        }
        for (_, dest) in crate::scan::direct_calls(elf, f, 0x10000) {
            if let Some(g) = indice.inicio(dest).or(Some(dest)) {
                fila.push_back((g, d + 1));
            }
        }
        if let Some(s) = site_na_funcao(elf, tabela, indice, f) {
            achados.push(s);
        }
    }
    achados.into_iter().next()
}

/// Procura, dentro de uma função, o par `call verificador` + `cmp eax,1; jne`
/// com a comparação de 0x118 na mesma função e xref único no verificador.
fn site_na_funcao(
    elf: &Elf,
    tabela: &XrefTable,
    indice: &crate::eh_frame::Indice,
    f: u64,
) -> Option<u64> {
    let fim = indice.fim(f).unwrap_or(f + 0x400).max(f + 0x400);
    let ini_off = elf.va_to_off(f)? as usize;
    let fim_off = elf.va_to_off(fim)? as usize;
    if fim_off > elf.data.len() || ini_off >= fim_off {
        return None;
    }
    let corpo = &elf.data[ini_off..fim_off];
    let teto = (TAM_MIN_VERIFICACAO as u32).to_le_bytes();
    let compara_teto = corpo.windows(4).any(|w| w == teto);
    for off in 0..corpo.len().saturating_sub(4) {
        // `cmp r/m32, 1` = 83 /7 ib com mod=11 (modrm 0xF8..0xFF) e `jne` curto
        if corpo[off] != 0x83 || !(0xF8..=0xFF).contains(&corpo[off + 1]) {
            continue;
        }
        if corpo[off + 2] != 0x01 || corpo[off + 3] != 0x75 {
            continue;
        }
        let s = f + off as u64;
        // `call rel32` antes do compare (colado em s-5, ou com `xor r15d,r15d` de 3 bytes no meio na 2.746)
        let mut alvo_call = None;
        for pad in [0u64, 2, 3, 4] {
            if s >= 5 + pad && elf.bytes_at(s - 5 - pad, 1) == Some(&[0xE8][..]) {
                if let Some(rel) = elf.u32_at(s - 4 - pad) {
                    let cand = (s as i64 - pad as i64 + rel as i32 as i64) as u64;
                    let eh_inicio = indice.inicio(cand) == Some(cand)
                        || (indice.inicio(cand).is_none()
                            && elf.bytes_at(cand, 4) == Some(&[0x55, 0x48, 0x89, 0xE5][..]));
                    if eh_inicio && tabela.chamadores(cand).len() == 1 {
                        alvo_call = Some(cand);
                        break;
                    }
                }
            }
        }
        let Some(alvo) = alvo_call else {
            continue;
        };
        // No layout antigo o próprio chamador compara o tamanho com 0x118. No
        // 3222 a comparação desceu para dentro do verificador; na 2.746 o
        // verificador tem chamador único dentro do leitor de bytecode sem 0x118 literal.
        if compara_teto || funcao_tem_teto(elf, indice, alvo, 3) || off + 0x40 < corpo.len() {
            return Some(s);
        }
    }
    None
}

/// O `loadsafe` deste build aplica `remap` no array de código? Se aplica, o
/// chunk tem de chegar na forma serializada (*wire*); se não, na forma *mem*.
/// A prova é uma referência RIP-relativa à tabela `remap` dentro do `loadsafe`.
fn carga_em_wire(
    elf: &Elf,
    tabela: &XrefTable,
    indice: &crate::eh_frame::Indice,
    anchors: &Anchors,
    t: &crate::opcodes::Tabelas,
) -> bool {
    if !anchors.luau_load_moderno {
        return false;
    }
    let Some(loadsafe) = anchors.luau_load_wrapper else { return false };
    let refs = tabela.referencias(t.remap);
    let contem = |f: u64| -> bool {
        let Some(fim) = indice.fim(f) else { return false };
        refs.iter().any(|&origem| origem >= f && origem < fim)
    };
    if contem(loadsafe) {
        return true;
    }
    let len = indice.fim(loadsafe).map(|fim| fim.saturating_sub(loadsafe) as usize).unwrap_or(0x1000);
    crate::scan::direct_calls(elf, loadsafe, len)
        .into_iter()
        .any(|(_, dest)| contem(dest))
}

/// Procura a constante 0x118 (teto da verificação de assinatura) em `f` ou, até
/// `profundidade` níveis, nas funções que `f` chama diretamente.
fn funcao_tem_teto(elf: &Elf, indice: &crate::eh_frame::Indice, f: u64, profundidade: usize) -> bool {
    if profundidade == 0 {
        return false;
    }
    let Some(fim) = indice.fim(f) else { return false };
    let (Some(ini_off), Some(fim_off)) = (elf.va_to_off(f), elf.va_to_off(fim)) else {
        return false;
    };
    let (ini_off, fim_off) = (ini_off as usize, fim_off as usize);
    if ini_off >= fim_off || fim_off > elf.data.len() {
        return false;
    }
    let teto = (TAM_MIN_VERIFICACAO as u32).to_le_bytes();
    if elf.data[ini_off..fim_off].windows(4).any(|w| w == teto) {
        return true;
    }
    crate::scan::direct_calls(elf, f, 0x4000)
        .into_iter()
        .any(|(_, dest)| indice.inicio(dest) == Some(dest) && funcao_tem_teto(elf, indice, dest, profundidade - 1))
}

pub struct Motor {
    pub pid: i32,
    pub alvo: Alvo,
    pub elf: Elf,
    pub anchors: Anchors,
    pub hook: Option<Hook>,
    /// Estados já identificados como LuaApp, com validade (ver `estado_jogo`).
    pub estados: std::cell::RefCell<crate::estado_jogo::Estados>,
    pub identidade: crate::estado_jogo::Identidade,
    /// Região mmap no cliente onde o chunk é escrito (0 = ainda não criada).
    pub regiao: std::cell::Cell<u64>,
    /// Anel da ponte host↔jogo criado por `preparar_ponte` (0 = ainda não criado).
    pub ponte_anel: std::cell::Cell<u64>,
    /// VAs das tabelas `remap`/`oplen` do build, descobertas no payload
    /// (None = ainda não procurado).
    pub tabelas: std::cell::Cell<Option<crate::opcodes::Tabelas>>,
    /// VA do compare do verificador de assinatura, descoberto no payload.
    pub site_verificacao: Option<u64>,
    /// O carregador deste build espera os bytes *wire* (o `loadsafe` aplica
    /// `remap` internamente), e não os bytes *mem*.
    pub carga_wire: bool,
    /// Tabela identidade→capabilities resolvida do payload e deslocamentos do
    /// bloco de thread. `None` = payload sem a função reconhecível: a thread
    /// segue sandboxed (ver `caps.rs`).
    pub caps: Option<crate::caps::Caps>,
    pub indice: crate::eh_frame::Indice,
    /// Primeiros bytes da seção de código do último chunk compilado: serve para
    /// localizar o campo `code` do Proto em runtime (o offset muda por build).
    pub assinatura: std::cell::RefCell<Vec<u8>>,
    /// A última execução foi delegada a `sudo metamethod-cli` (Sober sem root).
    /// Quem delegou não pode servir a ponte: `/proc/<pid>/mem` do Flatpak só
    /// abre no processo elevado, que já a serve por conta própria.
    delegou: std::cell::Cell<bool>,
}

#[derive(Debug)]
pub enum ErroMotor {
    SemCliente,
    SemPayload(String),
    SemAncoras,
    Io(String),
    Compilacao(i32),
    TempoEsgotado,
    /// A thread freada pertence ao LuaApp (tela inicial), não a um jogo.
    ForaDoJogo,
    /// A pilha dessa `lua_State` não comporta as nativas + o quadro do chunk.
    /// Não é erro fatal: outra thread (corrotina já crescida) serve.
    PoucaPilha,
    /// Thread do CoreScript VM (identidade 3); prefere capturar a VM do jogo (identidade 2).
    CoreScriptVm,
}

impl std::fmt::Display for ErroMotor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ErroMotor::SemCliente => write!(f, "Roblox client (Tipsy/Mocktail) is not open"),
            ErroMotor::SemPayload(e) => write!(f, "unreadable payload: {e}"),
            ErroMotor::SemAncoras => write!(f, "VM anchors not resolved in this payload"),
            ErroMotor::Io(e) => write!(f, "memory failure: {e}"),
            ErroMotor::Compilacao(s) => write!(f, "the chunk did not compile (status {s})"),
            ErroMotor::TempoEsgotado => write!(f, "no script load in 120s"),
            ErroMotor::ForaDoJogo => write!(f, "LuaApp state, not a game"),
            ErroMotor::PoucaPilha => write!(f, "the Lua thread has too little stack headroom"),
            ErroMotor::CoreScriptVm => write!(f, "CoreScript VM thread (identity 3); waiting for Game VM"),
        }
    }
}

/// Zera o flag de pausa do hook do Luaria em `off`. Sem hook nosso ali, não faz nada.
fn soltar_hook(alvo: &Alvo, off: u64) {
    if let Ok(h) = Hook::adotar(alvo, off) {
        h.liberar(alvo).ok();
    }
}

/// Sem isso, um luaria morto no meio da execução deixa o freio armado e a thread
/// do jogo presa no laço do stub. Erro é ignorado: se o processo morreu, não há
/// o que soltar.
impl Drop for Motor {
    fn drop(&mut self) {
        self.despedir();
    }
}

impl Motor {
    /// Restaura o prólogo original dos hooks, não só desarma o freio.
    ///
    /// Só desarmar deixa o salto para o stub instalado: depois de sair do jogo,
    /// o LuaApp passa pelo stub em cada `luaD_call` e um anexo novo pode
    /// reaproveitar a mesma página com o stub de outra função. Bounded: se uma
    /// thread estiver dentro do prólogo/stub, tenta de novo algumas vezes e
    /// então só desarma.
    pub fn despedir(&mut self) {
        if let Ok(off) = self.offset_freio() {
            if let Ok(h) = Hook::adotar(&self.alvo, off) {
                if h.desinstalar(&self.alvo, &self.elf).is_err() {
                    h.liberar(&self.alvo).ok();
                }
            }
        }
        if let Some(h) = self.hook.take() {
            if h.desinstalar(&self.alvo, &self.elf).is_err() {
                h.liberar(&self.alvo).ok();
            }
        }
    }

    /// Conecta no processo vivo e resolve tudo que depende da versão do payload.
    pub fn conectar() -> Result<Motor, ErroMotor> {
        Self::conectar_excluindo(&[])
    }

    /// `excluidos` são pids de clientes que já têm motor: não os escolhe de novo.
    pub fn conectar_excluindo(excluidos: &[i32]) -> Result<Motor, ErroMotor> {
        let pid = crate::process::escolher_candidato(&crate::process::candidatos_payload(), excluidos)
            .ok_or(ErroMotor::SemCliente)?;
        Self::conectar_pid(pid)
    }

    pub fn conectar_pid(pid: i32) -> Result<Motor, ErroMotor> {
        let alvo = Alvo::novo(pid).map_err(|e| ErroMotor::Io(e.to_string()))?;
        let elf = Elf::open(&alvo.caminho).map_err(|e| ErroMotor::SemPayload(e.to_string()))?;
        let tabela = XrefTable::build(&elf);
        let anchors = crate::vm::resolve_com(&elf, &tabela);
        if anchors.luau_load.is_none() || anchors.lua_d_call.is_none() {
            return Err(ErroMotor::SemAncoras);
        }
        let indice = crate::eh_frame::Indice::novo(&elf);
        let base = alvo.base;
        Self::validar_ancoras(&alvo, &elf, &indice, &anchors)?;
        // Descobertas dependentes do payload ativo: as tabelas de
        // embaralhamento de opcodes e o site do verificador de assinatura.
        // Falham alto na conexão — sem elas não há execução possível neste
        // payload.
        let tabelas = crate::opcodes::achar_tabelas_luau(&elf)
            .map_err(|e| ErroMotor::Io(format!("scramble tables: {e}")))?;
        let site = achar_site_verificacao(&elf, &tabela, &indice);
        let carga_wire = carga_em_wire(&elf, &tabela, &indice, &anchors, &tabelas);
        let mut caps = crate::caps::resolver(&elf);
        let eh_2748 = anchors.lua_d_call.is_some_and(|va| {
            elf.bytes_at(va, 0x30)
                .is_some_and(|b| b.windows(5).any(|w| w == [0x8B, 0x47, 0x30, 0xFF, 0xC0]))
        }) || alvo.eh_sober;
        let eh_2746 = !eh_2748
            && (anchors.lua_d_call.is_some_and(|va| {
                elf.bytes_at(va, 0x30)
                    .is_some_and(|b| b.windows(5).any(|w| w == [0x8B, 0x47, 0x38, 0xFF, 0xC0]))
            }) || alvo.caminho.contains("tipsy")
                || alvo.caminho.contains("/20836-"));
        if eh_2748 {
            if let Some(ref mut c) = caps {
                c.threaddata = 0x48;
                c.identidade = 0x30;
                c.capabilities = 0x48;
            }
        } else if eh_2746 {
            if let Some(ref mut c) = caps {
                c.threaddata = 0x08;
                c.identidade = 0x70;
                c.capabilities = 0xA0;
            }
        }
        let motor = Motor {
            pid,
            alvo,
            elf,
            anchors,
            hook: None,
            indice,
            estados: Default::default(),
            regiao: Default::default(),
            ponte_anel: Default::default(),
            tabelas: std::cell::Cell::new(Some(tabelas)),
            site_verificacao: site,
            carga_wire,
            caps,
            identidade: Identidade {
                pid,
                inicio: crate::process::inicio_do_processo(pid).unwrap_or(0),
                base,
            },
            assinatura: Default::default(),
            delegou: Default::default(),
        };
        // luaria anterior pode ter morido com o freio armado: solta antes de usar
        if !motor.alvo.eh_sober {
            if let Ok(off) = motor.offset_freio() {
                soltar_hook(&motor.alvo, off);
            }
        }
        // O 2.749 (24086) foi medido offline, mas nunca validado ao vivo: o
        // layout só entra com opt-in explícito, para o motor recusar em vez de
        // executar com um layout não comprovado.
        if motor.eh_24086() && std::env::var("LUARIA_LAYOUT_24086").is_err() {
            return Err(ErroMotor::Io(
                "payload 2.749 (24086): layout medido mas ainda não validado ao vivo; \
                 abra com LUARIA_LAYOUT_24086=1 para testar"
                    .into(),
            ));
        }
        Ok(motor)
    }

    pub fn caminho_payload(&self) -> PathBuf {
        PathBuf::from(&self.alvo.caminho)
    }

    /// (só viu LuaApp, PlaceId) para a UI classificar o cliente sem anexar.
    pub fn estado_cliente(&self) -> (bool, Option<u64>) {
        let estados = self.estados.borrow();
        (estados.so_menu(), estados.place())
    }

    /// True quando a última execução rodou via `sudo metamethod-cli` (Sober sem
    /// root): a ponte já é servida pelo processo elevado e quem delegou não
    /// deve tentar abrir `/proc/<pid>/mem` de novo.
    pub fn foi_delegado(&self) -> bool {
        self.delegou.get()
    }

    /// Anel da ponte jogo→host, lido do stub do freio. `None` antes da primeira execução
    /// nossa neste processo ou se o endereço gravado não aponta mais para um anel válido.
    pub fn anel_ponte(&self) -> Option<u64> {
        let cached = self.ponte_anel.get();
        if self.anel_valido(cached) {
            return Some(cached);
        }
        if self.alvo.eh_sober {
            let mb = crate::mailbox::encontrar_cauda_bss(&self.alvo, crate::mailbox::TAM_MAILBOX).ok()?;
            if self.alvo.u64_em(mb + crate::mailbox::OFF_MAGIC).ok() != Some(crate::mailbox::MAILBOX_MAGIC) {
                return None;
            }
            let anel = self.alvo.u64_em(mb + crate::mailbox::OFF_SCRATCH).ok().filter(|a| *a != 0)?;
            return self.anel_valido(anel).then_some(anel);
        }
        let stub = Hook::adotar(&self.alvo, self.offset_freio().ok()?).ok()?.stub;
        let anel = self.alvo.u64_em(stub + OFF_PONTE_ANEL).ok().filter(|a| *a != 0)?;
        self.anel_valido(anel).then_some(anel)
    }

    /// Monta o mapa de opcodes deste build a partir das tabelas estáticas.
    ///
    /// As tabelas `remap`/`oplen` foram descobertas no payload na conexão
    /// (`opcodes::achar_tabelas_luau`); o mapa sai delas, sem leitura do
    /// processo vivo — é o mesmo domínio de bytes que as tabelas de despacho
    /// vivas usam (validado por igualdade de conjuntos nos builds medidos).
    pub fn mapa_opcodes(&self) -> Result<crate::opcodes::Mapa, ErroMotor> {
        let Some(t) = self.tabelas.get() else {
            return Err(ErroMotor::Io("scramble tables not found in this payload".into()));
        };
        let mapa = crate::opcodes::Mapa::das_tabelas(&self.elf, &t)
            .map_err(|e| ErroMotor::Io(format!("opcode map: {e}")))?;
        Ok(mapa.para_carga(self.carga_wire))
    }

    /// Instala o hook (idempotente) e devolve a página de trabalho.
    pub fn garantir_hook(&mut self) -> Result<Hook, ErroMotor> {
        let off = self.anchors.luau_load.ok_or(ErroMotor::SemAncoras)?;
        if let Some(h) = &self.hook {
            return Ok(h.clone());
        }
        let mut instalado = None;
        for tentativa in 1..=12 {
            match Hook::adotar(&self.alvo, off) {
                Ok(h) => {
                    instalado = Some(h);
                    break;
                }
                Err(_) => match Hook::instalar(&self.alvo, &self.elf, off, None, true) {
                    Ok(h) => {
                        instalado = Some(h);
                        break;
                    }
                    // função quente: espera ela sair dos bytes e tenta de novo
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(60 * tentativa));
                    }
                    Err(e) => return Err(ErroMotor::Io(e.to_string())),
                },
            }
        }
        let h = instalado.ok_or_else(|| {
            ErroMotor::Io("could not install the hook: function always running".into())
        })?;
        self.hook = Some(h.clone());
        Ok(h)
    }

    /// Executa Lua no cliente. Retorna as linhas de diagnóstico do caminho usado.
    ///
    /// O freio fica em `luaD_call` (chamada o tempo todo): quando armado, a
    /// primeira chamada de script para a thread com o `lua_State` vivo, o host
    /// aproveita a pausa, executa e solta.
    pub fn executar(&mut self, codigo: &str) -> Result<Vec<String>, ErroMotor> {
        let mut log = Vec::new();
        let r = self.executar_log(codigo, &mut log);
        if r.is_err() {
            for l in &log {
                eprintln!("[exec] {l}");
            }
        }
        r.map(|_| log)
    }

    /// Igual a `executar`, mas entrega o log mesmo em caso de erro — a UI usa
    /// isso para mostrar onde o diagnóstico parou.
    pub fn executar_com_log(&mut self, codigo: &str, log: &mut Vec<String>) -> Result<(), ErroMotor> {
        self.executar_log(codigo, log)
    }

    /// Captura um load real do jogo: freia no loadsafe e lê os
    /// argumentos + os primeiros bytes do chunk. Serve para descobrir a versão
    /// de bytecode que o payload realmente usa.
    pub fn capturar_load(&mut self, log: &mut Vec<String>) -> Result<(), ErroMotor> {
        let alvo = self.anchors.luau_load_wrapper.ok_or(ErroMotor::SemAncoras)?;
        let freio = match Hook::adotar(&self.alvo, alvo) {
            Ok(h) => h,
            Err(_) => Hook::instalar(&self.alvo, &self.elf, alvo, None, false)
                .map_err(|e| ErroMotor::Io(e.to_string()))?,
        };
        struct DesinstalarHook<'a> {
            alvo: &'a Alvo,
            elf: &'a Elf,
            hook: &'a Hook,
        }
        impl Drop for DesinstalarHook<'_> {
            fn drop(&mut self) {
                let _ = self.hook.desinstalar(self.alvo, self.elf);
            }
        }
        let _desinstalar = DesinstalarHook { alvo: &self.alvo, elf: &self.elf, hook: &freio };
        freio.desarmar(&self.alvo).ok();
        freio.pedir_pausa(&self.alvo).map_err(|e| ErroMotor::Io(e.to_string()))?;
        let t0 = std::time::Instant::now();
        while !freio.em_pausa(&self.alvo) {
            if t0.elapsed().as_secs() > 90 {
                freio.liberar(&self.alvo).ok();
                return Err(ErroMotor::TempoEsgotado);
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        // os slots do stub são compartilhados entre threads; os registradores da
        // thread freada são a única fonte confiável dos argumentos desta chamada
        let paradas = self.alvo.parar_com_guarda();
        let r = (|| -> Result<(), ErroMotor> {
            let tid = self
                .thread_em_pausa(&paradas.tids, freio.stub)
                .ok_or(ErroMotor::Io("pause thread not found".into()))?;
            let r = regs_completos(tid).ok_or(ErroMotor::Io("no registers".into()))?;
            // Layout novo: o freio está no `loadsafe(L, ctx)` e os argumentos
            // vivem no LoadContext (chunkname +0x30, data +0x38, size +0x40,
            // env +0x48). Layout antigo: o wrapper recebe os 5 argumentos.
            let (l_, nome, dados, tam, env) = if self.anchors.luau_load_moderno {
                let ctx = r[13];
                (
                    r[14],
                    self.alvo.u64_em(ctx + 0x30).unwrap_or(0),
                    self.alvo.u64_em(ctx + 0x38).unwrap_or(0),
                    self.alvo.u64_em(ctx + 0x40).unwrap_or(0),
                    self.alvo.u32_em(ctx + 0x48).unwrap_or(0) as u64,
                )
            } else {
                let a = [r[14], r[13], r[12], r[11], r[9], r[8]];
                (a[0], a[1], a[2], a[3], a[4])
            };
            log.push(format!(
                "load: L={l_:#x} nome={nome:#x} dados={dados:#x} tam={tam} env={env}"
            ));
            let n = (tam as usize).min(64);
            if let Ok(b) = self.alvo.bytes(dados, n) {
                log.push(format!("bytes: {}", hex(&b)));
            }
            if let Ok(nome) = self.alvo.bytes(nome, 32) {
                log.push(format!("nome: {}", hex(&nome)));
            }
            Ok(())
        })();
        freio.liberar(&self.alvo).ok();
        r
    }

    /// Reconecta se o cliente trocou (jogo novo = processo novo) e só então
    /// executa. O freio sai sempre desarmado, qualquer que seja o resultado.
    fn executar_log(&mut self, codigo: &str, log: &mut Vec<String>) -> Result<(), ErroMotor> {
        self.revalidar(log)?;
        // `LUARIA_MAILBOX=1` força o caminho da mailbox (Heartbeat) mesmo quando o
        // ptrace funciona: o chunk roda numa thread Lua de verdade criada com
        // `lua_newthread`, então `Wait` em sinal, GC e `task.wait` se comportam
        // como num script do jogo.
        if self.alvo.eh_sober || std::env::var("LUARIA_MAILBOX").is_ok() {
            return self.executar_sober(codigo, log);
        }
        let off_call = self.offset_freio()?;
        let r = self.executar_com_freio(codigo, off_call, log);
        soltar_hook(&self.alvo, off_call);
        r
    }

    /// Layout de `lua_State` do payload conectado: detecta 2.748 / 2.746 pelo
    /// prólogo de `luaD_call` (`nCcalls` em `+0x30` ou `+0x38`) ou caminho.
    pub(crate) fn layout(&self) -> LayoutL {
        if self.eh_3222() {
            LAYOUT_3222
        } else if self.eh_24086() && std::env::var("LUARIA_LAYOUT_24086").is_ok() {
            LAYOUT_24086
        } else if self.eh_2748() {
            LAYOUT_2748
        } else if self.eh_2746() {
            LAYOUT_2746
        } else {
            LAYOUT_PADRAO
        }
    }

    /// Roblox 2.749.1427: o layout foi medido offline, não ao vivo.
    fn eh_24086(&self) -> bool {
        self.alvo.caminho.contains("/24086-")
    }

    fn eh_3222(&self) -> bool {
        if let Some(va) = self.anchors.lua_d_call {
            if let Some(b) = self.elf.bytes_at(va, 0x30) {
                if b.windows(5).any(|w| w == [0x8B, 0x47, 0x58, 0xFF, 0xC0]) {
                    return true;
                }
            }
        }
        self.alvo.caminho.contains("/3222-")
    }

    fn eh_2748(&self) -> bool {
        if let Some(va) = self.anchors.lua_d_call {
            if let Some(b) = self.elf.bytes_at(va, 0x30) {
                if b.windows(5).any(|w| w == [0x8B, 0x47, 0x30, 0xFF, 0xC0]) {
                    return true;
                }
            }
        }
        self.alvo.eh_sober
    }

    fn eh_2746(&self) -> bool {
        if let Some(va) = self.anchors.lua_d_call {
            if let Some(b) = self.elf.bytes_at(va, 0x30) {
                if b.windows(5).any(|w| w == [0x8B, 0x47, 0x38, 0xFF, 0xC0]) {
                    return true;
                }
            }
        }
        self.alvo.caminho.contains("tipsy") || self.alvo.caminho.contains("/20836-")
    }

    fn offset_freio(&self) -> Result<u64, ErroMotor> {
        match std::env::var("LUARIA_FREIO") {
            Ok(v) => u64::from_str_radix(v.trim_start_matches("0x"), 16)
                .map_err(|_| ErroMotor::Io("invalid LUARIA_FREIO".into())),
            Err(_) => self.anchors.lua_d_call.ok_or(ErroMotor::SemAncoras),
        }
    }

    fn executar_com_freio(
        &mut self,
        codigo: &str,
        off_call: u64,
        log: &mut Vec<String>,
    ) -> Result<(), ErroMotor> {
        let freio = match Hook::adotar(&self.alvo, off_call) {
            Ok(h) => h,
            Err(_) => Hook::instalar(&self.alvo, &self.elf, off_call, None, false)
                .map_err(|e| ErroMotor::Io(e.to_string()))?,
        };
        let res = self.executar_com_freio_interno(codigo, &freio, log);
        let _ = freio.desinstalar(&self.alvo, &self.elf);
        res
    }

    fn executar_com_freio_interno(
        &mut self,
        codigo: &str,
        freio: &Hook,
        log: &mut Vec<String>,
    ) -> Result<(), ErroMotor> {
        freio.desarmar(&self.alvo).map_err(|e| ErroMotor::Io(e.to_string()))?;

        let chunk = self.preparar_chunk(codigo, log)?;
        let nome = freio.stub + OFF_NOME;
        self.alvo
            .escrever(nome, b"=luaria\0")
            .map_err(|e| ErroMotor::Io(e.to_string()))?;
        let tam_dados = chunk.len();
        // Chunk grande cai na verificação de assinatura do loadsafe e volta
        // status 1; neutraliza o compare só quando o tamanho chega lá.
        if tam_dados >= TAM_MIN_VERIFICACAO {
            self.dispensar_verificacao(log)?;
        }
        let trap = crate::remote::preparar_trap(&self.alvo, freio.stub)
            .map_err(|e| ErroMotor::Io(e.to_string()))?;

        // O freio consome uma entrada em luaD_call por tentativa. Se a thread
        // que parou não serve (estado quebrado pelo undump), limpa o estado e
        // arma de novo — a thread que morreu no SIGSEGV é descartável e o
        // cliente continua jogando.
        let mut ultimo = ErroMotor::TempoEsgotado;
        let comeco = std::time::Instant::now();
        let mut tentativa = 0u32;
        // Sem o sleep de 50 ms no ramo do app o laço gira sem pausa: este teto
        // evita travar para sempre se o cliente estiver parado no menu.
        const VOLTAS_APP_MAX: u32 = 3000;
        // Threads com pouca folga são recusadas de graça (sem parar o mundo de
        // novo); o teto só evita girar para sempre num jogo sem corrotina crescida.
        const VOLTAS_SEM_FOLGA_MAX: u32 = 2000;
        let voltas_core_preferir_game: u32 = if std::env::var("LUARIA_EXIGIR_GAME").is_ok() {
            u32::MAX
        } else {
            2000
        };
        const TEMPO_APP_MAX: u64 = 30;
        let mut app_seguidas = 0u32;
        let mut app_desde: Option<std::time::Instant> = None;
        let mut sem_folga = 0u32;
        let mut core_seguidas = 0u32;
        fn erro_menu(voltas: u32) -> ErroMotor {
            ErroMotor::Io(format!(
                "{voltas} LuaApp captures in a row and none from a game; is the client on the menu?"
            ))
        }
        if let Err(e) = self.alvo.atualizar_faixas() {
            freio.liberar(&self.alvo).ok();
            return Err(ErroMotor::Io(format!("unreadable maps: {e}")));
        }
        let mut g_app: Option<u64> = None;
        let off_global = self.layout().global;
        loop {
            tentativa += 1;
            if comeco.elapsed().as_secs() > 180 {
                freio.liberar(&self.alvo).ok();
                return Err(ultimo);
            }
            freio.liberar(&self.alvo).ok();
            if tentativa > 1 {
                log.push(format!("attempt {tentativa}/{TENTATIVAS}"));
                // deixa a thread anterior sair do laço do stub antes de armar de novo
                std::thread::sleep(std::time::Duration::from_millis(300));
                if let Err(e) = self.alvo.atualizar_faixas() {
                    return Err(ErroMotor::Io(format!("unreadable maps: {e}")));
                }
            }
            freio.pedir_pausa(&self.alvo).map_err(|e| ErroMotor::Io(e.to_string()))?;
            let t0 = std::time::Instant::now();
            while !freio.em_pausa(&self.alvo) {
                if t0.elapsed().as_secs() > 20 {
                    break;
                }
                // primeiros 5 ms giram sem dormir: o sleep do kernel custa ~1 ms e atrasa cada volta
                if t0.elapsed() < std::time::Duration::from_millis(5) {
                    std::hint::spin_loop();
                } else {
                    std::thread::sleep(std::time::Duration::from_micros(200));
                }
            }
            if !freio.em_pausa(&self.alvo) {
                log.push("the pause did not arrive in 20s (no thread went through the hook?)".into());
                ultimo = ErroMotor::TempoEsgotado;
                continue;
            }
            // L já rejeitado é thread do app: solta antes de mexer nas faixas ou
            // no chunk, senão cada volta custa a restauração inteira.
            let agora = std::time::Instant::now();
            let l_slot = freio.args(&self.alvo).map(|a| a[0]).ok();
            let eh_g_app = l_slot
                .zip(g_app)
                .is_some_and(|(l, ga)| self.alvo.u64_em(l + off_global).ok() == Some(ga));
            if eh_g_app || l_slot.is_some_and(|l| self.estados.borrow_mut().foi_rejeitado(l, agora)) {
                freio.liberar(&self.alvo).ok();
                app_seguidas += 1;
                app_desde.get_or_insert(agora);
                if app_seguidas > VOLTAS_APP_MAX
                    || app_desde.is_some_and(|d| d.elapsed().as_secs() > TEMPO_APP_MAX)
                {
                    return Err(erro_menu(app_seguidas));
                }
                std::thread::sleep(std::time::Duration::from_millis(15));
                tentativa -= 1;
                continue;
            }
            if core_seguidas < voltas_core_preferir_game
                && l_slot.is_some_and(|l| self.identidade_thread(l) == Some(3))
            {
                freio.liberar(&self.alvo).ok();
                app_seguidas = 0;
                app_desde = None;
                core_seguidas += 1;
                std::thread::yield_now();
                tentativa -= 1;
                continue;
            }
            match self.fase_remota(
                &freio,
                nome,
                &chunk,
                trap,
                core_seguidas < voltas_core_preferir_game,
                log,
            ) {
                Ok(()) => {
                    freio.liberar(&self.alvo).ok();
                    return Ok(());
                }
                Err(ErroMotor::CoreScriptVm) => {
                    app_seguidas = 0;
                    app_desde = None;
                    core_seguidas += 1;
                    freio.liberar(&self.alvo).ok();
                    std::thread::sleep(std::time::Duration::from_millis(15));
                    tentativa -= 1;
                    continue;
                }
                Err(ErroMotor::ForaDoJogo) => {
                    if g_app.is_none() {
                        if let Some(l) = l_slot {
                            g_app = self.alvo.u64_em(l + off_global).ok().filter(|&g| g > 0x1000);
                        }
                    }
                    app_seguidas += 1;
                    app_desde.get_or_insert(agora);
                    if app_seguidas > VOLTAS_APP_MAX
                        || app_desde.is_some_and(|d| d.elapsed().as_secs() > TEMPO_APP_MAX)
                    {
                        freio.liberar(&self.alvo).ok();
                        return Err(erro_menu(app_seguidas));
                    }
                    if self.estados.borrow_mut().esgotou(std::time::Instant::now()) {
                        let (novos, repetidos) = self.estados.borrow().contadores();
                        log.push(format!(
                            "capture: {novos} new app states, {repetidos} re-hits of an already rejected state"
                        ));
                        let lista: Vec<String> = self
                            .estados
                            .borrow()
                            .amostra(6)
                            .iter()
                            .map(|v| format!("{v:#x}"))
                            .collect();
                        freio.liberar(&self.alvo).ok();
                        return Err(ErroMotor::Io(format!(
                            "{MAX_REJEITADOS} LuaApp lua_States and none from a game (e.g. {}); is the client on the menu?",
                            lista.join(", ")
                        )));
                    }
                    // thread do app: solta, deixa outra entrar e tenta de novo.
                    // Não conta como falha — o jogo pode estar carregando.
                    freio.liberar(&self.alvo).ok();
                    tentativa -= 1;
                    continue;
                }
                Err(ErroMotor::PoucaPilha) => {
                    // Corrotina nova (pilha de 40 slots) não comporta as nativas
                    // + o quadro do chunk. Crescer a pilha aqui deixa ponteiros
                    // do cliente para a pilha antiga (crash ~1 min depois), então
                    // a thread é recusada e a próxima chamada freada atende.
                    app_seguidas = 0;
                    app_desde = None;
                    sem_folga += 1;
                    if sem_folga > VOLTAS_SEM_FOLGA_MAX {
                        freio.liberar(&self.alvo).ok();
                        return Err(ErroMotor::Io(format!(
                            "{sem_folga} game threads in a row with too little stack headroom"
                        )));
                    }
                    freio.liberar(&self.alvo).ok();
                    tentativa -= 1;
                    continue;
                }
                Err(e) => {
                    app_seguidas = 0;
                    app_desde = None;
                    log.push(format!("attempt {tentativa} failed: {e}"));
                    ultimo = e;
                    if tentativa >= TENTATIVAS {
                        freio.liberar(&self.alvo).ok();
                        return Err(ultimo);
                    }
                }
            }
        }
    }

    /// Eleva identidade e capabilities reais da thread capturada antes do
    /// `luau_load`.
    ///
    /// O bloco é o que o cliente consulta nos checks "lacking capability X"
    /// (`Players`, `CreateInstances`, `Basic`). A escrita só acontece depois de
    /// conferir, ao vivo, que identidade e palavra do bloco são exatamente o que
    /// a tabela resolvida do payload prevê: um layout errado vira aviso e a
    /// thread continua sandboxed, nunca uma escrita às cegas.
    ///
    /// A elevação fica valendo na thread (como em qualquer executor): as
    /// corrotinas que o script criar herdam a palavra no nascimento, e é isso
    /// que mantém vivos os callbacks da GUI depois que o chunk retorna.
    fn elevar_caps(&self, l: u64, log: &mut Vec<String>) -> Result<Option<RestaurarCaps<'_>>, ErroMotor> {
        let Some(caps) = &self.caps else {
            log.push("caps: identity table not resolved in this payload; thread kept sandboxed".into());
            return Ok(None);
        };
        let identidade = identidade_pedida();
        if identidade == 0 {
            log.push("caps: elevation disabled (LUARIA_IDENTIDADE=0)".into());
            return Ok(None);
        }
        let bloco = self.alvo.u64_em(l + caps.threaddata).unwrap_or(0);
        if bloco < 0x1000 {
            log.push(format!("caps: thread block at L+{:#x} unreadable; not elevating", caps.threaddata));
            return Ok(None);
        }
        let id_atual = self.alvo.u32_em(bloco + caps.identidade).unwrap_or(0);
        let caps_atuais = self.alvo.u64_em(bloco + caps.capabilities).unwrap_or(0);
        if caps.para_identidade(id_atual) != Some(caps_atuais) {
            log.push(format!(
                "caps: block at {bloco:#x} does not match the payload table (identity {id_atual}, caps {caps_atuais:#x}); not elevating"
            ));
            return Ok(None);
        }
        let novas = match caps_para_executor(caps, identidade) {
            Some(v) => v,
            None => {
                log.push(format!("caps: identity {identidade} has no entry in this payload's table; not elevating"));
                return Ok(None);
            }
        };
        self.alvo
            .escrever(bloco + caps.capabilities, &novas.to_le_bytes())
            .map_err(|e| ErroMotor::Io(format!("caps write at {:#x}: {e}", bloco + caps.capabilities)))?;
        self.alvo
            .escrever(bloco + caps.identidade, &identidade.to_le_bytes())
            .map_err(|e| ErroMotor::Io(format!("identity write at {:#x}: {e}", bloco + caps.identidade)))?;
        // relê: a thread precisa sair daqui com o que foi escrito, não com o
        // que o compilador achou que escreveu
        let conferido = self.alvo.u64_em(bloco + caps.capabilities).unwrap_or(0);
        if conferido != novas {
            log.push(format!("caps: write did not stick ({conferido:#x} != {novas:#x})"));
        } else {
            log.push(format!(
                "caps: identity {id_atual} -> {identidade}, caps {caps_atuais:#x} -> {novas:#x} (table at {:#x}, {} entries)",
                caps.tabela,
                caps.entradas.len()
            ));
        }
        Ok(Some(RestaurarCaps {
            alvo: &self.alvo,
            addr_caps: bloco + caps.capabilities,
            addr_id: bloco + caps.identidade,
            caps_antes: caps_atuais,
            id_antes: id_atual,
        }))
    }

    /// Embrulha o script (prelude + fronteira de erro), compila e devolve o
    /// bytecode já no mapa de opcodes do cliente.
    ///
    /// A fronteira é `coroutine.resume`: o fast-pcall da Roblox não sobrevive à
    /// nossa pilha falsa, mas `lua_resume` devolve `(false, erro)` sem tocá-lo.
    fn preparar_chunk(&self, codigo: &str, log: &mut Vec<String>) -> Result<Vec<u8>, ErroMotor> {
        let (codigo, remoto) = crate::remoto::resolver_remoto(codigo, log);
        let codigo = codigo.as_str();
        let corpo = if std::env::var("LUARIA_SEM_PRELUDE").is_ok() {
            codigo.to_string()
        } else {
            // a identidade entra colada à linha do instantaneo (antes do prelude,
            // que lê __luaria_identidade ao rodar) e não desloca linha_do_usuario().
            let elev = match identidade_pedida() {
                0 => String::new(),
                // `__n_el` é o elevador C (13ª nativa). Fica na MESMA linha do
                // instantâneo para não deslocar linha_do_usuario(); roda antes do
                // prelude, dentro da corrotina, e alinha identidade/caps da thread
                // que de fato executa o script.
                n => format!(" __luaria_identidade = {n}; if __n_el then __n_el() end;"),
            };
            format!(
                "{}{} local __luaria_decompilador = {}\n{}\n{}{codigo}",
                crate::arquivos::instantaneo(),
                elev,
                crate::arquivos::literal_lua(&crate::remoto::decompilador_url()),
                crate::prelude::completo(),
                crate::prelude::ponte_globais(codigo)
            )
        };
        let fonte = match std::env::var("LUARIA_WRAP").as_deref() {
            Ok("0") => corpo,
            Ok("pcall") => format!("return pcall(function()\n{corpo}\nend)\n"),
            _ => embrulhar(&corpo),
        };
        let b = compilar(&fonte).map_err(|e| ErroMotor::Io(format!(
            "luau-compile: {e}{}",
            if remoto { " (the code has inlined remote content; line numbers may not match)" } else { "" }
        )))?;
        // o bytecode público numera opcode pela ordem do enum; este build
        // embaralha os valores, então traduz antes de entregar ao loader
        let mapa = self.mapa_opcodes()?;
        let remapeado = crate::opcodes::remapear(&b, &mapa)
            .map_err(|e| ErroMotor::Io(format!("remapeamento: {e}")))?;
        // LUARIA_SEM_REMAP=1 manda o canônico e deixa o undump do cliente traduzir
        let final_ = if std::env::var("LUARIA_SEM_REMAP").is_ok() { b } else { remapeado.clone() };
        if final_.len() > TAM_REGIAO {
            return Err(ErroMotor::Io(format!("bytecode of {} bytes exceeds {} KB", final_.len(), TAM_REGIAO / 1024)));
        }
        if let Some(code) = crate::opcodes::code_section(&remapeado, 0) {
            *self.assinatura.borrow_mut() = code[..code.len().min(16)].to_vec();
        }
        if std::env::var("LUARIA_DIAG").is_ok() {
            if let (Ok(protos), Ok(principal)) =
                (crate::opcodes::percorrer(&final_), crate::opcodes::proto_principal(&final_))
            {
                if let Some(p) = protos.get(principal) {
                    log.push(format!(
                        "bytecode principal proto: sizecode={} sizek={} sizep={}",
                        p.sizecode,
                        p.sizek,
                        p.filhos.len()
                    ));
                }
            }
        }
        log.push(format!(
            "luau-compile: {} bytes, opcode form {}",
            final_.len(),
            if self.carga_wire { "wire" } else { "mem" }
        ));
        Ok(final_)
    }

    /// Valida os prólogos vivos e grava o bloco de nativas na página do stub (só se os
    /// bytes diferirem: reescrever código que um script anterior ainda possa estar
    /// chamando seria perigoso). `None` = roda sem nativas, o executor continua.
    fn preparar_nativas(&self, sessao: &Sessao, trap: u64, stub: u64, log: &mut Vec<String>) -> Option<[Option<u64>; nativas::QTD as usize]> {
        if !nativas::ligadas() {
            log.push("nativas desligadas (LUARIA_NATIVAS=0)".into());
            return None;
        }
        // `lua_pushcclosurek` é o mínimo para existir qualquer closure C — sem
        // ela não há nem o elevador da thread. O VA vem do payload ativo (prólogo
        // único no arquivo), nunca de uma constante de build anterior.
        let Some(pushccl) = self.anchors.lua_pushcclosurek else {
            log.push("natives off: lua_pushcclosurek not found in this payload".into());
            return None;
        };
        if !nativas::PERFIS
            .iter()
            .any(|p| self.conferir_prologo(pushccl, &p.pushcclosurek.prologo).is_ok())
        {
            log.push(format!("natives off: pushcclosurek prologue mismatch at +{pushccl:#x}"));
            return None;
        }

        // Elevador da thread do script. O host eleva a thread do hook, mas o
        // chunk roda numa corrotina criada por ela, que nasce com a palavra do
        // LocalScript (identidade 2). A primeira linha do chunk chama esta
        // closure C, que reescreve identidade/caps na thread em execução.
        let pedida = identidade_pedida();
        let novas = self
            .caps
            .as_ref()
            .filter(|_| pedida != 0)
            .and_then(|c| caps_para_executor(c, pedida));
        let elevador = if let Some(ref c) = self.caps {
            nativas::montar_elevar_com(novas, pedida, c.threaddata, c.identidade, c.capabilities)
        } else {
            nativas::montar_elevar(novas, pedida)
        };
        let destino_el = stub + nativas::OFF_ELEVAR;
        let gravou_el = self.alvo.escrever(destino_el, &elevador).is_ok()
            && self.alvo.bytes(destino_el, elevador.len()).map_or(false, |lido| lido == elevador);
        if !gravou_el {
            log.push("natives off: failed to write the thread elevator".into());
            return None;
        }
        if let Some(novas) = novas {
            log.push(format!(
                "thread elevator at stub+{:#x}: identity {pedida}, caps {novas:#x}",
                nativas::OFF_ELEVAR
            ));
        } else {
            log.push("thread elevator is a no-op (no identity/caps for this payload)".into());
        }
        // A última posição é o elevador; as dez primeiras são as nativas. Slot
        // sem perfil/nativa fica `None` e o motor empilha `nil` no lugar: o
        // prelude só publica o que virar função, então a posição não desloca.
        let mut fns: [Option<u64>; nativas::QTD as usize] = [None; nativas::QTD as usize];
        fns[nativas::IDX_ELEVAR] = Some(destino_el);

        // Layout do `lua_State`/`Table`/`Closure`/`Proto`: escolhido pelos
        // prólogos vivos do payload (os marcadores são `lua_setmetatable` e
        // `lua_pushnil`), nunca por versão de cliente escrita no código.
        let confere = |f: &nativas::FuncaoJogo| self.conferir_prologo(f.va, &f.prologo).is_ok();
        let Some(perfil) = nativas::escolher_perfil(&confere) else {
            log.push("natives: only the thread elevator is installed (no layout profile matches this payload)".into());
            return Some(fns);
        };
        log.push(format!("natives: payload layout profile {}", perfil.nome));
        let disp = perfil.disponiveis(&confere);
        let ponte = match self.preparar_ponte(sessao, stub, trap, perfil, &disp) {
            Ok(p) => Some(p),
            Err(e) => {
                log.push(format!("natives: bridge off ({e})"));
                None
            }
        };
        let bloco = nativas::montar_bloco(perfil, self.alvo.base);
        let destino = stub + nativas::OFF_NATIVAS;
        if self.alvo.bytes(destino, bloco.len()).map_or(true, |atual| atual != bloco) {
            let gravou = self.alvo.escrever(destino, &bloco).is_ok()
                && self.alvo.bytes(destino, bloco.len()).map_or(false, |lido| lido == bloco);
            if !gravou {
                log.push("natives: only the thread elevator is installed (could not write the block)".into());
                return Some(fns);
            }
            log.push(format!("natives: {} byte block written at stub+{:#x}", bloco.len(), nativas::OFF_NATIVAS));
        }
        // A ordem tem que casar com os parâmetros do wrapper em `embrulhar`:
        // `__n_grm, __n_srm, __n_sro, ...`. Trocar as duas posições do meio faz
        // o prelude publicar `setreadonly` chamando o nativo de metatable e
        // vice-versa (cada um recusa os args do outro em silêncio).
        if disp.getrawmetatable {
            fns[0] = Some(stub + perfil.off_getrawmetatable);
        }
        if disp.setrawmetatable {
            fns[1] = Some(stub + perfil.off_setrawmetatable);
        }
        if disp.setreadonly {
            fns[2] = Some(stub + perfil.off_setreadonly);
        }
        if disp.getconstant {
            fns[3] = Some(stub + perfil.off_getconstant);
        }
        if disp.getupvalue {
            fns[4] = Some(stub + perfil.off_getupvalue);
        }
        if let Some(off) = perfil.off_getgc.filter(|_| disp.getgc) {
            fns[5] = Some(stub + off);
        }
        if let Some((pagina, _)) = ponte {
            fns[6] = Some(pagina + ponte_nativas::OFF_PE as u64);
            if disp.ponte_pushlstring {
                fns[7] = Some(pagina + ponte_nativas::OFF_PR as u64);
            }
            if disp.ponte_barrierf {
                fns[8] = Some(pagina + ponte_nativas::OFF_SK as u64);
            }
            if disp.ponte_setupvalue {
                fns[9] = Some(pagina + ponte_nativas::OFF_SU as u64);
            }
            if disp.bytecode {
                fns[10] = Some(pagina + ponte_nativas::OFF_GSB as u64);
                fns[11] = Some(pagina + ponte_nativas::OFF_GSC_DISPATCH as u64);
            }
            // `getnamecallmethod` só depende de `lua_pushlstring` e do layout
            // medido; a limpeza do cache exige a âncora do namecall. Os dois
            // códigos só existem na página quando o layout é o 3222.
            if perfil.ponte != ponte_nativas::Layout::P20836 {
                if disp.ponte_pushlstring {
                    fns[nativas::IDX_GNM] = Some(pagina + ponte_nativas::OFF_GNM as u64);
                }
                if disp.namecall_direto {
                    fns[nativas::IDX_UDCLEAR] = Some(pagina + ponte_nativas::OFF_UDCLEAR as u64);
                }
                if disp.newlclosure {
                    fns[nativas::IDX_HF] = Some(pagina + perfil.ponte.off_hf() as u64);
                    fns[nativas::IDX_RF] = Some(pagina + perfil.ponte.off_rf() as u64);
                    fns[nativas::IDX_GETPROTO] = Some(pagina + ponte_nativas::OFF_GETPROTO as u64);
                }
                if self.anchors.lua_pushcclosurek.is_some()
                    && self.anchors.lua_pcall.is_some()
                    && self.anchors.lua_d_throw.is_some()
                {
                    fns[nativas::IDX_NCC] = Some(pagina + ponte_nativas::OFF_NCC_WRAP as u64);
                }
                if self.anchors.lua_pushcclosurek.is_some() && self.anchors.lua_d_call.is_some() {
                    fns[nativas::IDX_HTTP_NC] = Some(pagina + ponte_nativas::OFF_HTTP_NC_WRAP as u64);
                    fns[nativas::IDX_HTTP_IDX] = Some(pagina + ponte_nativas::OFF_HTTP_IDX_WRAP as u64);
                }
                if disp.ponte_pushlstring
                    && self.anchors.find_property_descriptor.is_some()
                    && self.anchors.push_property.is_some()
                    && self.anchors.operator_delete.is_some()
                {
                    fns[nativas::IDX_GHP] = Some(pagina + ponte_nativas::OFF_GHP as u64);
                }
                if self.anchors.find_property_descriptor.is_some() {
                    fns[nativas::IDX_SETSCRIPTABLE] = Some(pagina + ponte_nativas::OFF_SETSCRIPTABLE as u64);
                }
                fns[nativas::IDX_GETSTACK] = Some(pagina + ponte_nativas::OFF_GETSTACK as u64);
                fns[nativas::IDX_SETSTACK] = Some(pagina + ponte_nativas::OFF_SETSTACK as u64);
                fns[nativas::IDX_GETCONNS] = Some(pagina + ponte_nativas::OFF_GETCONNS as u64);
                fns[nativas::IDX_SETSLOT] = Some(pagina + ponte_nativas::OFF_SETSLOT as u64);
                fns[nativas::IDX_FIRECLICK] = Some(pagina + ponte_nativas::OFF_FIRECLICK as u64);
                fns[nativas::IDX_CLONEREF] = Some(pagina + ponte_nativas::OFF_CLONEREF as u64);
                fns[nativas::IDX_REQBYPASS] = Some(pagina + ponte_nativas::OFF_REQBYPASS as u64);
                if self.anchors.off_registry.is_some() {
                    fns[nativas::IDX_GETREG] = Some(pagina + ponte_nativas::OFF_GETREG as u64);
                    fns[nativas::IDX_GCBV] = Some(pagina + ponte_nativas::OFF_GCBV as u64);
                }
            }
        }
        let nomes = ["getrawmetatable", "setrawmetatable", "setreadonly", "getconstant", "getupvalue", "getgc", "pe", "pr", "sk", "su", "getscriptbytecode", "getscriptclosure", "getnamecallmethod", "udclear", "hookfunction", "restorefunction", "newcclosure", "gethiddenproperty", "getreg", "getproto", "setid"];
        let ativas: Vec<&str> = nomes.iter().zip(fns.iter()).filter(|(_, f)| f.is_some()).map(|(n, _)| *n).collect();
        log.push(format!("natives: {}/{} enabled: {}", ativas.len(), nomes.len(), ativas.join(", ")));
        Some(fns)
    }

    /// Página de código e anel da ponte, guardados no stub. Reusa os da execução
    /// anterior (ou de um Motor que readotou o stub) se ainda baterem; senão aloca.
    /// Por que reescrever a página se o conteúdo difere: o endereço do anel ou do
    /// pushlstring pode ter mudado desde que ela foi gravada.
    fn preparar_ponte(
        &self,
        sessao: &Sessao,
        stub: u64,
        trap: u64,
        perfil: &nativas::Perfil,
        disp: &nativas::Disponiveis,
    ) -> Result<(u64, u64), ErroMotor> {
        // Slot sem prólogo válido fica zero: o host não publica a nativa que o
        // usaria, mas o resto da página continua funcionando.
        let base = self.alvo.base;
        let endereco = |liga: bool, f: &nativas::FuncaoJogo| if liga { base + f.va } else { 0 };
        let pushlstring = endereco(disp.ponte_pushlstring, perfil.pushlstring);
        let barrierf = endereco(disp.ponte_barrierf, perfil.barrierf);
        let setupvalue = endereco(disp.ponte_setupvalue, perfil.setupvalue);
        // Sem os três endereços do container a página não publica as nativas de
        // bytecode; os slots ficam zero e `fns[10]/fns[11]` continuam `None`.
        let bc = |f: Option<&'static nativas::FuncaoJogo>| {
            f.filter(|_| disp.bytecode).map_or(0, |f| base + f.va)
        };
        let decompress = bc(perfil.bc_decompress);
        let luau_load = bc(perfil.bc_luau_load);
        let delete = bc(perfil.bc_delete);
        // Âncora do `n_udclear`: o próprio `lua_UserdataDirectNamecall` do
        // payload. Sem prólogo conferido (`namecall_direto`) fica zero e o
        // nativo não é publicado — nunca escrevemos em `udatadirect` às cegas.
        let namecall = perfil
            .namecall_direto
            .filter(|_| disp.namecall_direto && perfil.ponte != ponte_nativas::Layout::P20836)
            .map_or(0, |f| base + f.va);
        // `luaF_newLclosure`: sem ela o `n_hf` não tem como criar o clone do
        // alvo, então o slot fica zero e `hookfunction` não é publicado.
        let newlclosure = perfil
            .newlclosure
            .filter(|_| disp.newlclosure && perfil.ponte != ponte_nativas::Layout::P20836)
            .map_or(0, |f| base + f.va);
        let guardado_anel = self.alvo.u64_em(stub + OFF_PONTE_ANEL).unwrap_or(0);
        let anel = if self.anel_valido(guardado_anel) {
            guardado_anel
        } else {
            self.criar_anel(sessao, trap)?
        };
        let mut esperado = ponte_nativas::montar_pagina_bc(
            perfil.ponte,
            pushlstring,
            barrierf,
            setupvalue,
            anel,
            decompress,
            luau_load,
            delete,
            namecall,
            newlclosure,
        );
        if luau_load != 0 {
            let mascara = stub + OFF_CAPS_OBJ;
            esperado[ponte_nativas::OFF_SLOT_CAPS..ponte_nativas::OFF_SLOT_CAPS + 8]
                .copy_from_slice(&mascara.to_le_bytes());
        }
        if let (Some(pushccl), Some(dcall), Some(pcall), Some(dthrow)) = (
            self.anchors.lua_pushcclosurek,
            self.anchors.lua_d_call,
            self.anchors.lua_pcall,
            self.anchors.lua_d_throw,
        ) {
            let abs_pushccl = self.alvo.base + pushccl;
            let abs_call = self.alvo.base + dcall;
            let abs_pcall = self.alvo.base + pcall;
            let abs_throw = self.alvo.base + dthrow;
            esperado[ponte_nativas::OFF_SLOT_PUSHCCLOSUREK..ponte_nativas::OFF_SLOT_PUSHCCLOSUREK + 8]
                .copy_from_slice(&abs_pushccl.to_le_bytes());
            esperado[ponte_nativas::OFF_SLOT_LUAD_CALL..ponte_nativas::OFF_SLOT_LUAD_CALL + 8]
                .copy_from_slice(&abs_call.to_le_bytes());
            esperado[ponte_nativas::OFF_SLOT_LUAD_PCALL..ponte_nativas::OFF_SLOT_LUAD_PCALL + 8]
                .copy_from_slice(&abs_pcall.to_le_bytes());
            esperado[ponte_nativas::OFF_SLOT_LUAD_THROW..ponte_nativas::OFF_SLOT_LUAD_THROW + 8]
                .copy_from_slice(&abs_throw.to_le_bytes());
        }
        if let (Some(find_pd), Some(push_prop), Some(op_del)) = (
            self.anchors.find_property_descriptor,
            self.anchors.push_property,
            self.anchors.operator_delete,
        ) {
            let abs_find_pd = self.alvo.base + find_pd;
            let abs_push_prop = self.alvo.base + push_prop;
            let abs_op_del = self.alvo.base + op_del;
            esperado[ponte_nativas::OFF_SLOT_FIND_PD..ponte_nativas::OFF_SLOT_FIND_PD + 8]
                .copy_from_slice(&abs_find_pd.to_le_bytes());
            esperado[ponte_nativas::OFF_SLOT_PUSH_PROP..ponte_nativas::OFF_SLOT_PUSH_PROP + 8]
                .copy_from_slice(&abs_push_prop.to_le_bytes());
            esperado[ponte_nativas::OFF_SLOT_OP_DELETE..ponte_nativas::OFF_SLOT_OP_DELETE + 8]
                .copy_from_slice(&abs_op_del.to_le_bytes());
        }
        if let Some(off_reg) = self.anchors.off_registry {
            esperado[ponte_nativas::OFF_SLOT_REGISTRY..ponte_nativas::OFF_SLOT_REGISTRY + 8]
                .copy_from_slice(&off_reg.to_le_bytes());
        }
        if perfil.ponte == ponte_nativas::Layout::P3222 {
            const PROLOGO_FC: [u8; 8] = [0x55, 0x48, 0x89, 0xe5, 0x41, 0x57, 0x41, 0x56];
            let left = self.alvo.base + 0x57646a4;
            if self.alvo.bytes(left, 8).ok().as_deref() == Some(&PROLOGO_FC[..]) {
                esperado[ponte_nativas::OFF_SLOT_FIRECLICK..ponte_nativas::OFF_SLOT_FIRECLICK + 8]
                    .copy_from_slice(&left.to_le_bytes());
            }
            let right = self.alvo.base + 0x5764834;
            if self.alvo.bytes(right, 8).ok().as_deref() == Some(&PROLOGO_FC[..]) {
                esperado[ponte_nativas::OFF_SLOT_FIRERIGHTCLICK..ponte_nativas::OFF_SLOT_FIRERIGHTCLICK + 8]
                    .copy_from_slice(&right.to_le_bytes());
            }
            const PROLOGO_NEWUDATA: [u8; 10] = [0x55, 0x48, 0x89, 0xe5, 0x41, 0x57, 0x41, 0x56, 0x53, 0x50];
            let newudata = self.alvo.base + 0x26c9570;
            if self.alvo.bytes(newudata, 10).ok().as_deref() == Some(&PROLOGO_NEWUDATA[..]) {
                esperado[ponte_nativas::OFF_SLOT_NEWUDATA..ponte_nativas::OFF_SLOT_NEWUDATA + 8]
                    .copy_from_slice(&newudata.to_le_bytes());
            }
        }
        let guardada = self.alvo.u64_em(stub + OFF_PONTE_PAGINA).unwrap_or(0);
        let pagina = if guardada != 0 && self.alvo.bytes(guardada, ponte_nativas::TAM_PAGINA).is_ok() {
            guardada
        } else {
            // Por que mmap e não página do payload: o payload medido tem uma única página zerada e o stub já a usa.
            self.mmap_anonimo(sessao, trap, ponte_nativas::TAM_PAGINA, PROT_RWX)?
        };
        if self.alvo.bytes(pagina, ponte_nativas::TAM_PAGINA).map_or(true, |atual| atual != esperado) {
            self.alvo.escrever(pagina, &esperado).map_err(|e| ErroMotor::Io(e.to_string()))?;
        }
        if pagina != guardada && perfil.ponte == ponte_nativas::Layout::P3222 {
            self.registrar_eh_frame(sessao, trap, pagina + ponte_nativas::OFF_EH_FRAME as u64);
        }
        if pagina != guardada || anel != guardado_anel {
            self.alvo.escrever(stub + OFF_PONTE_PAGINA, &pagina.to_le_bytes()).map_err(|e| ErroMotor::Io(e.to_string()))?;
            self.alvo.escrever(stub + OFF_PONTE_ANEL, &anel.to_le_bytes()).map_err(|e| ErroMotor::Io(e.to_string()))?;
        }
        self.ponte_anel.set(anel);
        Ok((pagina, anel))
    }

    fn registrar_eh_frame(&self, sessao: &Sessao, trap: u64, eh_addr: u64) {
        let Some(fn_addr) = resolver_simbolo_modulo(self.pid, "libgcc_s.so", "__register_frame") else {
            return;
        };
        let _ = sessao.chamar(&self.alvo, fn_addr, [eh_addr, 0, 0, 0, 0, 0], trap, 0);
    }

    fn anel_valido(&self, anel: u64) -> bool {
        anel != 0 && self.alvo.bytes(anel, 12).map_or(false, |cabecalho| cabecalho == cabecalho_anel())
    }

    fn criar_anel(&self, sessao: &Sessao, trap: u64) -> Result<u64, ErroMotor> {
        let anel = self.mmap_anonimo(sessao, trap, ponte_layout::TAM_ANEL, PROT_RW)?;
        self.alvo.escrever(anel, &cabecalho_anel()).map_err(|e| ErroMotor::Io(e.to_string()))?;
        Ok(anel)
    }

    /// mmap anônimo dentro do cliente, chamado remotamente com a thread parada.
    fn mmap_anonimo(&self, sessao: &Sessao, trap: u64, tam: usize, prot: u64) -> Result<u64, ErroMotor> {
        let mmap = crate::plt::Imports::load(&self.elf)
            .stub("mmap")
            .ok_or_else(|| ErroMotor::Io("payload does not import mmap".into()))?;
        const MAP_PRIVADO_ANONIMO: u64 = 0x22;
        let r = sessao
            .chamar(
                &self.alvo,
                self.alvo.base + mmap,
                [0, tam as u64, prot, MAP_PRIVADO_ANONIMO, u64::MAX, 0],
                trap,
                0,
            )
            .map_err(|e| ErroMotor::Io(e.to_string()))?;
        if r == u64::MAX || r == 0 || r >= 0x8000_0000_0000 {
            return Err(ErroMotor::Io(format!("remote mmap failed ({r:#x})")));
        }
        Ok(r)
    }

    /// Região de dados do chunk: mmap anônimo dentro do cliente, criado na
    /// primeira execução. A página livre do payload só comporta ~18 KB, pouco
    /// para o teste da UNC. Reaproveitada nas execuções seguintes.
    fn regiao_dados(&self, sessao: &Sessao, stub: u64, trap: u64) -> Result<u64, ErroMotor> {
        if self.regiao.get() != 0 {
            return Ok(self.regiao.get());
        }
        let guardada = self.alvo.u64_em(stub + OFF_REGIAO).unwrap_or(0);
        if guardada != 0 && self.alvo.regiao_gravavel(guardada, TAM_REGIAO as u64) {
            self.regiao.set(guardada);
            return Ok(guardada);
        }
        let r = self.mmap_anonimo(sessao, trap, TAM_REGIAO, PROT_RW)?;
        self.alvo.escrever(stub + OFF_REGIAO, &r.to_le_bytes()).map_err(|e| ErroMotor::Io(e.to_string()))?;
        self.regiao.set(r);
        Ok(r)
    }

    /// Tudo que acontece com as threads paradas. Qualquer erro aqui ainda passa
    /// pela limpeza de `executar_log`.
    /// `stack_last` e nCcalls de `l`. Leitura falha fica do lado seguro: `stack_last`
    /// zero e nCcalls no teto fazem `checar_folga` recusar.
    fn ler_folga(&self, l: u64) -> (u64, u16) {
        let stack_last = self.alvo.u64_em(l + self.layout().stack_last).unwrap_or(0);
        let nc = self
            .alvo
            .bytes(l + self.layout().nccalls, 2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .unwrap_or(MAX_NCCALLS);
        (stack_last, nc)
    }

    fn identidade_thread(&self, l: u64) -> Option<u32> {
        let caps = self.caps.as_ref()?;
        let bloco = self.alvo.u64_em(l + caps.threaddata).ok()?;
        if bloco < 0x1000 {
            return None;
        }
        self.alvo.u32_em(bloco + caps.identidade).ok()
    }

    fn fase_remota(
        &self,
        freio: &Hook,
        nome: u64,
        chunk: &[u8],
        trap: u64,
        preferir_game: bool,
        log: &mut Vec<String>,
    ) -> Result<(), ErroMotor> {
        let paradas = self.alvo.parar_com_guarda();
        let paradas = &paradas.tids;
        log.push(format!("threads paradas: {}", paradas.len()));
        (|| -> Result<(), ErroMotor> {
            // A thread que importa é a que está girando no laço de pausa do
            // stub: é a dona do lua_State da chamada freada. Os slots do stub
            // são globais — qualquer outra entrada em luaD_call os regrava —
            // então os argumentos têm de vir dos registradores dela.
            let tid = self.thread_em_pausa(paradas, freio.stub).ok_or_else(|| {
                ErroMotor::Io("no thread stopped in the stub pause loop".into())
            })?;
            // A chamada remota segura TODAS as threads até voltar. Se a thread
            // freada for a principal/render, o quadro para junto e o watchdog do
            // Mocktail derruba o cliente; os workers de script batem no
            // luaD_call o tempo todo, então basta recusar a Main e tentar de novo.
            if let Some(nome) = self.alvo.nome_thread(tid) {
                log.push(format!("thread {tid} ({nome}) paused"));
                if nome == "Main" && std::env::var("LUARIA_PERMITIR_MAIN").is_err() {
                    return Err(ErroMotor::Io(format!(
                        "thread {tid} is the main thread; refused so the render is not paused"
                    )));
                }
            }
            let regs = regs_completos(tid)
                .ok_or_else(|| ErroMotor::Io(format!("no registers for thread {tid}")))?;
            let l = regs[14];
            let argv = regs[13];
            let nres = regs[12];
            if l < 0x1000 {
                return Err(ErroMotor::Io(format!("invalid lua_State ({l:#x}) in thread {tid}")));
            }
            let g = self.alvo.u64_em(l + self.layout().global).unwrap_or(0);
            log.push(format!("L={l:#x} G={g:#x}"));
            let top_antes = self.alvo.u64_em(l + self.layout().top).map_err(|e| {
                ErroMotor::Io(format!("lua_State {l:#x} of thread {tid} unreadable: {e}"))
            })?;
            let base = self.alvo.u64_em(l + self.layout().base).unwrap_or(0);
            let stack = self.alvo.u64_em(l + self.layout().stack).unwrap_or(0);
            // coerência mínima: topo e base dentro da pilha alocada
            let dentro = |p: u64| p >= stack && p.saturating_sub(stack) <= 0x100_000;
            if !dentro(top_antes) || (base != 0 && !dentro(base)) {
                return Err(ErroMotor::Io(format!(
                    "inconsistent state in thread {tid}: top={top_antes:#x} base={base:#x} stack={stack:#x}"
                )));
            }
            log.push(format!(
                "hook thread: {tid} (stub+{:#x}), lua_State = {l:#x}",
                regs[16].saturating_sub(freio.stub)
            ));
            log.push(format!("top={top_antes:#x} base={base:#x} stack={stack:#x} argv={argv:#x} nres={nres}"));
            // Sem folga, o luau_load/luaD_precall tentaria crescer a pilha dentro da
            // chamada remota. Erro comum (não rejeita o estado): a folga muda com o tempo.
            let (stack_last, nc) = self.ler_folga(l);
            let extra = if nativas::ligadas() { nativas::QTD } else { 0 };
            let min_folga = if estrategia_pedida() == 2 {
                SLOTS_CARGA + extra + LUA_MINSTACK_SLOTS + 14
            } else {
                SLOTS_CARGA + extra + LUA_MINSTACK_SLOTS
            };
            let livres = match checar_folga(
                stack,
                top_antes,
                stack_last,
                nc,
                min_folga,
            ) {
                Ok(livres) => livres,
                Err(m) => {
                    log.push(format!(
                        "thread {tid} stack too small ({m}); rejecting and waiting for another thread"
                    ));
                    self.estados.borrow_mut().rejeitar(l, std::time::Instant::now());
                    return Err(ErroMotor::PoucaPilha);
                }
            };
            log.push(format!("stack_last={stack_last:#x} livres={livres} nCcalls={nc}"));
            if let Ok(slots) = freio.args(&self.alvo) {
                if slots[0] != l {
                    log.push(format!(
                        "stub slots had L={:#x} (another thread); register value used",
                        slots[0]
                    ));
                }
            }
            for (rotulo, ptr) in [("argv", argv), ("top", top_antes), ("base", base)] {
                if let Ok(b) = self.alvo.bytes(ptr, 16) {
                    log.push(format!("  {rotulo}@{ptr:#x}: {}", hex(&b)));
                }
            }
            if std::env::var("LUARIA_DIAG").is_ok() {
                for off in (0..0xa0u64).step_by(8) {
                    log.push(format!("  L+{off:#04x} = {:#018x}", self.alvo.u64_em(l + off).unwrap_or(0)));
                }
                let ud = self.alvo.u64_em(l + 0x98).unwrap_or(0);
                for off in (0..0x100u64).step_by(8) {
                    log.push(format!("  UD+{off:#04x} = {:#018x}", self.alvo.u64_em(ud + off).unwrap_or(0)));
                }
            }
            if std::env::var("LUARIA_PROBE").is_ok() {
                return Ok(());
            }

            // Estado já descartado antes: não para o mundo de novo para nada.
            // Rejeição por VM (G compartilhado entre threads do mesmo app) fica
            // atrás de LUARIA_REJEITAR_VM até medir se G de app e de jogo são disjuntos.
            let agora = std::time::Instant::now();
            let por_vm = std::env::var("LUARIA_REJEITAR_VM").is_ok() && g != 0;
            if por_vm && self.estados.borrow_mut().vm_rejeitada(g, agora) {
                return Err(ErroMotor::ForaDoJogo);
            }
            if self.estados.borrow_mut().foi_rejeitado(l, agora) {
                return Err(ErroMotor::ForaDoJogo);
            }

            if preferir_game && self.identidade_thread(l) == Some(3) {
                log.push(format!("L={l:#x} G={g:#x}: CoreScript VM (identity 3); waiting for Game VM"));
                return Err(ErroMotor::CoreScriptVm);
            }

            let sessao = Sessao::ja_parada(tid).map_err(|e| ErroMotor::Io(e.to_string()))?;

            // O cliente mantém o LuaApp (menu) vivo ao lado do jogo. As threads
            // do app também chamam luaD_call, então sem filtro o script roda no
            // ambiente sandboxed da tela inicial (sem Players, sem Instance.new).
            //
            // `LUARIA_PERMITIR_APP=1` aceita o estado do app quando o lugar não
            // tem nenhuma script de jogo (a sonda não acha PlaceId em thread
            // nenhuma). Serve para lugar que só tem instâncias — o lugar de teste
            // do Myriad é assim — e é a última tentativa, não o caminho normal.
            let sonda = self.sonda_jogo(&sessao, l, top_antes, freio, trap, log)?;
            let permitir_app = std::env::var("LUARIA_PERMITIR_APP").is_ok_and(|v| v != "0");
            let place = match sonda {
                Some(p) => p,
                None => {
                    log.push(format!("L={l:#x} G={g:#x}: app (LuaApp)"));
                    if permitir_app {
                        log.push("LUARIA_PERMITIR_APP: injecting into the app state anyway".into());
                        0
                    } else {
                        let mut estados = self.estados.borrow_mut();
                        estados.rejeitar(l, agora);
                        if por_vm {
                            estados.rejeitar_vm(g, agora);
                        }
                        return Err(ErroMotor::ForaDoJogo);
                    }
                }
            };
            if place > 0 {
                log.push(format!("L={l:#x} G={g:#x}: jogo (PlaceId {place})"));
                if self.estados.borrow_mut().observar_place(place) {
                    log.push(format!("place change detected: now PlaceId {place}"));
                }
            }

            let violacoes_antes = self.ler_violacoes(l);

            let _restaurar_caps = self.elevar_caps(l, log)?;

            let nativas = self.preparar_nativas(&sessao, trap, freio.stub, log);
            let src_addr = self.regiao_dados(&sessao, freio.stub, trap)?;
            self.alvo.escrever(src_addr, chunk).map_err(|e| ErroMotor::Io(e.to_string()))?;
            // Pausa o GC durante luau_load + empilhar_nativas + chamada: sem isso,
            // luaC_checkGC pode disparar luaD_shrinkstack(L) e realocar L->stack,
            // invalidando ponteiros na pilha C da thread pausada (crash).
            let _pausa_gc = PausaGc::entrar(&self.alvo, g, self.layout().gc_threshold, log);
            let carregado =
                self.carregar(&sessao, tid, freio, l, top_antes, nome, src_addr, chunk.len(), trap, log);
            let violacoes_load = self.ler_violacoes(l);
            // O load do nosso chunk é o que apaga o bit 30 (bytecode-sig).
            // Re-liga só o que estava de pé antes e caiu agora, por OR no
            // nibble alto: o índice do registry fica intacto.
            let violacoes_load = self.restaurar_violacoes(
                l,
                violacoes_antes,
                violacoes_load,
                0b100,
                "depois do load",
                log,
            );
            let resultado = match carregado {
                Ok((func, assinatura)) => {
                    self.chamar_closure(&sessao, tid, l, func, top_antes, &assinatura, nativas, trap, log)
                }
                Err(e) => Err(e),
            };
            let violacoes_fim = self.ler_violacoes(l);
            // Execução válida: re-liga tudo o que caiu desde o início. Se a
            // call falhou, só o bit do load (o erro pode ser a causa do resto).
            let permitidos = if resultado.is_ok() { 0b111 } else { 0b100 };
            let violacoes_fim = self.restaurar_violacoes(
                l,
                violacoes_antes,
                violacoes_fim,
                permitidos,
                "depois da call",
                log,
            );
            self.relatar_violacoes(violacoes_antes, violacoes_load, violacoes_fim, log);
            resultado
        })()
    }

    /// Offset de `registryfree` no `global_State` deste payload, se medido.
    /// `LUARIA_REGISTRY_FREE=0x...` força um valor para builds ainda não mapeadas.
    fn registry_free(&self) -> Option<u64> {
        if let Ok(v) = std::env::var("LUARIA_REGISTRY_FREE") {
            if let Ok(n) = u64::from_str_radix(v.trim().trim_start_matches("0x"), 16) {
                return Some(n);
            }
        }
        crate::violacoes::registry_free_para(self.layout().global)
    }

    fn ler_violacoes(&self, l: u64) -> Option<crate::violacoes::Violacoes> {
        let registry_free = self.registry_free()?;
        crate::violacoes::ler(&self.alvo, l, self.layout().global, registry_free).ok()
    }

    /// Re-liga por read-modify-write os bits de segurança que estavam de pé em
    /// `referencia` e caíram em `atual`, limitado a `permitidos`. Nunca toca os
    /// 28 bits baixos do registry (índice da free-list): a escrita é `or` no
    /// nibble alto. `LUARIA_RESTAURAR_VIOLACOES=0` desliga.
    fn restaurar_violacoes(
        &self,
        l: u64,
        referencia: Option<crate::violacoes::Violacoes>,
        atual: Option<crate::violacoes::Violacoes>,
        permitidos: u32,
        rotulo: &str,
        log: &mut Vec<String>,
    ) -> Option<crate::violacoes::Violacoes> {
        // Sem referência (payload não mapeado) não há o que comparar; devolve a
        // leitura atual para não perder o relatório.
        let Some(referencia) = referencia else { return atual };
        let Some(atual) = atual else { return None };
        let caidos = crate::violacoes::bits_caidos(&referencia, &atual, permitidos);
        if caidos == 0 {
            return Some(atual);
        }
        if std::env::var("LUARIA_RESTAURAR_VIOLACOES").is_ok_and(|v| v == "0") {
            log.push(format!("violations restore ({rotulo}) disabled by LUARIA_RESTAURAR_VIOLACOES"));
            return Some(atual);
        }
        let registry_free = self.registry_free()?;
        match crate::violacoes::ligar_bits(
            &self.alvo,
            l,
            self.layout().global,
            registry_free,
            caidos,
        ) {
            Ok((antes, depois)) => {
                log.push(format!(
                    "violations restored ({rotulo}): {:#x}({:#x}) -> {:#x}({:#x}); registry index {:#x} -> {:#x}",
                    antes.bits,
                    antes.bruto,
                    depois.bits,
                    depois.bruto,
                    antes.indice(),
                    depois.indice()
                ));
                Some(depois)
            }
            Err(e) => {
                log.push(format!("violations restore failed ({rotulo}): {e}"));
                Some(atual)
            }
        }
    }

    /// Mostra os bits nos três pontos do chunk (antes, depois do load e depois
    /// da chamada) quando algum mudou, algum está sujo ou `LUARIA_VIOLACOES=1`.
    fn relatar_violacoes(
        &self,
        antes: Option<crate::violacoes::Violacoes>,
        apos_load: Option<crate::violacoes::Violacoes>,
        fim: Option<crate::violacoes::Violacoes>,
        log: &mut Vec<String>,
    ) {
        if antes.is_none() && apos_load.is_none() && fim.is_none() {
            return;
        }
        let txt = |v: Option<crate::violacoes::Violacoes>| match v {
            Some(v) => format!("{:#x}({:#x})", v.bits, v.bruto),
            None => "?".to_string(),
        };
        let pontos = [antes, apos_load, fim];
        let mudou = pontos.windows(2).any(|par| par[0] != par[1]);
        let sujo = pontos.iter().flatten().any(|v| !v.limpo());
        if !(mudou || sujo || std::env::var("LUARIA_VIOLACOES").is_ok()) {
            return;
        }
        let mut tags: Vec<&str> = Vec::new();
        for v in pontos.iter().flatten() {
            for t in v.tags() {
                if !tags.contains(&t) {
                    tags.push(t);
                }
            }
        }
        log.push(format!(
            "violations: antes={} load={} fim={} ({})",
            txt(antes),
            txt(apos_load),
            txt(fim),
            if tags.is_empty() { "clean".to_string() } else { tags.join(",") }
        ));
    }


    /// Põe a closure do script no topo da pilha de `l` e devolve o endereço dela.
    ///
    /// A chamada é `luau_load(L, nome, dados, tamanho, env)` deste build. Ele monta o descritor, roda o undump dentro de um
    /// `rawrunprotected` e devolve o status (0 = ok); a closure fica empilhada
    /// em `L->top`. Chamar o undump direto **não** funciona: ele é
    /// o `func(L, ud)` do pcall interno e sem a proteção o estado da pilha não
    /// é restaurado.
    fn carregar(
        &self,
        sessao: &Sessao,
        _tid: i32,
        freio: &Hook,
        l: u64,
        top_antes: u64,
        nome: u64,
        src_addr: u64,
        tam_dados: usize,
        trap: u64,
        log: &mut Vec<String>,
    ) -> Result<(u64, Vec<u8>), ErroMotor> {
        if let Ok(b) = self.alvo.bytes(src_addr, 24) {
            log.push(format!("stub+{src_addr:#x} before load: {}", hex(&b)));
        }
        let off_load = self.anchors.luau_load.ok_or(ErroMotor::SemAncoras)?;
        // O undump de um chunk grande desce bem mais que os 512 bytes que a
        // chamada antiga reservava; roda na pilha própria do rabo da região.
        let pilha_chamada = src_addr + TAM_REGIAO as u64 - 0x100;
        let status = sessao
            .chamar(
                &self.alvo,
                self.alvo.base + off_load,
                [l, nome, src_addr, tam_dados as u64, 0, 0],
                trap,
                pilha_chamada,
            )
            .map_err(|e| ErroMotor::Io(e.to_string()))?;
        let top = self.alvo.u64_em(l + self.layout().top).unwrap_or(0);
        log.push(format!(
            "luau_load(+{off_load:#x}) status={status}; top {top_antes:#x} -> {top:#x}"
        ));
        if status != 0 {
            if top == top_antes + 16 {
                let val = self.alvo.u64_em(top - 16).unwrap_or(0);
                let tt = self.alvo.u32_em(top - 16 + OFF_TT).unwrap_or(0xff);
                let txt = if tt == 6 { self.ler_tstring(val) } else { None };
                log.push(format!("loader error: tt={tt} {txt:?}"));
            }
            let _ = self.alvo.escrever(l + self.layout().top, &top_antes.to_le_bytes());
            return Err(ErroMotor::Compilacao(status as i32));
        }
        let f = self.closure_no_topo(l, top_antes, log).ok_or_else(|| {
            ErroMotor::Io("load returned without a closure on top of the stack (tt != 8)".into())
        })?;
        // O Proto guarda em +0x40 um PONTEIRO para a máscara de capabilities do
        // trecho (`caps efetivas = caps da thread & *[proto+0x40]`). O chunk que
        // sai do `luau_load` nasce com o campo nulo, e o cliente então usa a
        // máscara padrão — que é 0, negando toda capability. Aponta a árvore de
        // protos do chunk para uma máscara de uns na página do stub; aí quem
        // decide passa a ser a palavra da thread (elevada em `elevar_caps`).
        self.apontar_mascara_proto(f, freio.stub, log)?;
        // Nada a reescrever: o `loadsafe` do cliente já aplica o `remap` no
        // array de código (por isso o chunk vai em *wire* neste build). O
        // `patchar_codigo` antigo era sintoma de entregar o bytecode duas vezes
        // traduzido e usava offsets de Proto de outro build.
        Ok((f, self.assinatura.borrow().clone()))
    }

    /// Empilha uma closure C por nativa logo acima da closure do chunk; viram args do chunk.
    /// A folga física foi checada em fase_remota (SLOTS_CARGA + QTD), então o
    /// lua_checkstack interno do pushcclosurek nunca realoca. Se mesmo assim a
    /// pilha mudar de endereço, o deslocamento garante o `func` certo.
    fn empilhar_nativas(
        &self,
        sessao: &Sessao,
        l: u64,
        func: u64,
        fns: &[Option<u64>],
        trap: u64,
        log: &mut Vec<String>,
    ) -> Result<u64, ErroMotor> {
        let stack = self.alvo.u64_em(l + self.layout().stack).unwrap_or(0);
        let top = self.alvo.u64_em(l + self.layout().top).unwrap_or(0);
        let (stack_last, nc) = self.ler_folga(l);
        checar_folga(stack, top, stack_last, nc, fns.len() as u64 + 1)
            .map_err(|m| ErroMotor::Io(format!("no stack headroom for the natives: {m}")))?;
        let (off_func, off_top) = (func - stack, top - stack);
        let pushccl = self
            .anchors
            .lua_pushcclosurek
            .ok_or_else(|| ErroMotor::Io("lua_pushcclosurek not resolved in this payload".into()))?;
        for f in fns {
            match f {
                Some(f) => {
                    // pushcclosurek(L, fn, debugname=0, nup=0, cont=0)
                    sessao
                        .chamar(&self.alvo, self.alvo.base + pushccl, [l, *f, 0, 0, 0, 0], trap, 0)
                        .map_err(|e| ErroMotor::Io(e.to_string()))?;
                }
                // Sem perfil para esta nativa: empilha `nil` (TValue zerado) em
                // vez de deslocar as posições do wrapper. A folga já foi checada.
                None => self.empilhar_nil(l)?,
            }
        }
        let stack_novo = self.alvo.u64_em(l + self.layout().stack).unwrap_or(0);
        let top_novo = self.alvo.u64_em(l + self.layout().top).unwrap_or(0);
        if stack_novo != stack {
            log.push(format!("stack reallocated during natives: {stack:#x} -> {stack_novo:#x}"));
        }
        if top_novo.wrapping_sub(stack_novo) != off_top + 16 * fns.len() as u64 {
            return Err(ErroMotor::Io(format!("unexpected top after natives: {top_novo:#x}")));
        }
        let desligadas = fns.iter().filter(|f| f.is_none()).count();
        let ligadas = fns.len() - desligadas;
        if desligadas == 0 {
            log.push(format!("nativas: {ligadas} closures C empilhadas"));
        } else {
            log.push(format!("nativas: {ligadas} closures C empilhadas, {desligadas} nil"));
        }
        Ok(stack_novo + off_func)
    }

    /// Empilha um `nil` escrito direto (TValue de 16 bytes zerados): não precisa
    /// de `lua_pushnil` nem de closure C, e a posição do argumento é preservada.
    fn empilhar_nil(&self, l: u64) -> Result<(), ErroMotor> {
        let top = self
            .alvo
            .u64_em(l + self.layout().top)
            .map_err(|_| ErroMotor::Io("could not read L->top to push nil".into()))?;
        self.alvo
            .escrever(top, &[0u8; 16])
            .map_err(|e| ErroMotor::Io(e.to_string()))?;
        self.alvo
            .escrever(l + self.layout().top, &(top + 16).to_le_bytes())
            .map_err(|e| ErroMotor::Io(e.to_string()))?;
        Ok(())
    }

    /// Chama a closure carregada e registra o que ela devolveu.
    fn chamar_closure(
        &self,
        sessao: &Sessao,
        tid: i32,
        l: u64,
        func: u64,
        top_antes: u64,
        assinatura: &[u8],
        nativas: Option<[Option<u64>; nativas::QTD as usize]>,
        trap: u64,
        log: &mut Vec<String>,
    ) -> Result<(), ErroMotor> {
        let stack_antes = self.alvo.u64_em(l + self.layout().stack).unwrap_or(0);
        log.push(format!("closure at {func:#x}, value {:#x}", self.alvo.u64_em(func).unwrap_or(0)));
        // O campo `code` do Proto muda de lugar entre builds da Roblox. Em vez de
        // chutar offset, procura na closure e no Proto um ponteiro cujo conteúdo
        // seja o começo do chunk compilado. Custa 0x200 leituras: só com LUARIA_DIAG.
        if std::env::var("LUARIA_DIAG").is_ok() && !assinatura.is_empty() {
            if let Some(cl) = self.alvo.u64_em(func).ok().filter(|v| *v != 0) {
                let proto = self.alvo.u64_em(cl + 0x18).unwrap_or(0);
                for (rotulo, obj) in [("closure", cl), ("proto", proto)] {
                    if obj < 0x1000 {
                        continue;
                    }
                    for off in (0..0x100u64).step_by(8) {
                        let Some(p) = self.alvo.u64_em(obj + off).ok().filter(|v| *v > 0x1000) else { continue };
                        let igual = self.alvo.bytes(p, assinatura.len()).map(|b| b == assinatura).unwrap_or(false);
                        if igual {
                            log.push(format!("chunk loaded at {p:#x} ({rotulo}+{off:#x})"));
                        }
                    }
                }
            }
        }
        if let Ok(cl) = self.alvo.u64_em(func) {
            let proto = self.alvo.u64_em(cl + 0x18).unwrap_or(0);
            let hdr = self.alvo.bytes(cl, 0x20).unwrap_or_default();
            log.push(format!("closure hdr: {}", hex(&hdr)));
            if proto != 0 {
                let code = self.alvo.u64_em(proto + 0x28).unwrap_or(0);
                log.push(format!("proto.code={code:#x} stacksize={} preload={}",
                    self.alvo.bytes(cl + 5, 1).map(|b| b[0]).unwrap_or(0xff),
                    self.alvo.bytes(cl + 6, 1).map(|b| b[0]).unwrap_or(0xff)));
                // `k`/`sizek`/`sizeupvalues` andam entre builds; em vez de chutar
                // offset, lista os ponteiros do Proto cujo alvo parece um array de
                // TValues (o `tt` fica em +0xc e é pequeno). Só com LUARIA_DIAG.
                if let Ok(hdr) = self.alvo.bytes(proto, 0x100) {
                    log.push(format!("proto hdr: {}", hex(&hdr)));
                }
                for off in (0..0x100u64).step_by(8) {
                    let Some(p) = self.alvo.u64_em(proto + off).ok().filter(|v| *v > 0x1000) else { continue };
                    let Ok(b) = self.alvo.bytes(p, 0x10) else { continue };
                    let tt = u32::from_le_bytes([b[0xc], b[0xd], b[0xe], b[0xf]]);
                    if tt <= 16 {
                        log.push(format!("proto+{off:#x} -> {p:#x} (TValue tt={tt})"));
                    }
                }
                // Tabela de constantes: mostra valor e `tt` de cada slot; o fim
                // (tt fora de 0..=16) denuncia o `sizek` real do Proto.
                if let Some(k) = self.alvo.u64_em(proto + 0x20).ok().filter(|v| *v > 0x1000) {
                    for i in 0..40u64 {
                        let Ok(b) = self.alvo.bytes(k + i * 0x10, 0x10) else { break };
                        let valor = u64::from_le_bytes(b[..8].try_into().unwrap());
                        let tt = u32::from_le_bytes([b[0xc], b[0xd], b[0xe], b[0xf]]);
                        log.push(format!("k[{i}] value={valor:#x} tt={tt}"));
                        if tt > 16 {
                            break;
                        }
                    }
                }
                let campos = self.alvo.bytes(proto + 0x9c, 0x1c).unwrap_or_default();
                log.push(format!("proto sizes (0x9c..0xb8): {}", hex(&campos)));
                if let Some(p) = self.alvo.u64_em(proto + 0x30).ok().filter(|v| *v > 0x1000) {
                    let ponteiros = self.alvo.bytes(p, 0x40).unwrap_or_default();
                    log.push(format!("proto+0x30 -> {p:#x}: {}", hex(&ponteiros)));
                }
                // Candidato a `p[]` (array de `Proto*`): segue os filhos diretos
                // e despeja o cabeçalho de cada um.
                if let Some(p) = self.alvo.u64_em(proto + 0x48).ok().filter(|v| *v > 0x1000) {
                    let arr = self.alvo.bytes(p, 0x20).unwrap_or_default();
                    log.push(format!("proto+0x48 -> {p:#x}: {}", hex(&arr)));
                    for j in 0..4usize {
                        let Some(b) = arr.get(j * 8..j * 8 + 8) else { break };
                        let filho = u64::from_le_bytes(b.try_into().unwrap());
                        if filho < 0x1000 {
                            break;
                        }
                        let h = self.alvo.bytes(filho, 0x100).unwrap_or_default();
                        log.push(format!("filho[{j}] {filho:#x} hdr: {}", hex(&h)));
                        let fs = self.alvo.bytes(filho + 0x9c, 0x1c).unwrap_or_default();
                        log.push(format!("filho[{j}] sizes: {}", hex(&fs)));
                    }
                }
                if code != 0 {
                    let ins = self.alvo.bytes(code, 32).unwrap_or_default();
                    log.push(format!("code[0..32]: {}", hex(&ins)));
                }
            }
        }
        if std::env::var("LUARIA_SEM_EXEC").is_ok() {
            return Ok(());
        }
        let func = match nativas {
            Some(fns) => match self.empilhar_nativas(sessao, l, func, &fns, trap, log) {
                Ok(f) => f,
                Err(e) => {
                    self.restaurar_topo(l, top_antes, stack_antes, log);
                    return Err(e);
                }
            },
            None => func,
        };
        // Estratégias de chamada, escolhidas por LUARIA_EST (padrão 2):
        //   1 = corpo de luaD_call (precall + luaV_execute) — o caminho completo
        //   2 = luaD_call (entrada hookada, transparente com o freio desarmado)
        //   3 = luaD_precall + luaV_execute separados
        // Script ainda não começou: se faltar folga para o proto inteiro, devolve o
        // topo e erra aqui, sem entrar no luaD_precall que cresceria a pilha.
        let maxstack = self
            .alvo
            .u64_em(func)
            .ok()
            .and_then(|cl| self.alvo.bytes(cl + 5, 1).ok())
            .map_or(0, |b| u64::from(b[0]));
        let stack = self.alvo.u64_em(l + self.layout().stack).unwrap_or(0);
        let top = self.alvo.u64_em(l + self.layout().top).unwrap_or(0);
        let (stack_last, nc) = self.ler_folga(l);
        // Depois das nativas o topo já subiu; o embrulho empacota as nativas em
        // uma tabela e passa só 1 arg para `coroutine.resume(co, __luaria_n)`.
        let estrategia = estrategia_pedida();
        let necessarios = if estrategia == 2 {
            maxstack + LUA_MINSTACK_SLOTS + 12
        } else {
            maxstack + 2 + LUA_MINSTACK_SLOTS
        };
        match checar_folga(stack, top, stack_last, nc, necessarios) {
            Ok(livres) => log.push(format!("maxstack={maxstack} livres={livres} necessarios={necessarios}")),
            Err(m) => {
                self.restaurar_topo(l, top_antes, stack_antes, log);
                self.estados.borrow_mut().rejeitar(l, std::time::Instant::now());
                log.push(format!(
                    "thread stack too small for the chunk (maxstack={maxstack}): {m}; rejecting it"
                ));
                return Err(ErroMotor::PoucaPilha);
            }
        }
        log.push(format!("strategy {estrategia}"));
        let ret = match self.executar_estrategia(sessao, estrategia, 0, l, func, trap, log) {
            Ok(v) => v,
            Err(e) => {
                self.registrar_parada(tid, log);
                self.diagnostico_vm(l, log);
                self.restaurar_topo(l, top_antes, stack_antes, log);
                return Err(e);
            }
        };
        let top = self.alvo.u64_em(l + self.layout().top).unwrap_or(0);
        log.push(format!("run ret={ret:#x}; top {top_antes:#x} -> {top:#x}"));
        self.restaurar_topo(l, top_antes, stack_antes, log);
        for (i, p) in (func..func + 16 * 3).step_by(16).enumerate() {
            let val = self.alvo.u64_em(p).unwrap_or(0);
            let tt = self.alvo.u32_em(p + OFF_TT).unwrap_or(0xff);
            match tt {
                1 => log.push(format!("  retorno[{i}]: booleano {}", if val != 0 { "true" } else { "false" })),
                6 => {
                    if let Some(txt) = self.ler_tstring(val) {
                        log.push(format!("  retorno[{i}]: string {txt:?}"));
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Devolve `L->top` ao valor de antes da carga.
    ///
    /// O `luaD_call` remoto deixa no topo a closure e os temporários do script.
    /// O `luaD_call` original do jogo (que o hook libera em seguida) empilharia
    /// por cima disso; a pilha cresce a cada execução e o cliente acaba
    /// morrendo no caminho de script dele (medido: SIGSEGV após ~5 execuções).
    /// O topo é a única coisa a restaurar: `ci`/`base` o próprio `luaD_call`
    /// devolve, e o valor da closure fica na memória abaixo do topo restaurado.
    pub(crate) fn restaurar_topo(&self, l: u64, top_antes: u64, stack_antes: u64, log: &mut Vec<String>) {
        let atual = self.alvo.u64_em(l + self.layout().top).unwrap_or(0);
        // A pilha do Lua pode ser REALOCADA durante a chamada. Guardar o
        // endereço absoluto e devolvê-lo depois aponta para memória liberada —
        // era isso que derrubava o cliente logo após a primeira execução.
        // O que se preserva é o deslocamento em relação a `L->stack`.
        let stack = self.alvo.u64_em(l + self.layout().stack).unwrap_or(0);
        let novo = if stack_antes != 0 && stack != 0 {
            stack + top_antes.saturating_sub(stack_antes)
        } else {
            top_antes
        };
        if atual == novo {
            return;
        }
        if let Err(e) = self.alvo.escrever(l + self.layout().top, &novo.to_le_bytes()) {
            log.push(format!("failed to restore the top: {e}"));
        } else {
            log.push(format!("top restored: {atual:#x} -> {novo:#x}"));
        }
    }

    pub(crate) fn registrar_parada(&self, tid: i32, log: &mut Vec<String>) {
        if let Ok((rip, rsp)) = regs_de(tid) {
            log.push(format!(
                "stopped at rip={rip:#x} (+{:#x} of payload) rsp={rsp:#x}",
                rip.saturating_sub(self.alvo.base)
            ));
        }
    }

    /// Estado da VM no momento da falha: ci, savedpc, primeiro opcode e o handler
    /// que a tabela de dispatch aponta para ele.
    fn diagnostico_vm(&self, l: u64, log: &mut Vec<String>) {
        let ci = self.alvo.u64_em(l + self.layout().ci).unwrap_or(0);
        let top = self.alvo.u64_em(l + self.layout().top).unwrap_or(0);
        let base = self.alvo.u64_em(l + self.layout().base).unwrap_or(0);
        log.push(format!("  vm: ci={ci:#x} base={base:#x} top={top:#x}"));
        if ci == 0 {
            return;
        }
        let pc = self.alvo.u64_em(ci + self.layout().ci_savedpc).unwrap_or(0);
        let func = self.alvo.u64_em(ci + self.layout().ci_func).unwrap_or(0);
        log.push(format!("  ci: func={func:#x} savedpc={pc:#x}"));
        if pc == 0 {
            return;
        }
        let insn = self.alvo.u32_em(pc).unwrap_or(0xffff_ffff);
        let op = (insn & 0xff) as u64;
        let tabela = self.alvo.u64_em(self.alvo.base + 0x70b8e20 + op * 8).unwrap_or(0);
        log.push(format!("  first instruction {insn:#010x} (op {op}) handler={tabela:#x}"));
        // a tabela de despacho do interpretador tem buracos: opcode fora do mapa
        // deste build cai em handler nulo e o despacho vai para o endereço 0
        let nulos = (0..110u64)
            .filter(|i| self.alvo.u64_em(self.alvo.base + 0x70b8e20 + i * 8).unwrap_or(0) == 0)
            .count();
        log.push(format!("  dispatch table: {nulos} of 110 indices without handler"));
    }

    pub(crate) fn executar_estrategia(
        &self,
        sessao: &Sessao,
        estrategia: u32,
        nresultados: u64,
        l: u64,
        func: u64,
        trap: u64,
        log: &mut Vec<String>,
    ) -> Result<u64, ErroMotor> {
        // Mesma razão do `carregar`: a chamada usa a pilha própria do rabo da
        // região em vez de descer sobre os quadros da thread pausada.
        let pilha = {
            let r = self.regiao.get();
            if r != 0 {
                r + TAM_REGIAO as u64 - 0x100
            } else {
                0
            }
        };
        match estrategia {
            2 => sessao
                .chamar(&self.alvo, self.alvo.base + self.anchors.lua_d_call.unwrap_or(0), [l, func, nresultados, 0, 0, 0], trap, pilha)
                .map_err(|e| ErroMotor::Io(e.to_string())),
            3 => {
                self.conferir_prologo(FN_PRECALL, &[0x55, 0x48, 0x89, 0xe5, 0x41, 0x57])?;
                let r = sessao
                    .chamar(&self.alvo, self.alvo.base + FN_PRECALL, [l, func, 0, 0, 0, 0], trap, 0)
                    .map_err(|e| ErroMotor::Io(e.to_string()))?;
                log.push(format!("precall ret={r}"));
                self.conferir_prologo(FN_EXECUTAR, &[0x80, 0x7f, 0x06, 0x00])?;
                sessao
                    .chamar(&self.alvo, self.alvo.base + FN_EXECUTAR, [l, 0, 0, 0, 0, 0], trap, pilha)
                    .map_err(|e| ErroMotor::Io(e.to_string()))
            }
            _ => {
                self.conferir_prologo(FN_CORPO_CALL, &[0x55, 0x48, 0x89, 0xe5, 0x41, 0x57])?;
                sessao
                    .chamar(&self.alvo, self.alvo.base + FN_CORPO_CALL, [l, func, nresultados, 0, 0, 0], trap, pilha)
                    .map_err(|e| ErroMotor::Io(e.to_string()))
            }
        }
    }

    /// Desarma a recusa de assinatura do `loadsafe` para chunks grandes.
    ///
    /// O site é a comparação com 1 logo depois do verificador.
    /// Com a constante trocada por 0x7f o desvio é sempre tomado, então o
    /// undump roda sem que o status "corrupted" derrube a carga. Só o compare
    /// muda: o verificador continua executando e nada mais no cliente depende
    /// do retorno dele (xref único, medido por payload).
    fn dispensar_verificacao(&self, log: &mut Vec<String>) -> Result<(), ErroMotor> {
        let Some(off) = self.site_verificacao else {
            // Sem site descoberto neste payload: segue sem patch. Se a
            // verificação de assinatura existir e recusar o chunk, o erro real
            // do load aparece no log — que é o que precisamos para achar o
            // site novo. Falhar alto aqui esconderia o comportamento.
            log.push("verification site not found; continuing without patch".into());
            return Ok(());
        };
        let site = self.alvo.base + off;
        let atual = self.alvo.bytes(site, 4).map_err(|e| ErroMotor::Io(e.to_string()))?;
        if atual == BYTES_VERIFICACAO_PATCH {
            return Ok(());
        }
        if atual != BYTES_VERIFICACAO {
            return Err(ErroMotor::Io(format!(
                "verification site at +{off:#x} does not match ({}); different payload",
                hex(&atual)
            )));
        }
        // uma escrita de 1 byte é atômica, mas parar as threads evita que uma
        // thread já dentro do compares veja o valor novo no meio da instrução.
        // No Sober, ptrace é bloqueado (EPERM), então escrevemos direto via process_vm_writev.
        let paradas = if self.alvo.eh_sober {
            None
        } else {
            Some(self.alvo.parar_com_guarda())
        };
        let r = self.alvo.escrever(site + 2, &[0x7f]);
        drop(paradas);
        r.map_err(|e| ErroMotor::Io(e.to_string()))?;
        log.push("signature check skipped (chunk >= 280 bytes)".into());
        Ok(())
    }

    /// Execução sem `ptrace` para Sober/Flatpak via `MailboxHook` em `Heartbeat::step()`.
    fn executar_sober(&mut self, codigo: &str, log: &mut Vec<String>) -> Result<(), ErroMotor> {
        use std::time::Duration;

        // Quando chamado a partir da UI/MCP sem privilégio root, delega para `sudo -n metamethod-cli`
        // (que possui regra NOPASSWD em /etc/sudoers.d/luaria para abrir /proc/<pid>/mem no Flatpak).
        extern "C" {
            fn geteuid() -> u32;
        }
        if unsafe { geteuid() } != 0 && std::env::var("LUARIA_MAILBOX").is_err() {
            return self.delegar_sober_cli(codigo, log);
        }

        let bytecode = self.preparar_chunk(codigo, log)?;
        self.dispensar_verificacao(log)?;

        let luau_load_off = self.anchors.luau_load.ok_or(ErroMotor::SemAncoras)?;
        let resume_interno = self.anchors.lua_resume.ok_or(ErroMotor::SemAncoras)?;
        let lua_resume_off = crate::mailbox::resolver_lua_resume_publico(&self.elf, resume_interno)
            .unwrap_or(resume_interno);
        let mmap_got = crate::mailbox::resolver_mmap_got(&self.elf)
            .ok_or_else(|| ErroMotor::Io("mmap GOT slot not found in Sober ELF".into()))?;
        let newthread_off = crate::mailbox::resolver_lua_newthread(&self.elf)
            .ok_or_else(|| ErroMotor::Io("lua_newthread not found in Sober ELF".into()))?;
        let ts_off = crate::mailbox::resolver_task_scheduler(&self.elf, &self.alvo)
            .ok_or_else(|| ErroMotor::Io("TaskScheduler not found in live Sober process".into()))?;

        let hook = crate::mailbox::instalar_heartbeat_hook(&self.elf, &self.alvo, &ts_off, None)
            .map_err(|e| ErroMotor::Io(format!("heartbeat hook: {e}")))?;
        struct Desinstalar<'a> {
            alvo: &'a Alvo,
            hook: crate::mailbox::MailboxHook,
        }
        impl Drop for Desinstalar<'_> {
            fn drop(&mut self) {
                let _ = self.hook.desinstalar(self.alvo);
            }
        }
        let _guard = Desinstalar { alvo: &self.alvo, hook: hook.clone() };

        let timeout = Duration::from_secs(5);
        let mmap_fn = self.alvo.u64_em(self.alvo.base + mmap_got)
            .map_err(|e| ErroMotor::Io(format!("read mmap GOT: {e}")))?;

        let regiao = if self.regiao.get() >= 0x10000 {
            self.regiao.get()
        } else {
            let guardado = self.alvo.u64_em(hook.mailbox_addr + crate::mailbox::OFF_SCRATCH + 8).unwrap_or(0);
            if guardado >= 0x10000 && self.alvo.bytes(guardado, 8).is_ok() {
                self.regiao.set(guardado);
                guardado
            } else {
                let r = hook
                    .executar_chamada6(&self.alvo, mmap_fn, [0, 0x100_0000, 7, 0x22, u64::MAX, 0], timeout)
                    .map_err(|e| ErroMotor::Io(format!("sober mmap: {e}")))?;
                if r < 0x10000 || r == u64::MAX {
                    return Err(ErroMotor::Io(format!("sober mmap failed: {r:#x}")));
                }
                let _ = self.alvo.escrever(hook.mailbox_addr + crate::mailbox::OFF_SCRATCH + 8, &r.to_le_bytes());
                self.regiao.set(r);
                r
            }
        };

        let (_sc, global_l) = crate::mailbox::encontrar_global_state_sober(&self.alvo, &ts_off, false)
            .map_err(|e| ErroMotor::Io(format!("ScriptContext GlobalState: {e}")))?;

        let l_exec = hook
            .executar_chamada(&self.alvo, self.alvo.base + newthread_off, global_l, 0, timeout)
            .map_err(|e| ErroMotor::Io(format!("lua_newthread: {e}")))?;
        if l_exec < 0x10000 {
            return Err(ErroMotor::Io(format!("lua_newthread returned invalid L={l_exec:#x}")));
        }

        let nome = b"=luaria\0";
        let off_bc = 0x90_0000u64;
        self.alvo.escrever(regiao, nome).map_err(|e| ErroMotor::Io(e.to_string()))?;
        self.alvo.escrever(regiao + off_bc, &bytecode).map_err(|e| ErroMotor::Io(e.to_string()))?;

        let rc_load = hook
            .executar_chamada6(
                &self.alvo,
                self.alvo.base + luau_load_off,
                [l_exec, regiao, regiao + off_bc, bytecode.len() as u64, 0, 0],
                timeout,
            )
            .map_err(|e| ErroMotor::Io(format!("luau_load: {e}")))? as i32;
        if rc_load != 0 {
            let msg = self.ler_erro_pilha(l_exec).unwrap_or_else(|| format!("luau_load failed ({rc_load})"));
            return Err(ErroMotor::Io(msg));
        }

        // Eleva capabilities dos Protos do chunk carregado e da thread `l_exec`
        if let Ok(top) = self.alvo.u64_em(l_exec + self.layout().top) {
            if top >= 0x10010 {
                let _ = self.apontar_mascara_proto(top - 16, regiao + 0x80 - OFF_CAPS_OBJ, log);
            }
        }
        if let Some(ref caps) = self.caps {
            let id_pedida = identidade_pedida();
            if id_pedida > 0 {
                if let (Ok(bloco), Some(novas)) = (
                    self.alvo.u64_em(l_exec + caps.threaddata),
                    caps.para_identidade(id_pedida),
                ) {
                    if bloco >= 0x1000 {
                        let _ = self.alvo.escrever(bloco + caps.identidade, &id_pedida.to_le_bytes());
                        let _ = self.alvo.escrever(bloco + caps.capabilities, &novas.to_le_bytes());
                        log.push(format!("sober caps: identity -> {id_pedida}, caps -> {novas:#x}"));
                    }
                }
            }
        }

        // Instala nativas + página da ponte + anel dentro de `regiao` e empilha args para o prelude
        let narg = self.instalar_e_empilhar_nativas_sober(&hook, regiao, l_exec, timeout, log);

        let rc_resume = hook
            .executar_chamada6(&self.alvo, self.alvo.base + lua_resume_off, [l_exec, 0, narg, 0, 0, 0], timeout)
            .map_err(|e| ErroMotor::Io(format!("lua_resume: {e}")))? as i32;
        log.push(format!("sober: L={l_exec:#x} load={rc_load} resume={rc_resume} narg={narg}"));
        if rc_resume > 1 {
            let msg = self.ler_erro_pilha(l_exec).unwrap_or_else(|| format!("lua_resume failed ({rc_resume})"));
            return Err(ErroMotor::Io(msg));
        }
        Ok(())
    }

    fn instalar_e_empilhar_nativas_sober(
        &self,
        hook: &crate::mailbox::MailboxHook,
        regiao: u64,
        l_exec: u64,
        timeout: std::time::Duration,
        log: &mut Vec<String>,
    ) -> u64 {
        if !nativas::ligadas() {
            return 0;
        }
        let confere = |f: &nativas::FuncaoJogo| self.conferir_prologo(f.va, &f.prologo).is_ok();
        let Some(perfil) = nativas::escolher_perfil(&confere) else {
            log.push("sober natives: no matching profile".into());
            return 0;
        };
        let disp = perfil.disponiveis(&confere);
        let stub = regiao + 0x1000;
        let pagina = regiao + 0x2000;
        let anel = regiao + 0x10000;

        // 1. Elevador (__n_el) para corrotinas
        let caps_elev = self.caps.as_ref().and_then(|c| caps_para_executor(c, identidade_pedida()));
        let elev = match &self.caps {
            Some(c) => nativas::montar_elevar_com(caps_elev, identidade_pedida(), c.threaddata, c.identidade, c.capabilities),
            None => nativas::montar_elevar(caps_elev, identidade_pedida()),
        };
        let _ = self.alvo.escrever(stub + nativas::OFF_ELEVAR, &elev);

        // 2. Bloco de nativas VM
        let bloco = nativas::montar_bloco(perfil, self.alvo.base);
        let _ = self.alvo.escrever(stub + nativas::OFF_NATIVAS, &bloco);

        // 3. Anel + Página da ponte
        if !self.anel_valido(anel) {
            let _ = self.alvo.escrever(anel, &cabecalho_anel());
        }
        let _ = self.alvo.escrever(hook.mailbox_addr + crate::mailbox::OFF_SCRATCH, &anel.to_le_bytes());

        let base = self.alvo.base;
        let endereco = |ok: bool, f: &nativas::FuncaoJogo| if ok { base + f.va } else { 0 };
        let pushlstring = endereco(disp.ponte_pushlstring, perfil.pushlstring);
        let barrierf = endereco(disp.ponte_barrierf, perfil.barrierf);
        let setupvalue = endereco(disp.ponte_setupvalue, perfil.setupvalue);
        let bc = |f: Option<&'static nativas::FuncaoJogo>| f.filter(|_| disp.bytecode).map_or(0, |f| base + f.va);
        let namecall = perfil.namecall_direto.filter(|_| disp.namecall_direto).map_or(0, |f| base + f.va);
        let newlclosure = perfil.newlclosure.filter(|_| disp.newlclosure).map_or(0, |f| base + f.va);

        let mut pg = ponte_nativas::montar_pagina_bc(
            perfil.ponte,
            pushlstring,
            barrierf,
            setupvalue,
            anel,
            bc(perfil.bc_decompress),
            bc(perfil.bc_luau_load),
            bc(perfil.bc_delete),
            namecall,
            newlclosure,
        );
        let mascara = regiao + 0x80;
        pg[ponte_nativas::OFF_SLOT_CAPS..ponte_nativas::OFF_SLOT_CAPS + 8].copy_from_slice(&mascara.to_le_bytes());
        if let (Some(pushccl), Some(dcall), Some(pcall), Some(dthrow)) = (
            self.anchors.lua_pushcclosurek,
            self.anchors.lua_d_call,
            self.anchors.lua_pcall,
            self.anchors.lua_d_throw,
        ) {
            pg[ponte_nativas::OFF_SLOT_PUSHCCLOSUREK..ponte_nativas::OFF_SLOT_PUSHCCLOSUREK + 8]
                .copy_from_slice(&(base + pushccl).to_le_bytes());
            pg[ponte_nativas::OFF_SLOT_LUAD_CALL..ponte_nativas::OFF_SLOT_LUAD_CALL + 8]
                .copy_from_slice(&(base + dcall).to_le_bytes());
            pg[ponte_nativas::OFF_SLOT_LUAD_PCALL..ponte_nativas::OFF_SLOT_LUAD_PCALL + 8]
                .copy_from_slice(&(base + pcall).to_le_bytes());
            pg[ponte_nativas::OFF_SLOT_LUAD_THROW..ponte_nativas::OFF_SLOT_LUAD_THROW + 8]
                .copy_from_slice(&(base + dthrow).to_le_bytes());
        }
        if let (Some(find_pd), Some(push_prop), Some(op_del)) = (
            self.anchors.find_property_descriptor,
            self.anchors.push_property,
            self.anchors.operator_delete,
        ) {
            pg[ponte_nativas::OFF_SLOT_FIND_PD..ponte_nativas::OFF_SLOT_FIND_PD + 8]
                .copy_from_slice(&(base + find_pd).to_le_bytes());
            pg[ponte_nativas::OFF_SLOT_PUSH_PROP..ponte_nativas::OFF_SLOT_PUSH_PROP + 8]
                .copy_from_slice(&(base + push_prop).to_le_bytes());
            pg[ponte_nativas::OFF_SLOT_OP_DELETE..ponte_nativas::OFF_SLOT_OP_DELETE + 8]
                .copy_from_slice(&(base + op_del).to_le_bytes());
        }
        if let Some(off_reg) = self.anchors.off_registry {
            pg[ponte_nativas::OFF_SLOT_REGISTRY..ponte_nativas::OFF_SLOT_REGISTRY + 8]
                .copy_from_slice(&off_reg.to_le_bytes());
        }
        if let Some(c) = &self.caps {
            pg[ponte_nativas::OFF_EXT_SLOT_CAPS_TABELA..ponte_nativas::OFF_EXT_SLOT_CAPS_TABELA + 8]
                .copy_from_slice(&(base + c.tabela).to_le_bytes());
        }
        // Slots do fireclick da extensão 2748: só grava quando o prólogo no alvo
        // confere, como o caminho 3222 faz. Slot zero = a nativa devolve falha.
        if perfil.ponte == ponte_nativas::Layout::P2748 {
            const PROLOGO_FC: [u8; 8] = [0x55, 0x48, 0x89, 0xe5, 0x41, 0x57, 0x41, 0x56];
            for (va, off) in [
                (nativas::FIRE_CLICK_VA_2748, ponte_nativas::OFF_EXT_SLOT_FIRECLICK),
                (nativas::FIRE_RIGHT_CLICK_VA_2748, ponte_nativas::OFF_EXT_SLOT_FIRERIGHTCLICK),
            ] {
                let alvo = base + va;
                if self.alvo.bytes(alvo, 8).ok().as_deref() == Some(&PROLOGO_FC[..]) {
                    pg[off..off + 8].copy_from_slice(&alvo.to_le_bytes());
                }
            }
        }
        let _ = self.alvo.escrever(pagina, &pg);

        let mut fns: [Option<u64>; nativas::QTD as usize] = [None; nativas::QTD as usize];
        fns[nativas::IDX_ELEVAR] = Some(stub + nativas::OFF_ELEVAR);
        if disp.getrawmetatable { fns[0] = Some(stub + perfil.off_getrawmetatable); }
        if disp.setrawmetatable { fns[1] = Some(stub + perfil.off_setrawmetatable); }
        if disp.setreadonly { fns[2] = Some(stub + perfil.off_setreadonly); }
        if disp.getconstant { fns[3] = Some(stub + perfil.off_getconstant); }
        if disp.getupvalue { fns[4] = Some(stub + perfil.off_getupvalue); }
        if let Some(off) = perfil.off_getgc.filter(|_| disp.getgc) { fns[5] = Some(stub + off); }
        fns[6] = Some(pagina + ponte_nativas::OFF_PE as u64);
        if disp.ponte_pushlstring { fns[7] = Some(pagina + perfil.ponte.off_pr() as u64); }
        if disp.ponte_barrierf { fns[8] = Some(pagina + perfil.ponte.off_sk() as u64); }
        if disp.ponte_setupvalue { fns[9] = Some(pagina + perfil.ponte.off_su() as u64); }
        if disp.bytecode {
            fns[10] = Some(pagina + ponte_nativas::OFF_GSB as u64);
            fns[11] = Some(pagina + perfil.ponte.off_gsc_dispatch() as u64);
        }
        if disp.ponte_pushlstring { fns[nativas::IDX_GNM] = Some(pagina + ponte_nativas::OFF_GNM as u64); }
        if disp.namecall_direto { fns[nativas::IDX_UDCLEAR] = Some(pagina + perfil.ponte.off_udclear() as u64); }
        if disp.newlclosure {
            fns[nativas::IDX_HF] = Some(pagina + perfil.ponte.off_hf() as u64);
            fns[nativas::IDX_RF] = Some(pagina + perfil.ponte.off_rf() as u64);
            fns[nativas::IDX_GETPROTO] = Some(pagina + ponte_nativas::OFF_GETPROTO as u64);
        }
        if self.anchors.lua_pushcclosurek.is_some() && self.anchors.lua_pcall.is_some() && self.anchors.lua_d_throw.is_some() {
            fns[nativas::IDX_NCC] = Some(pagina + ponte_nativas::OFF_NCC_WRAP as u64);
        }
        if disp.ponte_pushlstring && self.anchors.find_property_descriptor.is_some() && self.anchors.push_property.is_some() && self.anchors.operator_delete.is_some() {
            fns[nativas::IDX_GHP] = Some(pagina + ponte_nativas::OFF_GHP as u64);
        }
        if self.anchors.off_registry.is_some() {
            fns[nativas::IDX_GETREG] = Some(pagina + ponte_nativas::OFF_GETREG as u64);
        }
        // getconnections/setslot no layout 2748: código portado com os
        // deslocamentos de `lua_State` provados; os campos de estrutura do
        // motor são os mesmos do 3222 até a validação ao vivo dizer o contrário.
        if perfil.ponte == ponte_nativas::Layout::P2748 && self.anchors.off_registry.is_some() {
            fns[nativas::IDX_GETCONNS] = Some(pagina + ponte_nativas::OFF_GETCONNS as u64);
            if std::env::var("LUARIA_PROBE").is_ok() {
                fns[nativas::IDX_SETSLOT] = Some(pagina + ponte_nativas::OFF_PROBE as u64);
                log.push(format!("probe: page={pagina:#x} probe={:#x}", pagina + ponte_nativas::OFF_PROBE as u64));
            } else {
                fns[nativas::IDX_SETSLOT] = Some(pagina + ponte_nativas::OFF_SETSLOT as u64);
            }
        }
        // Extensão 2748: nativas portadas para a região 0x2000.. da página.
        if perfil.ponte == ponte_nativas::Layout::P2748 {
            // Grava identidade+capabilities reais no bloco da thread (setthreadidentity).
            fns[nativas::IDX_SETID] = Some(pagina + ponte_nativas::OFF_EXT_SETID as u64);
            // HTTP_NC/IDX chamam o slot de `luaD_call`; sem a âncora não publica.
            if self.anchors.lua_d_call.is_some() {
                fns[nativas::IDX_HTTP_NC] = Some(pagina + ponte_nativas::OFF_EXT_HTTP_NC_WRAP as u64);
                fns[nativas::IDX_HTTP_IDX] = Some(pagina + ponte_nativas::OFF_EXT_HTTP_IDX_WRAP as u64);
            }
            if self.anchors.find_property_descriptor.is_some() {
                fns[nativas::IDX_SETSCRIPTABLE] = Some(pagina + ponte_nativas::OFF_EXT_SETSCRIPTABLE as u64);
            }
            fns[nativas::IDX_GETSTACK] = Some(pagina + ponte_nativas::OFF_EXT_GETSTACK as u64);
            fns[nativas::IDX_SETSTACK] = Some(pagina + ponte_nativas::OFF_EXT_SETSTACK as u64);
            fns[nativas::IDX_FIRECLICK] = Some(pagina + ponte_nativas::OFF_EXT_FIRECLICK as u64);
        }

        let mut fns_bytes = Vec::with_capacity(fns.len() * 8);
        for f in fns {
            fns_bytes.extend_from_slice(&f.unwrap_or(0).to_le_bytes());
        }
        let _ = self.alvo.escrever(regiao + 0x100, &fns_bytes);

        // Micro-helper empilhar_nativas(L, fns_ptr, qtd, pushcclosurek, pushnil) em regiao + 0x200
        let mut h = Vec::with_capacity(80);
        h.extend_from_slice(&[0x53, 0x41, 0x54, 0x41, 0x55, 0x41, 0x56, 0x41, 0x57]);
        h.extend_from_slice(&[0x48, 0x89, 0xFB, 0x49, 0x89, 0xF4, 0x49, 0x89, 0xD5, 0x49, 0x89, 0xCE, 0x4D, 0x89, 0xC7]);
        let loop_ini = h.len();
        h.extend_from_slice(&[0x4D, 0x85, 0xED]);
        let jz_done = h.len();
        h.extend_from_slice(&[0x74, 0x00]);
        h.extend_from_slice(&[0x49, 0x8B, 0x34, 0x24, 0x48, 0x85, 0xF6]);
        let jz_nil = h.len();
        h.extend_from_slice(&[0x74, 0x00]);
        h.extend_from_slice(&[0x48, 0x89, 0xDF, 0x31, 0xD2, 0x31, 0xC9, 0x45, 0x31, 0xC0, 0x41, 0xFF, 0xD6]);
        let jmp_next = h.len();
        h.extend_from_slice(&[0xEB, 0x00]);
        let nil_ini = h.len();
        h[jz_nil + 1] = (nil_ini - (jz_nil + 2)) as u8;
        h.extend_from_slice(&[0x48, 0x89, 0xDF, 0x41, 0xFF, 0xD7]);
        let next_ini = h.len();
        h[jmp_next + 1] = (next_ini - (jmp_next + 2)) as u8;
        h.extend_from_slice(&[0x49, 0x83, 0xC4, 0x08, 0x49, 0xFF, 0xCD]);
        let jmp_back = h.len();
        let rel = (loop_ini as isize) - ((jmp_back + 2) as isize);
        h.extend_from_slice(&[0xEB, rel as i8 as u8]);
        let done_ini = h.len();
        h[jz_done + 1] = (done_ini - (jz_done + 2)) as u8;
        h.extend_from_slice(&[0x31, 0xC0, 0x41, 0x5F, 0x41, 0x5E, 0x41, 0x5D, 0x41, 0x5C, 0x5B, 0xC3]);

        let _ = self.alvo.escrever(regiao + 0x200, &h);
        let pushccl_addr = base + perfil.pushcclosurek.va;
        let pushnil_addr = base + perfil.pushnil.va;
        if let Err(e) = hook.executar_chamada6(
            &self.alvo,
            regiao + 0x200,
            [l_exec, regiao + 0x100, nativas::QTD, pushccl_addr, pushnil_addr, 0],
            timeout,
        ) {
            log.push(format!("sober natives push failed: {e}"));
            return 0;
        }
        let ativas = fns.iter().filter(|f| f.is_some()).count();
        let faltando: Vec<usize> = (0..nativas::QTD as usize).filter(|&i| fns[i].is_none()).collect();
        if faltando.is_empty() {
            log.push(format!("sober natives: {ativas}/{} enabled ({})", nativas::QTD, perfil.nome));
        } else {
            log.push(format!(
                "sober natives: {ativas}/{} enabled ({}) missing={faltando:?}",
                nativas::QTD,
                perfil.nome
            ));
        }
        nativas::QTD
    }

    fn ler_erro_pilha(&self, l: u64) -> Option<String> {
        let top = self.alvo.u64_em(l + self.layout().top).ok()?;
        if top < 0x10000 {
            return None;
        }
        let ts = self.alvo.u64_em(top - 16).ok()?;
        self.ler_tstring(ts)
    }

    fn delegar_sober_cli(&self, codigo: &str, log: &mut Vec<String>) -> Result<(), ErroMotor> {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let cli = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("metamethod-cli")))
            .filter(|p| p.is_file())
            .or_else(|| {
                crate::process::home_usuario()
                    .map(|h| h.join(".cache/metamethod-target/release/metamethod-cli"))
                    .filter(|p| p.is_file())
            })
            .ok_or_else(|| ErroMotor::Io("metamethod-cli binary not found for Sober delegation".into()))?;

        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let arq = std::env::temp_dir().join(format!("luaria-sober-{}-{seq}.lua", std::process::id()));
        std::fs::write(&arq, codigo).map_err(|e| ErroMotor::Io(e.to_string()))?;
        let mut cmd = std::process::Command::new("sudo");
        cmd.arg("-n").arg(&cli).arg("exec").arg(&arq).arg(format!("--pid={}", self.pid));
        // A ponte roda no filho elevado (é ele quem abre /proc/<pid>/mem). Sem
        // `--ficar` ele sai ocioso e o pedido HTTP em voo ficaria sem pulso.
        if std::env::var("LUARIA_PONTE_FICAR").is_ok() {
            cmd.arg("--ficar");
        }
        let out = cmd.output();
        let _ = std::fs::remove_file(&arq);
        self.delegou.set(true);

        let out = out.map_err(|e| ErroMotor::Io(format!("sudo metamethod-cli: {e}")))?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        for line in stdout.lines() {
            if let Some(msg) = line.strip_prefix("[exec] ") {
                if msg != "ok" {
                    log.push(msg.to_string());
                }
            }
        }
        if out.status.success() {
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let msg = if stderr.is_empty() {
                stdout.lines().last().unwrap_or("metamethod-cli failed").to_string()
            } else {
                stderr
            };
            Err(ErroMotor::Io(msg))
        }
    }

    /// Confere o prólogo antes de chamar um endereço medido por payload: se o
    /// payload mudou, falha alto em vez de matar o cliente.
    fn conferir_prologo(&self, offset: u64, esperado: &[u8]) -> Result<(), ErroMotor> {
        let b = self
            .alvo
            .bytes(self.alvo.base + offset, esperado.len())
            .map_err(|e| ErroMotor::Io(e.to_string()))?;
        if b != esperado {
            return Err(ErroMotor::Io(format!(
                "prologue at +{offset:#x} does not match ({}), address measured in another payload",
                hex(&b)
            )));
        }
        Ok(())
    }

    /// A closure que o load empurrou: exatamente uma TValue acima do topo antigo,
    /// com tt de função (8, medido em runtime — fica em +0xc).
    /// Aponta os Protos do chunk para a máscara de capabilities da página do stub.
    ///
    /// O check de capability é `caps_da_thread & *[proto+0x40]`: o campo é um
    /// **ponteiro** para a máscara. O parser deixa nulo em todos os Protos que
    /// cria para o nosso chunk, e a máscara padrão do cliente é 0 — daí toda
    /// operação privilegiada negar mesmo com a thread elevada. Cada Proto tem o
    /// seu campo, e o check usa o Proto da função em execução (o mais próximo na
    /// pilha), então a árvore inteira precisa apontar para a máscara de uns.
    ///
    /// Só toca em Proto cuja identidade confere (código legível e fonte
    /// `=luaria`) e cujo campo ainda é nulo: payload/layout diferente vira
    /// contagem de "fora do chunk" no log, nunca escrita solta.
    fn apontar_mascara_proto(&self, f: u64, stub: u64, log: &mut Vec<String>) -> Result<(), ErroMotor> {
        let cl = self.alvo.u64_em(f).unwrap_or(0);
        if cl < 0x1000 {
            log.push("proto.caps: closure unreadable; proto mask not set".into());
            return Ok(());
        }
        let raiz = self.alvo.u64_em(cl + 0x18).unwrap_or(0);
        if raiz < 0x1000 {
            log.push("proto.caps: proto unreadable; proto mask not set".into());
            return Ok(());
        }
        let (off_code, off_source, off_caps, off_filhos, off_sizep) = if self.eh_2748() {
            (0x78usize, 0x40usize, 0x28usize, 0x10usize, 0xB4usize)
        } else if self.layout().top == 0x60 {
            (0x68usize, 0x58usize, 0x80usize, 0x50usize, 0xa0usize)
        } else {
            (0x28usize, 0x30usize, 0x40usize, 0x48usize, 0xa0usize)
        };
        let mascara = stub + OFF_CAPS_OBJ;
        self.alvo
            .escrever(mascara, &u64::MAX.to_le_bytes())
            .map_err(|e| ErroMotor::Io(format!("caps mask at {mascara:#x}: {e}")))?;
        let le_u64 = |buf: &[u8], off: usize| -> u64 {
            u64::from_le_bytes(buf[off..off + 8].try_into().unwrap())
        };
        let le_u32 = |buf: &[u8], off: usize| -> u32 {
            u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
        };
        let mut pendentes = vec![raiz];
        let mut vistos = std::collections::HashSet::with_capacity(256);
        let mut src_luaria: Option<u64> = None;
        let mut apontados = 0u32;
        let mut ignorados = 0u32;
        while let Some(p) = pendentes.pop() {
            if p < 0x1000 || !vistos.insert(p) {
                continue;
            }
            if vistos.len() > 20_000 {
                break;
            }
            let Ok(hdr) = self.alvo.bytes(p, off_sizep + 4) else {
                ignorados += 1;
                continue;
            };
            let code = le_u64(&hdr, off_code);
            if code < 0x1000 {
                ignorados += 1;
                continue;
            }
            let src = le_u64(&hdr, off_source);
            let eh_luaria = if src <= 0x1000 {
                false
            } else if Some(src) == src_luaria {
                true
            } else if self.ler_tstring(src).as_deref() == Some("=luaria") {
                src_luaria = Some(src);
                true
            } else {
                false
            };
            if !eh_luaria {
                ignorados += 1;
                continue;
            }
            if le_u64(&hdr, off_caps) == 0 {
                self.alvo
                    .escrever(p + off_caps as u64, &mascara.to_le_bytes())
                    .map_err(|e| ErroMotor::Io(format!("proto caps at {p:#x}: {e}")))?;
                apontados += 1;
            }
            let sizep = le_u32(&hdr, off_sizep);
            let filhos = le_u64(&hdr, off_filhos);
            if sizep > 0 && sizep < 100_000 && filhos > 0x1000 {
                if let Ok(buf) = self.alvo.bytes(filhos, sizep as usize * 8) {
                    for chunk in buf.chunks_exact(8) {
                        let c = u64::from_le_bytes(chunk.try_into().unwrap());
                        if c > 0x1000 {
                            pendentes.push(c);
                        }
                    }
                }
            }
        }
        log.push(format!(
            "proto.caps: {apontados} proto(s) -> mask {mascara:#x} ({} lidos, {ignorados} fora do chunk)",
            vistos.len()
        ));
        Ok(())
    }

    fn closure_no_topo(&self, l: u64, top_antes: u64, log: &mut Vec<String>) -> Option<u64> {
        let top = self.alvo.u64_em(l + self.layout().top).ok()?;
        log.push(format!("top after load: {top:#x} (before {top_antes:#x})"));
        if top != top_antes + 16 {
            log.push(format!("delta inesperado: {} slots", (top as i64 - top_antes as i64) / 16));
            return None;
        }
        let cand = top - 16;
        let tt = self.alvo.u32_em(cand + OFF_TT).ok()?;
        log.push(format!("TValue at {cand:#x}: value {:#x} tt={tt}", self.alvo.u64_em(cand).unwrap_or(0)));
        (tt == TT_FUNCAO).then_some(cand)
    }

    /// Lê uma `TString` de Lua (tt 6 no build medido): len em +0x14, dados em +0x18.
    fn ler_tstring(&self, ptr: u64) -> Option<String> {
        let len = self.alvo.u32_em(ptr + 0x14).ok()? as usize;
        if len == 0 || len > 4096 {
            return None;
        }
        let bytes = self.alvo.bytes(ptr + 0x18, len).ok()?;
        Some(String::from_utf8_lossy(&bytes).to_string())
    }

    /// A thread parada *dentro do laço de pausa* do stub. É a única que executa
    /// o bloco de spin (as demais saem na primeira checagem e pulam para `SPIN_FIM`), então
    /// é ela que segura os registradores da chamada freada.
    fn thread_em_pausa(&self, tids: &[i32], stub: u64) -> Option<i32> {
        for tid in tids {
            let Some(r) = regs_completos(*tid) else { continue };
            let Some(off) = r[16].checked_sub(stub) else { continue };
            if (crate::hook::SPIN_INICIO..crate::hook::SPIN_FIM).contains(&off) {
                return Some(*tid);
            }
        }
        None
    }
}

fn regs_completos(tid: i32) -> Option<[u64; 27]> {
    #[repr(C)]
    struct R {
        v: [u64; 27],
    }
    extern "C" {
        fn ptrace(req: i32, pid: i32, addr: *mut u8, data: *mut u8) -> i64;
    }
    let mut r = R { v: [0; 27] };
    let rc = unsafe { ptrace(12, tid, std::ptr::null_mut(), &mut r as *mut R as *mut u8) };
    (rc == 0).then_some(r.v)
}

fn regs_de(tid: i32) -> Result<(u64, u64), ()> {
    #[repr(C)]
    struct R {
        v: [u64; 27],
    }
    extern "C" {
        fn ptrace(req: i32, pid: i32, addr: *mut u8, data: *mut u8) -> i64;
    }
    let mut r = R { v: [0; 27] };
    unsafe {
        if ptrace(12, tid, std::ptr::null_mut(), &mut r as *mut R as *mut u8) != 0 {
            return Err(());
        }
    }
    Ok((r.v[16], r.v[19]))
}

const PROT_RW: u64 = 3;
const PROT_RWX: u64 = 7;

/// Cabeçalho do anel (MAGIC + VERSAO), o que o jogo confere antes de usar o anel.
fn cabecalho_anel() -> [u8; 12] {
    let mut c = [0u8; 12];
    c[..8].copy_from_slice(ponte_layout::MAGIC);
    c[8..].copy_from_slice(&ponte_layout::VERSAO.to_le_bytes());
    c
}

/// Os parâmetros nativos ficam na MESMA linha do `function(` e o `, ...)` na do `end`,
/// senão `linha_do_usuario()` desloca. Args vêm de chamar_closure (empilhar_nativas).
fn embrulhar(corpo: &str) -> String {
    format!(
        "local __luaria_n = {{ ... }}; local __luaria_co = coroutine.create(function(__luaria_t, ...) local __n_grm, __n_srm, __n_sro, __n_gk, __n_gu, __n_gg, __n_pe, __n_pr, __n_sk, __n_su, __n_gsb, __n_gsc, __n_el, __n_gnm, __n_udc, __n_hf, __n_rf, __n_ncc, __n_ghp, __n_getreg, __n_gp, __n_http_nc, __n_http_idx, __n_ss, __n_gs, __n_gsk, __n_conns, __n_setslot, __n_fireclick, __n_setid, __n_cloneref, __n_gcbv, __n_reqbypass = table.unpack(__luaria_t, 1, 33) if __n_el then __n_el() end coroutine.yield() local __ok, __err = pcall(function(...) if task and task.synchronize then pcall(task.synchronize) end if __n_el then __n_el() end\n{corpo}\nend, ...) if not __ok then print(\"LUARIA_ERRO \" .. tostring(__err)) end end); coroutine.resume(__luaria_co, __luaria_n); if task and task.defer then task.defer(__luaria_co) elseif task and task.spawn then task.spawn(__luaria_co) else local __ok, __err = coroutine.resume(__luaria_co) if not __ok then print(\"LUARIA_ERRO \" .. tostring(__err)) end end\n"
    )
}

/// Compila Luau para o mapa de opcodes do payload ativo (usado pela ponte em runtime).
pub fn compilar_para_cliente(fonte: &str) -> Result<Vec<u8>, String> {
    use std::sync::OnceLock;
    static MAPA: OnceLock<Result<crate::opcodes::Mapa, String>> = OnceLock::new();
    let mapa = MAPA.get_or_init(|| {
        let caminho = crate::payload_ativo()
            .ok_or_else(|| "active payload not found".to_string())?;
        let elf = Elf::open(&caminho).map_err(|e| e.to_string())?;
        let tabela = XrefTable::build(&elf);
        let indice = crate::eh_frame::Indice::novo(&elf);
        let anchors = crate::vm::resolve_com(&elf, &tabela);
        let tabelas = crate::opcodes::achar_tabelas_luau(&elf)
            .map_err(|e| format!("scramble tables: {e}"))?;
        let wire = carga_em_wire(&elf, &tabela, &indice, &anchors, &tabelas);
        let mapa = crate::opcodes::Mapa::das_tabelas(&elf, &tabelas)
            .map_err(|e| format!("opcode map: {e}"))?;
        Ok(mapa.para_carga(wire))
    });
    let mapa = mapa.as_ref().map_err(Clone::clone)?;
    let b = compilar(fonte)?;
    crate::opcodes::remapear(&b, mapa).map_err(|e| format!("remapeamento: {e}"))
}

/// Nível de otimização do chunk: a diretiva `--!optimize N` na **primeira**
/// linha vence o padrão (`LUARIA_LUAU_O`, 0) — é o que `loadstring` respeita
/// quando o código pede outro nível (`debug.info` observa a diferença).
fn nivel_de_otimizacao(fonte: &str) -> String {
    if let Some(primeira) = fonte.lines().next() {
        let linha = primeira.trim();
        if let Some(resto) = linha.strip_prefix("--!") {
            let resto = resto.trim();
            if let Some(valor) = resto.strip_prefix("optimize") {
                if let Some(n) = valor.trim().chars().next() {
                    if n.is_ascii_digit() {
                        return n.to_string();
                    }
                }
            }
        }
    }
    std::env::var("LUARIA_LUAU_O").unwrap_or_else(|_| "0".into())
}

/// Compila o chunk para bytecode Luau (o caminho que o motor do jogo usa).
///
/// O binário vem de `LUARIA_LUAU_COMPILE`, de `~/.cache/metamethod/luau-compile`, de
/// `tools/luau-compile` ou do PATH — nesta ordem. Precisa ser da **mesma release
/// do Luau** que a VM do cliente (release/735): o enum de opcodes muda entre
/// releases e só o mapa por nome sobrevive, então o compilador tem que falar a
/// mesma língua. `tools/luau.sh` monta esse binário.
/// Troca `game:GetService("RunService")` pelo RunService falso (`__luaria_rs`).
///
/// Neste cliente `Heartbeat` corre mas `RenderStepped`/`PostSimulation`/... nunca
/// disparam, então qualquer `RenderStepped:Wait()` do script travaria para
/// sempre (era o que impedia o Dex++ de subir e falhava quatro checagens de
/// sinal). O substituto é uma tabela Lua publicada pelo prelude que bombardeia
/// os sinais de quadro com o Heartbeat real; a troca é textual e fica na mesma
/// linha, então a numeração de linhas dos erros não muda.
pub fn reescrever_run_service(fonte: &str) -> std::borrow::Cow<'_, str> {
    // Substituições feitas no TEXTO antes de compilar. Todas mantêm a mesma
    // linha, então os números de linha dos erros não mudam.
    //
    // * `RunService`: ver o comentário acima (`__luaria_rs`).
    // * métodos `HttpGet`/`HttpGetAsync`: o DataModel deste cliente não tem
    //   esses membros (`HttpGet is not a valid member of DataModel`), mas o
    //   Dex++ baixa o API dump e módulos com eles. `__luaria_http` é o
    //   `request` do executor, que já roda no host.
    const ALVOS: [(&str, &str); 2] = [
        ("game:GetService(\"RunService\")", "__luaria_rs()"),
        ("game:GetService('RunService')", "__luaria_rs()"),
    ];
    let mut texto = std::borrow::Cow::Borrowed(fonte);
    for (alvo, novo) in ALVOS {
        if texto.contains(alvo) {
            texto = std::borrow::Cow::Owned(texto.replace(alvo, novo));
        }
    }
    texto
}

pub fn compilar(fonte: &str) -> Result<Vec<u8>, String> {
    let fonte = reescrever_run_service(fonte);
    let fonte = fonte.as_ref();
    let exe = match std::env::var("LUARIA_LUAU_COMPILE") {
        Ok(p) => PathBuf::from(p),
        Err(_) => {
            let cache = crate::process::home_usuario()
                .map(|h| h.join(".cache/metamethod/luau-compile"))
                .unwrap_or_default();
            let local = PathBuf::from("tools/luau-compile");
            if cache.exists() {
                cache
            } else if local.exists() {
                local
            } else {
                PathBuf::from("luau-compile")
            }
        }
    };
    // Nome único por chamada: o prelude e o wrapper compilam em testes
    // paralelos do mesmo processo; com só o pid no nome eles apagavam o
    // arquivo um do outro ("Error opening /tmp/luaria-<pid>.lua").
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let arq = std::env::temp_dir().join(format!("luaria-{}-{seq}.lua", std::process::id()));
    std::fs::write(&arq, fonte).map_err(|e| format!("{exe:?}: {e}"))?;
    // -O0 de propósito: com -O1+ o compilador emite FASTCALL1 para builtins
    // (`type`, etc.) e a VM do cliente executa o builtin errado (medido:
    // `type(x) == "table"` vira "attempt to index nil with 'table'").
    // Os FFlags abaixo sobem a versão do bytecode (fastpcall=14, costmodel=12,
    // callfeedback=11). A VM do cliente é a release/735 mas o *formato* que ela
    // aceita é o do release base: emitir 9 evita LOP_FASTPCALL/LOP_CALLFB e o
    // caminho de tipos mais novo. Ajustável por LUARIA_FFLAGS.
    let fflags = std::env::var("LUARIA_FFLAGS").unwrap_or_else(|_| {
        "LuauCompileFastpcall=false,LuauEmitCallFeedback=false,LuauBytecodeCostModel=false,LuauCompileEmitVectorDouble=false"
            .to_string()
    });
    let nivel = nivel_de_otimizacao(fonte);
    if std::env::var("LUARIA_DEBUG_COMPILAR").is_ok() {
        let primeira = fonte.lines().next().unwrap_or("");
        eprintln!("[compilar] -O{nivel} primeira={:?} bytes={}", primeira, fonte.len());
    }
    let saida = std::process::Command::new(&exe)
        .args([
            "--binary",
            &format!("-O{}", nivel),
            // `-g2` guarda os nomes locais no bytecode: é o que
            // `getscriptbytecode`/`decompile` esperam achar (o Studio também
            // compila assim).
            "-g2",
            &format!("--fflags={fflags}"),
        ])
        .arg(&arq)
        .output()
        .map_err(|e| format!("{exe:?}: {e}"))?;
    let _ = std::fs::remove_file(&arq);
    if !saida.status.success() {
        // `luau-compile` imprime `Warning: unrecognized flag ...` no stderr
        // quando a build não conhece um FFlag nosso; isso não é o erro do
        // script e, sem filtrar, `loadstring` devolvia o aviso no lugar da
        // mensagem de sintaxe (o sUNC/Myriad comparam essa mensagem).
        let bruto = String::from_utf8_lossy(&saida.stderr);
        let util: Vec<&str> = bruto
            .lines()
            .filter(|l| !l.trim_start().starts_with("Warning:"))
            .collect();
        let limpo = util.join("\n");
        let msg = if limpo.trim().is_empty() { bruto.trim().to_string() } else { limpo.trim().to_string() };
        return Err(msg);
    }
    if saida.stdout.is_empty() {
        return Err("compilador devolveu bytecode vazio".into());
    }
    Ok(saida.stdout)
}

#[cfg(test)]
mod testes {
    use super::*;

    #[test]
    fn identidade_padrao_e_lixo_desligam() {
        assert_eq!(identidade_de(None), 8);
        assert_eq!(identidade_de(Some("abc")), 0);
        assert_eq!(identidade_de(Some("-1")), 0);
        assert_eq!(identidade_de(Some(" 8 ")), 8);
        assert_eq!(identidade_de(Some("0")), 0);
    }

    /// O slot do objeto de capability não pode pisar nos slots que o stub usa.
    #[test]
    fn embrulho_nao_desloca_linha_do_usuario() {
        let corpo = format!(
            "local __luaria_arquivos = {{}}\n{}\n{}__USUARIO__",
            crate::prelude::completo(),
            crate::prelude::ponte_globais("x")
        );
        let fonte = embrulhar(&corpo);
        assert!(fonte.contains("function(__luaria_t, ...) local __n_grm, __n_srm, __n_sro, __n_gk, __n_gu, __n_gg, __n_pe, __n_pr, __n_sk, __n_su, __n_gsb, __n_gsc, __n_el, __n_gnm, __n_udc, __n_hf, __n_rf, __n_ncc, __n_ghp, __n_getreg, __n_gp, __n_http_nc, __n_http_idx, __n_ss, __n_gs, __n_gsk, __n_conns, __n_setslot, __n_fireclick, __n_setid, __n_cloneref, __n_gcbv, __n_reqbypass = table.unpack(__luaria_t, 1, 33)"));
        let linha = fonte.lines().position(|l| l.contains("__USUARIO__")).unwrap() + 1;
        assert_eq!(linha, linha_do_usuario());
    }

    #[test]
    fn embrulho_compila() {
        match compilar(&embrulhar("print(__n_grm, ...)")) {
            Err(e) if e.contains("os error 2") => eprintln!("luau-compile indisponível"),
            r => assert!(r.is_ok(), "{r:?}"),
        }
    }

    #[test]
    fn slot_de_caps_livre_no_stub() {
        use crate::hook::{OFF_ARGS, OFF_RETVAL};
        assert!(OFF_CAPS_OBJ >= OFF_RETVAL + 8 && OFF_CAPS_OBJ + 8 <= OFF_ARGS);
        assert!(OFF_REGIAO >= OFF_CAPS_OBJ + 8 && OFF_REGIAO + 8 <= OFF_ARGS);
        assert!(OFF_PONTE_PAGINA >= OFF_REGIAO + 8 && OFF_PONTE_ANEL + 8 <= OFF_NOME);
        // o elevador mora na faixa livre antes de OFF_CATCHER
        assert!(nativas::OFF_ELEVAR >= 0x120);
        assert!(nativas::OFF_ELEVAR + nativas::TAM_ELEVAR as u64 <= crate::hook::OFF_CATCHER);
    }

    /// O prelude entra em todo chunk: se ele não compilar ou o parser de protos
    /// não der conta das funções aninhadas dele, nada roda.
    #[test]
    fn prelude_compila_e_parseia() {
        let fonte = format!(
            "local __luaria_arquivos = {{}}\n{}\n{}print(\"ok\")",
            crate::prelude::completo(),
            crate::prelude::ponte_globais("Settings = 1 print(Key)")
        );
        let b = match compilar(&fonte) {
            Ok(b) => b,
            // só pula sem o binário; erro de sintaxe no prelude tem que falhar
            Err(e) if e.contains("os error 2") => {
                eprintln!("luau-compile indisponível neste ambiente: {e}");
                return;
            }
            Err(e) => panic!("prelude não compila: {e}"),
        };
        // folga para o script do usuário e o instantâneo de arquivos na região de 2 MB
        assert!(b.len() < 400 * 1024, "bytecode do prelude = {} bytes", b.len());
        let code = crate::opcodes::code_section(&b, 0).expect("parser não achou o proto principal");
        assert!(!code.is_empty());
    }
}

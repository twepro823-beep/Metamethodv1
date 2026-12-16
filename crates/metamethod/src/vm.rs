//! Resolução das âncoras da VM Luau dentro do payload.
//!
//! Nada aqui é offset fixo. O método:
//!   1. string única em `.rodata` -> xref -> função que a usa;
//!   2. `lua_resume` sai da string "cannot resume dead coroutine";
//!   3. `luau_load` sai do **wrapper** que formata o erro de versão de bytecode:
//!      o wrapper chama `luau_load(L, nome, dados, tam, env)`;
//!   4. `luaG_typeerror` sai da string "attempt to index %s with '%s'".
//!
//! Descoberta: a função que referencia a string de
//! "bytecode type version mismatch" NÃO é o carregador — é um formatador de
//! mensagem que recebe um descritor. O carregador é o alvo da chamada de 5
//! argumentos dentro dele.

use std::collections::BTreeMap;

use crate::elf::Elf;
use crate::xref::XrefTable;
use crate::scan;

#[derive(Debug, Default, Clone)]
pub struct Anchors {
    pub luau_load: Option<u64>,
    pub luau_load_wrapper: Option<u64>,
    /// Layout novo: `luau_load(L, nome, dados, tam, env)` monta um LoadContext e
    /// chama `loadsafe` por ponteiro; é o `loadsafe` que aplica o `remap` dos
    /// opcodes. Falso no layout antigo, em que o wrapper externo já entrega o
    /// bytecode no mapa de memória.
    pub luau_load_moderno: bool,
    pub lua_g_typeerror: Option<u64>,
    pub lua_resume: Option<u64>,
    pub lua_d_call: Option<u64>,
    /// `lua_pushcclosurek` do payload ativo, achado pelo prólogo de 32 bytes
    /// (único no arquivo nos dois builds medidos). Precisa ser dinâmico: é o
    /// mínimo para criar qualquer closure C, e no 3222 ele mudou de endereço
    /// em relação ao build em que as nativas foram medidas.
    pub lua_pushcclosurek: Option<u64>,
    pub lua_pcall: Option<u64>,
    pub lua_d_throw: Option<u64>,
    pub push_property: Option<u64>,
    pub find_property_descriptor: Option<u64>,
    pub operator_delete: Option<u64>,
    pub off_registry: Option<u64>,
    /// funções da biblioteca base que conseguimos nomear (informativo)
    pub base_lib: BTreeMap<String, u64>,
}

const STR_LOAD: &str = "%s: bytecode type version mismatch (expected [%d..%d], got %d)";
const STR_TYPEERROR: &str = "attempt to index %s with '%s'";
const STR_RESUME: &str = "cannot resume dead coroutine";

pub fn resolve(elf: &Elf) -> Anchors {
    let tabela = XrefTable::build(elf);
    resolve_com(elf, &tabela)
}

pub fn resolve_com(elf: &Elf, tabela: &XrefTable) -> Anchors {
    let mut a = Anchors::default();

    // --- âncoras por string + xref ------------------------------------------
    a.lua_g_typeerror = por_string(elf, tabela, STR_TYPEERROR);
    a.lua_resume = por_string(elf, tabela, STR_RESUME);

    // --- luau_load: wrapper -> chamada de 5 argumentos ----------------------
    if let Some((load, wrapper, moderno)) = resolve_luau_load_ex(elf, tabela) {
        a.luau_load = Some(load);
        a.luau_load_wrapper = Some(wrapper);
        a.luau_load_moderno = moderno;
    }

    a.lua_d_call = resolve_lua_d_call(elf, tabela);
    a.lua_pushcclosurek = resolve_pushcclosurek(elf);
    a.lua_pcall = resolve_lua_pcall(elf);
    a.lua_d_throw = a.lua_d_call.and_then(|dc| resolve_lua_d_throw(elf, dc));
    a.push_property = resolve_push_property(elf, tabela);
    a.find_property_descriptor = resolve_find_property_descriptor(elf, tabela);
    a.operator_delete = a.push_property.and_then(|pp| resolve_operator_delete(elf, pp));
    a.off_registry = resolve_off_registry(elf);

    a
}

fn resolve_off_registry(elf: &Elf) -> Option<u64> {
    // `cmp esi, -10000 (0xffffd8f0); jne rel8; mov eax, <off_registry>` in `index2addr`
    const PAT: [u8; 6] = [0x81, 0xfe, 0xf0, 0xd8, 0xff, 0xff];
    for (ini, fim) in elf.exec_ranges() {
        let Some(bytes) = elf.bytes_at(ini, (fim - ini) as usize) else { continue };
        for i in 0..bytes.len().saturating_sub(13) {
            if bytes[i..i + 6] == PAT && bytes[i + 6] == 0x75 && bytes[i + 8] == 0xb8 {
                let off = u32::from_le_bytes(bytes[i + 9..i + 13].try_into().ok()?) as u64;
                if (0x100..=0x2000).contains(&off) {
                    return Some(off);
                }
            }
        }
    }
    None
}

fn resolve_push_property(elf: &Elf, tabela: &XrefTable) -> Option<u64> {
    let va = scan::find_cstr(elf, "Unable to get property %s, type %s").first().copied()?;
    let eh = crate::eh_frame::Indice::novo(elf);
    for r in tabela.referencias(va) {
        if let Some(f) = eh.inicio(r) {
            return Some(f);
        }
    }
    None
}

fn resolve_find_property_descriptor(elf: &Elf, tabela: &XrefTable) -> Option<u64> {
    for va in scan::find_cstr(elf, "GetPropertyValue") {
        for r in tabela.referencias(va) {
        let Some(body) = elf.bytes_at(r, 0x80) else { continue };
        for i in 0..body.len().saturating_sub(7) {
            if body[i..i + 3] == [0x48, 0x8d, 0x05] {
                let rel = i32::from_le_bytes(body[i + 3..i + 7].try_into().ok()?) as i64;
                let target = (r as i64 + i as i64 + 7 + rel) as u64;
                if elf.in_exec(target) {
                    // `target` is UGCValidationService::GetPropertyValue; find `mov edi, 0x200` + `call`
                    let Some(fn_body) = elf.bytes_at(target, 0x80) else { continue };
                    if let Some(p) = fn_body
                        .windows(5)
                        .position(|w| w[0] == 0xbf && matches!(w[1], 0x00 | 0x08) && w[2..] == [0x02, 0x00, 0x00])
                    {
                        for j in p + 5..(p + 0x20).min(fn_body.len().saturating_sub(5)) {
                            if fn_body[j] == 0xe8 {
                                let crel = i32::from_le_bytes(fn_body[j + 1..j + 5].try_into().ok()?) as i64;
                                return Some((target as i64 + j as i64 + 5 + crel) as u64);
                            }
                        }
                    }
                }
            }
        }
    }
    }
    None
}

fn resolve_operator_delete(elf: &Elf, push_property: u64) -> Option<u64> {
    // Inside `push_property` string case:
    //   test byte ptr [rbp - disp32], 1   (f6 85 ?? ?? ff ff 01)
    //   je   rel32                        (0f 84 ?? ?? ?? ??)
    //   mov  rdi, [rbp - disp32]          (48 8b bd ?? ?? ff ??)
    //   call operator_delete              (e8 rel32)
    let body = elf.bytes_at(push_property, 0xf00)?;
    for i in 0..body.len().saturating_sub(25) {
        if body[i] == 0xf6
            && body[i + 1] == 0x85
            && body[i + 4] == 0xff
            && body[i + 5] == 0xff
            && body[i + 6] == 0x01
            && body[i + 7] == 0x0f
            && body[i + 8] == 0x84
            && body[i + 13] == 0x48
            && body[i + 14] == 0x8b
            && body[i + 15] == 0xbd
            && body[i + 18] == 0xff
            && body[i + 19] == 0xff
            && body[i + 20] == 0xe8
        {
            let rel = i32::from_le_bytes(body[i + 21..i + 25].try_into().ok()?) as i64;
            return Some((push_property as i64 + i as i64 + 25 + rel) as u64);
        }
    }
    None
}

pub fn resolve_lua_pcall(elf: &Elf) -> Option<u64> {
    // `not esi; movsxd rcx, esi; shl rcx, 4` dentro de `luaB_pcall`; segue o
    // `call luaD_pcall` logo após `xor r8d, r8d` + `mov rdi, rbx`.
    const PAT: &[u8] = &[0xf7, 0xd6, 0x48, 0x63, 0xce, 0x48, 0xc1, 0xe1, 0x04];
    const CALL_PAT: &[u8] = &[0x48, 0x89, 0xdf, 0xe8];
    let achados = scan::find_all(&elf.data, PAT);
    let [off] = achados.as_slice() else {
        return None;
    };
    let fim = (*off + 0x80).min(elf.data.len());
    let pos = elf.data[*off..fim]
        .windows(CALL_PAT.len())
        .position(|w| w == CALL_PAT)?;
    let rel = i32::from_le_bytes(elf.data[*off + pos + 4..*off + pos + 8].try_into().ok()?) as i64;
    let va_instr = elf.off_to_va((*off + pos + 3) as u64)?;
    Some((va_instr as i64 + 5 + rel) as u64)
}

pub fn resolve_lua_d_throw(elf: &Elf, lua_d_call: u64) -> Option<u64> {
    let body = elf.bytes_at(lua_d_call, 0x40)?;
    let call_idx = body.iter().position(|&b| b == 0xe8)?;
    let rel = i32::from_le_bytes(body.get(call_idx + 1..call_idx + 5)?.try_into().ok()?) as i64;
    let helper = (lua_d_call as i64 + call_idx as i64 + 5 + rel) as u64;
    let hbody = elf.bytes_at(helper, 0x40)?;
    const PAT: &[u8] = &[0xbe, 0x05, 0x00, 0x00, 0x00, 0xe8];
    let pos = hbody.windows(PAT.len()).position(|w| w == PAT)?;
    let trel = i32::from_le_bytes(hbody.get(pos + 6..pos + 10)?.try_into().ok()?) as i64;
    Some((helper as i64 + pos as i64 + 10 + trel) as u64)
}

/// Acha o `lua_pushcclosurek` pelo prólogo. Não entra endereço de build
/// anterior: o prólogo é o que identifica a função, e o VA vem do arquivo ativo.
/// Exige ocorrência única — duas cópias com o mesmo prólogo tornam o candidato
/// ambíguo, e aí é melhor desligar as nativas do que chamar a errada.
pub fn resolve_pushcclosurek(elf: &Elf) -> Option<u64> {
    let prologos = [
        &crate::nativas::LUA_PUSHCCLOSUREK_2746.prologo,
        &crate::nativas::LUA_PUSHCCLOSUREK_3222.prologo,
        &crate::nativas::LUA_PUSHCCLOSUREK.prologo,
    ];
    for p in prologos {
        let mut achados: Vec<u64> = scan::find_all(&elf.data, p)
            .into_iter()
            .filter_map(|off| elf.off_to_va(off as u64))
            .collect();
        achados.sort_unstable();
        achados.dedup();
        if let [unico] = achados.as_slice() {
            return Some(*unico);
        }
    }
    None
}

/// `luaD_call` incrementa `L->nCcalls` (u16) e compara com 200
/// (`LUAI_MAXCCALLS`). O deslocamento de `nCcalls` muda a cada build, então:
/// primeiro tenta os layouts já medidos; se nenhum casar, procura o mesmo
/// incremento com qualquer deslocamento e escolhe a função mais referenciada
/// (o `luaD_call` é o ponto de chamada central da VM).
pub fn resolve_lua_d_call(elf: &Elf, tabela: &XrefTable) -> Option<u64> {
    const PADROES: [[u8; 9]; 3] = [
        [0x8B, 0x47, 0x58, 0xFF, 0xC0, 0x66, 0x89, 0x47, 0x58],
        [0x8B, 0x47, 0x38, 0xFF, 0xC0, 0x66, 0x89, 0x47, 0x38],
        [0x8B, 0x47, 0x30, 0xFF, 0xC0, 0x66, 0x89, 0x47, 0x30],
    ];
    let idx = crate::eh_frame::Indice::novo(elf);
    for padrao in &PADROES {
        for hit in scan::find_all(&elf.data, padrao) {
            if let Some(va) = elf.off_to_va(hit as u64) {
                if let Some(f) = idx.inicio(va) {
                    return Some(f);
                }
            }
        }
    }

    // Fallback genérico: `8B 47 d FF C0 66 89 47 d`, com o mesmo d dos dois lados.
    let d = &elf.data;
    let mut funcoes: BTreeMap<u64, usize> = BTreeMap::new();
    for i in 0..d.len().saturating_sub(9) {
        if d[i] == 0x8B
            && d[i + 1] == 0x47
            && d[i + 3] == 0xFF
            && d[i + 4] == 0xC0
            && d[i + 5] == 0x66
            && d[i + 6] == 0x89
            && d[i + 7] == 0x47
            && d[i + 2] == d[i + 8]
        {
            if let Some(va) = elf.off_to_va(i as u64) {
                if let Some(f) = idx.inicio(va) {
                    *funcoes.entry(f).or_insert(0) += 1;
                }
            }
        }
    }
    let mut ranque: Vec<(u64, usize)> = funcoes
        .into_iter()
        .map(|(f, _)| (f, tabela.referencias(f).len()))
        .collect();
    ranque.sort_by(|a, b| b.1.cmp(&a.1));
    match ranque.as_slice() {
        [(f, n), resto @ ..] if *n > 0 && resto.first().is_none_or(|(_, m)| n > m) => Some(*f),
        _ => None,
    }
}

fn por_string(elf: &Elf, tabela: &XrefTable, s: &str) -> Option<u64> {
    let va = scan::find_cstr(elf, s).first().copied()?;
    // fica com a função cujo xref está mais perto do início
    let mut melhor: Option<(u64, u64)> = None; // (distancia, inicio)
    for r in tabela.referencias(va) {
        if let Some(f) = scan::find_fn_start(elf, r) {
            let d = r.saturating_sub(f);
            if melhor.map(|(md, _)| d < md).unwrap_or(true) {
                melhor = Some((d, f));
            }
        }
    }
    melhor.map(|(_, f)| f)
}

/// Acha o `luau_load` real.
///
/// Dois layouts medidos:
///
/// * **antigo**: a função que formata o erro de versão de bytecode recebe um
///   descritor (`{nome, dados, tam, env}`) e chama `luau_load` com 5
///   argumentos. É esse chamado que interessa.
/// * **novo (3222)**: a função que formata o erro é o próprio `loadsafe`
///   (`(lua_State*, LoadContext*)`); o `luau_load` público é a função que pega
///   o endereço dela (`lea`) e o passa para `luaD_rawrunprotected`. Chamar o
///   alvo da chamada de 5 argumentos aqui acharia o *verificador de
///   assinatura*, não o carregador.
pub fn resolve_luau_load(elf: &Elf, tabela: &XrefTable) -> Option<(u64, u64)> {
    resolve_luau_load_ex(elf, tabela).map(|(load, wrapper, _)| (load, wrapper))
}

/// Igual a `resolve_luau_load`, mas informa se o layout é o novo (o `loadsafe`
/// referenciado por ponteiro aplica `remap`).
pub fn resolve_luau_load_ex(elf: &Elf, tabela: &XrefTable) -> Option<(u64, u64, bool)> {
    let formatador = por_string(elf, tabela, STR_LOAD)?;
    // Layout novo: alguém pega o endereço do formatador (= loadsafe). O
    // `loadsafe` é `(L, ctx)` e lê nome/dados/tamanho de ctx+0x30/0x38/0x40.
    // O início do chamador vem do `.eh_frame`: o heurístico de prólogo erra
    // neste build porque o `sub rsp` depois dos pushes casa com a regra
    // `48 83 EC` (medido: devolvia 0x2719d3f em vez de 0x2719d32).
    if parece_loadsafe(elf, formatador) {
        let indice = crate::eh_frame::Indice::novo(elf);
        for origem in tabela.referencias(formatador) {
            if !elf.in_exec(origem) {
                continue;
            }
            let Some(inicio) = indice.inicio(origem) else { continue };
            if inicio != formatador && prologo_de_funcao(elf, inicio) {
                return Some((inicio, formatador, true));
            }
        }
    }
    // Na 2.746, o formatador é o leitor de bytecode chamado por `loadsafe`.
    let indice = crate::eh_frame::Indice::novo(elf);
    let inicio_fn = |addr: u64| -> Option<u64> {
        if let Some(f) = indice.inicio(addr) {
            if prologo_de_funcao(elf, f) {
                return Some(f);
            }
            for d in 1..=24 {
                if prologo_de_funcao(elf, f.saturating_sub(d)) {
                    return Some(f - d);
                }
            }
        }
        scan::find_fn_start(elf, addr)
    };
    for off in memchr::memchr_iter(0xe8, &elf.data) {
        let Some(b) = elf.data.get(off..off + 5) else { continue };
        let Some(origem) = elf.off_to_va(off as u64) else { continue };
        if !elf.in_exec(origem) {
            continue;
        }
        let rel = i32::from_le_bytes([b[1], b[2], b[3], b[4]]) as i64;
        if (origem as i64).wrapping_add(5).wrapping_add(rel) != formatador as i64 {
            continue;
        }
        let Some(cand_loadsafe) = inicio_fn(origem) else { continue };
        if cand_loadsafe != formatador && parece_loadsafe(elf, cand_loadsafe) {
            for ref_load in tabela.referencias(cand_loadsafe) {
                if !elf.in_exec(ref_load) {
                    continue;
                }
                let Some(inicio) = inicio_fn(ref_load) else { continue };
                if inicio != cand_loadsafe && prologo_de_funcao(elf, inicio) {
                    return Some((inicio, cand_loadsafe, true));
                }
            }
        }
    }
    // Layout antigo: o formatador é o wrapper de 5 argumentos.
    for (site, destino) in scan::direct_calls(elf, formatador, 0x4000) {
        if !elf.in_exec(destino) {
            continue;
        }
        if recebe_cinco_args(elf, site) {
            return Some((destino, formatador, false));
        }
    }
    None
}

/// `loadsafe(L, ctx)` lê chunkname/data/size de deslocamentos fixos do ctx.
fn parece_loadsafe(elf: &Elf, f: u64) -> bool {
    let Some(b) = elf.bytes_at(f, 0x40) else { return false };
    // mov 0x30(%rsi),%rbx / mov 0x38(%rsi),%r15 / mov 0x40(%rsi),%r14
    let mut tem_nome = false;
    let mut tem_dados = false;
    let mut tem_tam = false;
    for i in 0..b.len().saturating_sub(3) {
        // mov r64, [rsi+disp8]  (mod=01, r/m=110)
        if !matches!(b[i], 0x48 | 0x4c) || b[i + 1] != 0x8b || (b[i + 2] & 0xc7) != 0x46 {
            continue;
        }
        match b[i + 3] {
            0x30 => tem_nome = true,
            0x38 => tem_dados = true,
            0x40 => tem_tam = true,
            _ => {}
        }
    }
    tem_nome && tem_dados && tem_tam
}

fn prologo_de_funcao(elf: &Elf, f: u64) -> bool {
    matches!(elf.bytes_at(f, 4), Some([0x55, 0x48, 0x89, 0xe5]))
}

/// Confere se a instrução em `site` é precedida pela montagem de 5 argumentos
/// (rsi/rdx/rcx/r8 escritos antes da chamada).
fn recebe_cinco_args(elf: &Elf, site: u64) -> bool {
    use iced_x86::{Mnemonic, OpKind, Register};
    let ini = site.saturating_sub(0x80);
    let bytes = match elf.bytes_at(ini, (site - ini) as usize) {
        Some(b) => b,
        None => return false,
    };
    let instrs = scan::decode_bytes(bytes, ini);
    let (mut rsi, mut rdx, mut rcx, mut r8) = (false, false, false, false);
    for i in instrs.iter().rev().take(16) {
        if i.mnemonic() == Mnemonic::Call || i.mnemonic() == Mnemonic::Jmp {
            break;
        }
        for k in 0..i.op_count() {
            if i.op_kind(k) != OpKind::Register {
                continue;
            }
            match if k == 0 { i.op0_register() } else { i.op1_register() } {
                Register::RSI => rsi = true,
                Register::RDX => rdx = true,
                Register::RCX => rcx = true,
                Register::R8 | Register::R8D => r8 = true,
                _ => {}
            }
        }
    }
    rsi && rdx && rcx && r8
}

impl Anchors {
    pub fn resumo(&self) -> String {
        let mut s = String::new();
        let campo = |n: &str, v: Option<u64>| match v {
            Some(x) => format!("{n:<20} +0x{x:x}\n"),
            None => format!("{n:<20} NOT FOUND\n"),
        };
        s.push_str(&campo("luau_load", self.luau_load));
        s.push_str(&campo("luau_load_wrapper", self.luau_load_wrapper));
        s.push_str(&campo("luaG_typeerror", self.lua_g_typeerror));
        s.push_str(&campo("lua_resume", self.lua_resume));
        s.push_str(&campo("luaD_call", self.lua_d_call));
        s.push_str(&campo("push_property", self.push_property));
        s.push_str(&campo("find_property_descriptor", self.find_property_descriptor));
        s.push_str(&campo("operator_delete", self.operator_delete));
        s.push_str(&format!("base lib: {} functions\n", self.base_lib.len()));
        s
    }

    pub fn to_json(&self) -> serde_json::Value {
        let hex = |v: Option<u64>| match v {
            Some(x) => serde_json::Value::String(format!("0x{x:x}")),
            None => serde_json::Value::Null,
        };
        let mut base = serde_json::Map::new();
        for (k, v) in &self.base_lib {
            base.insert(k.clone(), serde_json::Value::String(format!("0x{v:x}")));
        }
        serde_json::json!({
            "luau_load": hex(self.luau_load),
            "luau_load_wrapper": hex(self.luau_load_wrapper),
            "lua_g_typeerror": hex(self.lua_g_typeerror),
            "lua_resume": hex(self.lua_resume),
            "luaD_call": hex(self.lua_d_call),
            "base_lib": base,
        })
    }
}

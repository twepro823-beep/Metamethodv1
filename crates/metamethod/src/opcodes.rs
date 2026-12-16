//! Remapeamento de opcodes do bytecode.
//!
//! O compilador público do Luau numera os opcodes pela ordem do enum
//! `LuauOpcode` (o "standard"). O cliente embaralha isso por build com **duas
//! tabelas estáticas de 256 bytes no arquivo** (método do Xecutor, §"Client
//! chunk format"):
//!
//! * `remap`: converte o byte que circula no formato serializado (*wire*) no
//!   byte que a VM executa (*mem*);
//! * `oplen`: `oplen[byte_mem]` devolve o opcode standard — daí o comprimento
//!   da instrução (`getOpLength`).
//!
//! As duas se encontram por assinatura algébrica: `oplen[remap[x]] ==
//! (x*k) & 0xFF` com `k` ímpar (203 nos builds medidos; `k ∈ {1, 255}` também
//! aparece, mas é jump table — ignorado). Como `oplen` é uma permutação, o
//! byte que a VM espera para o opcode standard `s` é `inv_oplen[s]`, onde
//! `inv_oplen[oplen[m]] = m`. A numeração standard do cliente casa com a do
//! compilador público (validado contra as tabelas de despacho dos builds
//! 3222 e 20836: os slots ocupados de ambas são exatamente
//! `{inv_oplen[s] : s em 0..N-1}`).
//!
//! Tudo é derivado do arquivo, sem leitura do processo vivo: o loader de alto
//! nível do jogo aplica `remap` no undump (wire→mem) e então chama `luau_load`
//! com bytes *mem* — que é o que a VM despacha por `inv_oplen`. Nós remapeamos
//! direto para *mem* e chamamos `luau_load`, pulando o passo do wrapper.
//! A localização das tabelas é `achar_tabelas_luau`.

use crate::elf::Elf;

/// Ordem do enum `LuauOpcode` na release que `luau-compile` segue — é o byte
/// que o compilador grava em `insn & 0xff`.
pub const OPS_ENUM: [&str; 91] = [
    "NOP", "BREAK", "LOADNIL", "LOADB", "LOADN", "LOADK", "MOVE", "GETGLOBAL",
    "SETGLOBAL", "GETUPVAL", "SETUPVAL", "CLOSEUPVALS", "GETIMPORT", "GETTABLE",
    "SETTABLE", "GETTABLEKS", "SETTABLEKS", "GETTABLEN", "SETTABLEN", "NEWCLOSURE",
    "NAMECALL", "CALL", "RETURN", "JUMP", "JUMPBACK", "JUMPIF", "JUMPIFNOT",
    "JUMPIFEQ", "JUMPIFLE", "JUMPIFLT", "JUMPIFNOTEQ", "JUMPIFNOTLE", "JUMPIFNOTLT",
    "ADD", "SUB", "MUL", "DIV", "MOD", "POW", "ADDK", "SUBK", "MULK", "DIVK",
    "MODK", "POWK", "AND", "OR", "ANDK", "ORK", "CONCAT", "NOT", "MINUS", "LENGTH",
    "NEWTABLE", "DUPTABLE", "SETLIST", "FORNPREP", "FORNLOOP", "FORGLOOP",
    "FORGPREP_INEXT", "FASTCALL3", "FORGPREP_NEXT", "NATIVECALL", "GETVARARGS",
    "DUPCLOSURE", "PREPVARARGS", "LOADKX", "JUMPX", "FASTCALL", "COVERAGE",
    "CAPTURE", "SUBRK", "DIVRK", "FASTCALL1", "FASTCALL2", "FASTCALL2K", "FORGPREP",
    "JUMPXEQKNIL", "JUMPXEQKB", "JUMPXEQKN", "JUMPXEQKS", "IDIV", "IDIVK",
    "GETUDATAKS", "SETUDATAKS", "NAMECALLUDATA", "NEWCLASSMEMBER", "CALLFB",
    "CMPPROTO", "FASTPCALL", "NEWCLASS",
];

/// Palavras que a instrução ocupa além da própria (`getOpLength`).
fn palavras_aux(nome: &str) -> usize {
    match nome {
        "GETGLOBAL" | "SETGLOBAL" | "GETIMPORT" | "GETTABLEKS" | "SETTABLEKS"
        | "NAMECALL" | "JUMPIFEQ" | "JUMPIFLE" | "JUMPIFLT" | "JUMPIFNOTEQ"
        | "JUMPIFNOTLE" | "JUMPIFNOTLT" | "NEWTABLE" | "SETLIST" | "FORGLOOP"
        | "LOADKX" | "FASTCALL2" | "FASTCALL2K" | "FASTCALL3" | "JUMPXEQKNIL"
        | "JUMPXEQKB" | "JUMPXEQKN" | "JUMPXEQKS" | "GETUDATAKS" | "SETUDATAKS"
        | "NAMECALLUDATA" | "NEWCLASSMEMBER" | "CALLFB" | "CMPPROTO" | "NEWCLASS" => 1,
        _ => 0,
    }
}

/// Tradução `opcode do compilador -> opcode do cliente`.
pub struct Mapa {
    /// Byte *mem*: é o valor que a VM despacha quando o chunk já está carregado
    /// (`oplen[mem] == standard`). Builds cujo `luau_load` copia o chunk sem
    /// traduzir recebem este byte.
    pub por_enum: [u8; 91],
    /// Byte *wire*: o valor serializado no arquivo (`standard == wire * k`).
    /// Builds cujo `loadsafe` aplica `remap` internamente (3222) recebem este.
    pub wire: [u8; 91],
}

/// As tabelas de embaralhamento do build: VAs de `remap` e `oplen`, com o `k`
/// da assinatura algébrica que as casou.
#[derive(Debug, Clone, Copy)]
pub struct Tabelas {
    pub remap: u64,
    pub oplen: u64,
    pub k: u8,
}

/// Acha o par `remap`/`oplen` no arquivo, por assinatura algébrica.
///
/// Varre o arquivo com histograma deslizante procurando janelas de 256 bytes
/// que são permutações, e testa pares com as janelas separadas por 0x100
/// (o layout medido em todos os builds): `oplen[remap[x]] == (x*k) & 0xFF`
/// com `k` ímpar fora de `{1, 255}` (esses são jump tables, não o par).
/// Mais de um candidato é erro: a assinatura é forte demais para ambiguar.
pub fn achar_tabelas_luau(elf: &Elf) -> Result<Tabelas, String> {
    const N: usize = 256;
    let d = &elf.data;
    if d.len() < 2 * N {
        return Err("payload menor que duas janelas de 256 bytes".into());
    }
    let mut h1 = [0u32; 256];
    let mut h2 = [0u32; 256];
    let (mut d1, mut d2) = (0usize, 0usize);
    for &b in &d[..N] {
        let i = b as usize;
        if h1[i] == 0 { d1 += 1; }
        h1[i] += 1;
    }
    for &b in &d[N..2 * N] {
        let i = b as usize;
        if h2[i] == 0 { d2 += 1; }
        h2[i] += 1;
    }
    let mut achados: Vec<(usize, u8)> = Vec::new();
    let mut o = 0usize;
    loop {
        if d1 == N && d2 == N {
            if let Some(k) = testar_par(d, o) {
                achados.push((o, k));
            }
        }
        if o + 2 * N >= d.len() {
            break;
        }
        let a = d[o] as usize;
        let b = d[o + N] as usize;
        let c = d[o + 2 * N] as usize;
        h1[a] -= 1;
        if h1[a] == 0 { d1 -= 1; }
        if h1[b] == 0 { d1 += 1; }
        h1[b] += 1;
        h2[b] -= 1;
        if h2[b] == 0 { d2 -= 1; }
        if h2[c] == 0 { d2 += 1; }
        h2[c] += 1;
        o += 1;
    }
    match achados.as_slice() {
        [(off, k)] => {
            let remap = elf
                .off_to_va(*off as u64)
                .ok_or("tabela remap fora dos segmentos carregados")?;
            let oplen = elf
                .off_to_va((*off + N) as u64)
                .ok_or("tabela oplen fora dos segmentos carregados")?;
            Ok(Tabelas { remap, oplen, k: *k })
        }
        [] => Err("nenhum par remap/oplen com a assinatura esperada".into()),
        outros => Err(format!(
            "signature match ambíguo: {}",
            outros
                .iter()
                .map(|(o, k)| format!("{o:#x} (k={k})"))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// Verifica a assinatura no par de janelas em `o`. Devolve o `k` se casar.
fn testar_par(d: &[u8], o: usize) -> Option<u8> {
    const N: usize = 256;
    let w1 = &d[o..o + N];
    let w2 = &d[o + N..o + 2 * N];
    let k = w2[w1[1] as usize];
    if k % 2 == 0 || k == 1 || k == 255 {
        return None;
    }
    w1.iter()
        .enumerate()
        .all(|(x, &r)| w2[r as usize] == ((x * k as usize) & 0xFF) as u8)
        .then_some(k)
}

impl Mapa {
    /// Constrói o mapa a partir das tabelas do build.
    ///
    /// Revalida a assinatura com os bytes lidos dos VAs (pega VA errado) e
    /// devolve `por_enum[s] = inv_oplen[s]`: o byte *mem* que a VM despacha
    /// para o opcode standard `s`. Também deriva `wire[s] = s * inv(k)`, a
    /// forma serializada que o `loadsafe` do 3222 espera na entrada.
    pub fn das_tabelas(elf: &Elf, t: &Tabelas) -> Result<Mapa, String> {
        let remap = elf
            .bytes_at(t.remap, 256)
            .ok_or_else(|| format!("remap table VA {:#x} unreadable", t.remap))?;
        let oplen = elf
            .bytes_at(t.oplen, 256)
            .ok_or_else(|| format!("oplen table VA {:#x} unreadable", t.oplen))?;
        let k = oplen[remap[1] as usize] as usize;
        if k % 2 == 0
            || !(0..256).all(|x| oplen[remap[x] as usize] == ((x * k) & 0xFF) as u8)
        {
            return Err(format!(
                "tables at {:#x}/{:#x} do not satisfy the algebraic signature",
                t.remap, t.oplen
            ));
        }
        let mut inv = [0u8; 256];
        for (m, &s) in oplen.iter().enumerate() {
            inv[s as usize] = m as u8;
        }
        let mut usados = [false; 256];
        let mut por_enum = [0u8; 91];
        for (i, slot) in por_enum.iter_mut().enumerate() {
            *slot = inv[i];
            if usados[*slot as usize] {
                return Err(format!("mapa colide no opcode standard {i} (byte {:#04x})", *slot));
            }
            usados[*slot as usize] = true;
        }
        // `wire = standard * inv(k)`: o `loadsafe` faz `remap[wire]`, então
        // `remap[wire[s]]` tem que ser exatamente o byte *mem* de `s`.
        let inv_k = (0..=255u16)
            .find(|i| (i * k as u16) & 0xff == 1)
            .ok_or_else(|| format!("k={k} has no inverse mod 256"))? as u8;
        let mut wire = [0u8; 91];
        for s in 0..por_enum.len() {
            let w = (s as u16 * inv_k as u16) as u8;
            if remap[w as usize] != por_enum[s] {
                return Err(format!(
                    "wire/mem mismatch for standard opcode {s}: remap[{w:#04x}]={:#04x}, expected {:#04x}",
                    remap[w as usize], por_enum[s]
                ));
            }
            wire[s] = w;
        }
        Ok(Mapa { por_enum, wire })
    }

    /// Mapa na forma que o carregador deste build espera. `wire` é verdadeiro
    /// quando o `loadsafe` do cliente aplica `remap` internamente.
    pub fn para_carga(mut self, wire: bool) -> Mapa {
        if wire {
            self.por_enum = self.wire;
        }
        self
    }

    /// Reconstrói o mapa a partir da saída de `metamethod-cli opcodes`
    /// (linhas "idx NOME -> 0xXX").
    pub fn do_texto(txt: &str) -> Result<Mapa, String> {
        let mut por_enum = [0u8; 91];
        let mut vistos = 0;
        for linha in txt.lines() {
            let mut campos = linha.split_whitespace();
            let (Some(indice), Some(_nome), Some(seta), Some(valor)) =
                (campos.next(), campos.next(), campos.next(), campos.next())
            else {
                continue;
            };
            if seta != "->" {
                continue;
            }
            let i: usize = indice.parse().map_err(|_| format!("invalid index: {indice}"))?;
            let v = valor.trim_start_matches("0x");
            por_enum[i] = u8::from_str_radix(v, 16).map_err(|_| format!("invalid value: {valor}"))?;
            vistos += 1;
        }
        if vistos != 91 {
            return Err(format!("incomplete map: {vistos} rows"));
        }
        // O texto de `metamethod-cli opcodes` traz o byte mem; sem as tabelas não
        // dá para derivar o wire. Quem precisa da forma serializada passa pelas
        // tabelas (`das_tabelas`).
        Ok(Mapa { por_enum, wire: por_enum })
    }

    pub fn byte_de(&self, nome: &str) -> Option<u8> {
        OPS_ENUM.iter().position(|n| *n == nome).map(|i| self.por_enum[i])
    }
}

fn varint(d: &[u8], p: &mut usize) -> Result<u64, String> {
    let mut r = 0u64;
    let mut s = 0;
    loop {
        let b = *d.get(*p).ok_or("truncated bytecode")?;
        *p += 1;
        r |= ((b & 0x7f) as u64) << s;
        s += 7;
        if b & 0x80 == 0 {
            return Ok(r);
        }
        if s > 63 {
            return Err("varint grande demais".into());
        }
    }
}

fn u8_em(d: &[u8], p: &mut usize) -> Result<u8, String> {
    let b = *d.get(*p).ok_or("truncated bytecode")?;
    *p += 1;
    Ok(b)
}

fn u32_em(d: &[u8], p: usize) -> Result<u32, String> {
    d.get(p..p + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or_else(|| "truncated bytecode".to_string())
}

fn pular(d: &[u8], p: &mut usize, n: usize) -> Result<(), String> {
    if *p + n > d.len() {
        return Err("truncated bytecode".into());
    }
    *p += n;
    Ok(())
}

/// Uma proto e o intervalo da sua seção de código dentro do chunk.
pub struct Proto {
    pub sizecode: usize,
    /// Quantas constantes o dump declara para esta proto (`sizek`).
    pub sizek: usize,
    /// Cabeçalho da proto no dump, na ordem em que é gravado: estes quatro
    /// bytes viram campos do `Proto` na memória e servem para casar o layout.
    pub maxstack: u8,
    pub numparams: u8,
    pub nups: u8,
    pub is_vararg: u8,
    pub codigo: std::ops::Range<usize>,
    /// Índices (na mesma ordem de `percorrer`) das protos filhas. O dump grava
    /// o índice global de cada filha, não a posição dentro do `p[]`.
    pub filhos: Vec<usize>,
}

/// Dump decodificado: as protos em ordem e o índice da proto principal.
pub struct Chunk {
    pub protos: Vec<Proto>,
    pub principal: usize,
}

/// Percorre o chunk inteiro e devolve as protos, na ordem em que aparecem.
///
/// Espelha o leitor de `VM/src/lvmload.cpp` (versões 3..14) porque só assim dá
/// para saber onde cada array de instruções começa — as palavras auxiliares
/// (índices de constante) não têm opcode e não podem ser remapeadas.
pub fn percorrer(bytecode: &[u8]) -> Result<Vec<Proto>, String> {
    Ok(ler(bytecode)?.protos)
}

/// Índice da proto principal (a que `luau_load` empilha). Fica no último
/// varint do dump.
pub fn proto_principal(bytecode: &[u8]) -> Result<usize, String> {
    Ok(ler(bytecode)?.principal)
}

fn ler(bytecode: &[u8]) -> Result<Chunk, String> {
    let mut p = 0usize;
    let versao = u8_em(bytecode, &mut p)?;
    if !(3..=14).contains(&versao) {
        return Err(format!("bytecode version {versao} outside the supported range (3..14)"));
    }
    let tipos = if versao >= 4 { u8_em(bytecode, &mut p)? } else { 0 };
    let n_strings = varint(bytecode, &mut p)?;
    for _ in 0..n_strings {
        let n = varint(bytecode, &mut p)? as usize;
        pular(bytecode, &mut p, n)?;
    }
    if tipos == 3 {
        loop {
            let idx = u8_em(bytecode, &mut p)?;
            if idx == 0 {
                break;
            }
            varint(bytecode, &mut p)?;
        }
    }
    let n_protos = varint(bytecode, &mut p)?;
    let mut saida = Vec::with_capacity(n_protos as usize);
    for _ in 0..n_protos {
        let inicio_proto = p;
        let tam_proto = if versao >= 12 { varint(bytecode, &mut p)? as usize } else { 0 };
        // `lvmload` conta o tamanho a partir do primeiro byte do corpo: o varint
        // do tamanho não entra na conta.
        let inicio_corpo = p;
        let cabecalho = bytecode.get(p..p + 4).ok_or("cabeçalho da proto truncado")?;
        pular(bytecode, &mut p, 4)?; // maxstacksize, numparams, nups, is_vararg
        let (maxstack, numparams, nups, is_vararg) =
            (cabecalho[0], cabecalho[1], cabecalho[2], cabecalho[3]);
        let mut flags = 0;
        if versao >= 4 {
            flags = u8_em(bytecode, &mut p)?;
            // o compilador grava o tamanho do bloco de tipos em toda proto (0
            // quando não há tipos); o reader confere o tamanho e pula
            if tipos != 0 {
                let n = varint(bytecode, &mut p)? as usize;
                pular(bytecode, &mut p, n)?;
            }
        }
        let sizecode = varint(bytecode, &mut p)? as usize;
        let codigo = p..p + sizecode * 4;
        pular(bytecode, &mut p, sizecode * 4)?;
        let sizek = varint(bytecode, &mut p)?;
        for _ in 0..sizek {
            let tag = u8_em(bytecode, &mut p)?;
            match tag {
                0 => {}                                    // LBC_CONSTANT_NIL
                1 => pular(bytecode, &mut p, 1)?,           // boolean
                2 => pular(bytecode, &mut p, 8)?,           // number
                3 => { varint(bytecode, &mut p)?; }         // string
                4 => pular(bytecode, &mut p, 4)?,           // import
                5 => {                                      // table
                    let chaves = varint(bytecode, &mut p)?;
                    for _ in 0..chaves { varint(bytecode, &mut p)?; }
                }
                6 => { varint(bytecode, &mut p)?; }         // closure
                7 => pular(bytecode, &mut p, 16)?,          // vector
                8 => {                                      // table com constantes
                    let chaves = varint(bytecode, &mut p)?;
                    for _ in 0..chaves {
                        varint(bytecode, &mut p)?;
                        pular(bytecode, &mut p, 4)?;
                    }
                }
                9 => {                                      // integer
                    pular(bytecode, &mut p, 1)?;
                    varint(bytecode, &mut p)?;
                }
                10 => {                                     // class shape
                    varint(bytecode, &mut p)?;
                    let props = varint(bytecode, &mut p)?;
                    let mets = varint(bytecode, &mut p)?;
                    for _ in 0..props + mets { varint(bytecode, &mut p)?; }
                }
                11 => pular(bytecode, &mut p, 32)?,         // vector double
                outro => return Err(format!("unknown constant type {outro}")),
            }
        }
        let sizep = varint(bytecode, &mut p)?;
        let mut filhos = Vec::with_capacity(sizep as usize);
        for _ in 0..sizep {
            filhos.push(varint(bytecode, &mut p)? as usize);
        }
        varint(bytecode, &mut p)?; // linedefined
        varint(bytecode, &mut p)?; // debugname
        let tem_lineinfo = u8_em(bytecode, &mut p)?;
        if tem_lineinfo != 0 {
            let gap = u8_em(bytecode, &mut p)? as usize;
            // um delta por instrução
            pular(bytecode, &mut p, sizecode)?;
            let intervalos = if sizecode == 0 { 1 } else { ((sizecode - 1) >> gap) + 1 };
            pular(bytecode, &mut p, intervalos * 4)?;
        }
        let tem_debug = u8_em(bytecode, &mut p)?;
        if tem_debug != 0 {
            let n_locais = varint(bytecode, &mut p)?;
            for _ in 0..n_locais {
                varint(bytecode, &mut p)?;
                varint(bytecode, &mut p)?;
                varint(bytecode, &mut p)?;
                pular(bytecode, &mut p, 1)?;
            }
            let n_up = varint(bytecode, &mut p)?;
            for _ in 0..n_up {
                varint(bytecode, &mut p)?;
            }
        }
        if versao >= 11 {
            let n_fb = varint(bytecode, &mut p)?;
            for _ in 0..n_fb {
                pular(bytecode, &mut p, 1)?; // LFT_CALLTARGET
                varint(bytecode, &mut p)?;   // pc
            }
        }
        if versao >= 12 {
            // LPF_INLINABLE: o compilador grava o custo depois das linhas
            if flags & 8 != 0 {
                varint(bytecode, &mut p)?;
            }
            let fim = inicio_corpo + tam_proto;
            if p > fim {
                return Err(format!(
                    "proto inconsistente: li {:#x} bytes, o chunk declara {:#x}",
                    p - inicio_corpo,
                    tam_proto
                ));
            }
            p = fim;
        }
        let _ = inicio_proto;
        saida.push(Proto {
            sizecode,
            sizek: sizek as usize,
            maxstack,
            numparams,
            nups,
            is_vararg,
            codigo,
            filhos,
        });
    }
    let principal = varint(bytecode, &mut p)? as usize;
    if principal >= saida.len() {
        return Err(format!("main proto {principal} outside the chunk"));
    }
    Ok(Chunk { protos: saida, principal })
}

/// Bytes crus da seção de código do proto `indice`.
pub fn code_section(bytecode: &[u8], indice: usize) -> Option<Vec<u8>> {
    let protos = percorrer(bytecode).ok()?;
    let pr = protos.get(indice)?;
    bytecode.get(pr.codigo.clone()).map(|b| b.to_vec())
}

/// Troca o byte de opcode de cada instrução pelos valores do cliente.
pub fn remapear(bytecode: &[u8], mapa: &Mapa) -> Result<Vec<u8>, String> {
    let mut d = bytecode.to_vec();
    for proto in percorrer(bytecode)? {
        let base = proto.codigo.start;
        // anda pelo tamanho da instrução: palavra auxiliar não é opcode
        let mut i = 0usize;
        while i < proto.sizecode {
            let pos = base + i * 4;
            let insn = u32_em(&d, pos)?;
            let antigo = (insn & 0xff) as usize;
            if antigo >= mapa.por_enum.len() {
                return Err(format!("opcode {antigo} outside the map (instruction {i})"));
            }
            let nome = OPS_ENUM[antigo];
            d[pos] = mapa.por_enum[antigo];
            i += 1 + palavras_aux(nome);
        }
    }
    Ok(d)
}

#[cfg(test)]
mod testes {
    use super::*;

    #[test]
    fn enum_tem_91() {
        assert_eq!(OPS_ENUM.len(), 91);
    }

    /// Payload ativo (se existir) tem que render um par de tabelas e um mapa
    /// sem colisões. Exige o ELF de verdade, então só roda com payload.
    #[test]
    fn tabelas_do_payload_ativo() {
        let Ok(caminho) = crate::payload_ativo().ok_or(()) else {
            eprintln!("sem payload ativo; teste pulado");
            return;
        };
        let Ok(elf) = Elf::open(&caminho) else {
            eprintln!("payload ativo ilegível; teste pulado");
            return;
        };
        let t = achar_tabelas_luau(&elf).expect("par remap/oplen não achado");
        assert_ne!(t.remap, t.oplen);
        let mapa = Mapa::das_tabelas(&elf, &t).expect("mapa inválido");
        // NOP (standard 0) tem que existir e o mapa não pode ter byte 0 fora
        // do NOP: 0 é o byte de "fonte, não bytecode" no cabeçalho.
        assert_ne!(mapa.por_enum[0], 0);
        assert!(mapa.por_enum.iter().all(|&b| b != 0), "byte 0 no mapa");
    }
}

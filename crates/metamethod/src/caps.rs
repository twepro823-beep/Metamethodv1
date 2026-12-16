//! Identidade e capabilities reais da thread capturada.
//!
//! Cada thread Luau do cliente aponta (`L + threaddata`) para um bloco que
//! guarda a identidade (u32) e a palavra de capabilities (u64). É essa palavra
//! que decide o que o script pode fazer: `Players`, `Instance.new` e
//! `CurrentCamera` só passam com os bits certos.
//!
//! Nem a tabela identidade→capabilities nem os deslocamentos internos do bloco
//! são fixos: eles andam entre builds. A tabela é resolvida do próprio payload
//! (a função que a indexa é pequena e tem forma estável, sem símbolo), e os
//! deslocamentos são conferidos **ao vivo** contra ela antes de qualquer
//! escrita: o motor só eleva quando o bloco da thread bate exatamente com o que
//! o cliente grava para aquela identidade. Payload novo falha alto e segue
//! sandboxed em vez de corromper a thread.

use iced_x86::{Decoder, DecoderOptions, FlowControl, Mnemonic, OpKind, Register};

use crate::elf::Elf;

/// Máscara que o próprio cliente ORa em toda palavra de capabilities.
pub const MASCARA: u64 = 0x003F_FFFF_FFFF_FF00;

/// Deslocamentos medidos no payload 3222 (2.742) e conferidos ao vivo contra a
/// tabela resolvida: `[L + 0x80]` = bloco, `+0x58` = identidade, `+0x40` =
/// capabilities. Em outro build a conferência falha e nada é escrito.
const BLOCO_THREADDATA: u64 = 0x80;
const BLOCO_IDENTIDADE: u64 = 0x58;
const BLOCO_CAPABILITIES: u64 = 0x40;

#[derive(Debug, Clone)]
pub struct Caps {
    /// VA da tabela identidade→capabilities (`entradas[i]` = identidade i+1).
    pub tabela: u64,
    pub entradas: Vec<u64>,
    pub threaddata: u64,
    pub identidade: u64,
    pub capabilities: u64,
}

impl Caps {
    /// Identidade que está gravada no bloco (1-based).
    pub fn identidade_atual(&self, bloco_identidade: u32) -> Option<u64> {
        let i = bloco_identidade.checked_sub(1)? as usize;
        self.entradas.get(i).copied()
    }

    /// Palavra de capabilities que o cliente grava para `identidade`
    /// (tabela | máscara). `None` para identidade fora da tabela.
    pub fn para_identidade(&self, identidade: u32) -> Option<u64> {
        self.identidade_atual(identidade).map(|v| v | MASCARA)
    }
}

/// Procura a função `identityToCapabilities` e devolve a tabela que ela indexa.
///
/// A forma procurada é a de um despacho de tabela de 8 bytes:
///
/// ```text
/// mov eax, [rdi]        ; identidade
/// dec eax
/// cmp eax, N
/// ja  fora
/// mov eax, eax
/// lea rcx, [rip+tabela]
/// mov rax, [rcx+rax*8]
/// ret
/// ```
///
/// É o único despacho desse formato no payload; os outros candidatos com o
/// mesmo começo são saltos de tabela de 4 bytes (`movslq`).
pub fn resolver(elf: &Elf) -> Option<Caps> {
    const INICIO: [u8; 6] = [0x8B, 0x07, 0xFF, 0xC8, 0x83, 0xF8];
    for hit in crate::scan::find_all(&elf.data, &INICIO) {
        let Some(va) = elf.off_to_va(hit as u64) else { continue };
        if !elf.in_exec(va) {
            continue;
        }
        if let Some(c) = tentar(elf, va) {
            return Some(c);
        }
    }
    None
}

fn tentar(elf: &Elf, va: u64) -> Option<Caps> {
    let bytes = elf.bytes_at(va, 0x40)?;
    let mut dec = Decoder::with_ip(64, bytes, va, DecoderOptions::NONE);
    let i0 = dec.decode();
    let i1 = dec.decode();
    let i2 = dec.decode();
    let i3 = dec.decode();
    let i4 = dec.decode();
    let i5 = dec.decode();
    let i6 = dec.decode();
    let i7 = dec.decode();

    // mov eax, [rdi]
    if i0.mnemonic() != Mnemonic::Mov
        || i0.op0_kind() != OpKind::Register
        || i0.op1_kind() != OpKind::Memory
        || i0.memory_base() != Register::RDI
        || i0.memory_index() != Register::None
        || i0.memory_displacement64() != 0
    {
        return None;
    }
    let reg = i0.op0_register();
    // dec eax
    if i1.mnemonic() != Mnemonic::Dec || i1.op0_register() != reg {
        return None;
    }
    // cmp eax, N
    if i2.mnemonic() != Mnemonic::Cmp
        || i2.op0_register() != reg
        || !matches!(i2.op1_kind(), OpKind::Immediate8 | OpKind::Immediate8to32)
    {
        return None;
    }
    // ja ...
    if i3.mnemonic() != Mnemonic::Ja || i3.flow_control() != FlowControl::ConditionalBranch {
        return None;
    }
    // mov eax, eax
    if i4.mnemonic() != Mnemonic::Mov || i4.op0_register() != reg || i4.op1_register() != reg {
        return None;
    }
    // lea rcx, [rip+tabela]
    if i5.mnemonic() != Mnemonic::Lea || !i5.is_ip_rel_memory_operand() {
        return None;
    }
    let tabela = i5.ip_rel_memory_address();
    // mov rax, [rcx+rax*8]
    if i6.mnemonic() != Mnemonic::Mov
        || i6.op1_kind() != OpKind::Memory
        || i6.memory_base() != i5.op0_register()
        || i6.memory_index_scale() != 8
    {
        return None;
    }
    // ret
    if i7.mnemonic() != Mnemonic::Ret {
        return None;
    }

    let n = match i2.op1_kind() {
        OpKind::Immediate8to32 => i2.immediate8to32() as u64,
        _ => i2.immediate8() as u64,
    } + 1;
    let dados = elf.bytes_at(tabela, (n as usize) * 8)?;
    // a tabela mora em seção só de leitura (`.rodata`/`.data.rel.ro`), nunca em
    // código nem em página gravável
    if !secao_somente_leitura(elf, tabela) {
        return None;
    }
    let entradas = (0..n)
        .map(|i| {
            let mut b = [0u8; 8];
            b.copy_from_slice(&dados[i as usize * 8..i as usize * 8 + 8]);
            u64::from_le_bytes(b)
        })
        .collect();

    Some(Caps {
        tabela,
        entradas,
        threaddata: BLOCO_THREADDATA,
        identidade: BLOCO_IDENTIDADE,
        capabilities: BLOCO_CAPABILITIES,
    })
}

fn secao_somente_leitura(elf: &Elf, va: u64) -> bool {
    const SHF_WRITE: u64 = 0x1;
    elf.sections
        .iter()
        .any(|s| va >= s.addr && va < s.addr + s.size && s.flags & SHF_WRITE == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identidade_fora_da_tabela_nao_tem_caps() {
        let c = Caps {
            tabela: 0,
            entradas: vec![0, 0x2000_0000_0000_003F],
            threaddata: 0x80,
            identidade: 0x58,
            capabilities: 0x40,
        };
        assert_eq!(c.para_identidade(1), Some(MASCARA));
        assert_eq!(c.para_identidade(2), Some(0x2000_0000_0000_003F | MASCARA));
        assert_eq!(c.para_identidade(0), None);
        assert_eq!(c.para_identidade(3), None);
    }

    #[test]
    fn mascara_preserva_os_bits_altos_da_identidade() {
        // identidade 8 no 3222: 0x200000000000003f | máscara
        assert_eq!(0x2000_0000_0000_003Fu64 | MASCARA, 0x203F_FFFF_FFFF_FF3F);
        // identidade 3 no 3222: 0x300000000000000b | máscara
        assert_eq!(0x3000_0000_0000_000Bu64 | MASCARA, 0x303F_FFFF_FFFF_FF0B);
    }

    /// Roda contra um payload real quando `LUARIA_PAYLOAD` aponta para ele.
    /// Sem a variável o teste não tem o que medir e passa vazio (a suíte não
    /// depende de um cliente instalado).
    #[test]
    fn resolve_tabela_do_payload_real() {
        let Ok(caminho) = std::env::var("LUARIA_PAYLOAD") else {
            return;
        };
        let elf = Elf::open(caminho).expect("payload");
        let caps = resolver(&elf).expect("identityToCapabilities table");
        assert!(caps.entradas.len() >= 13, "short table: {}", caps.entradas.len());
        // identidade 8 tem de carregar os seis bits baixos de permissão
        assert_eq!(caps.para_identidade(8).unwrap() & 0xFF, 0x3F);
    }
}

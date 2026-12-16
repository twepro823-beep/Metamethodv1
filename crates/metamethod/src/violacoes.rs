//! "Security bits" do `global_State` do Luau.
//!
//! O cliente guarda três bits de violação no alto de um campo 32-bit do
//! `global_State` (`registryfree`): 28 `vm-operand`, 29 `gc-object`,
//! 30 `bytecode-sig`. Limpo = `0x7`; cada bit apagado é uma marca de detecção
//! deixada pela VM/anti-cheat. A ideia vem do Luau-Violation-Reader
//! (papernikky), adaptada ao que o Luaria já sabe: aqui o `lua_State` vem do
//! hook em `luaD_call`, não de um scan de memória, então só precisamos do
//! offset de `L->global` (já nos `LAYOUT_*`) e do offset de `registryfree`.
//!
//! Os 28 bits baixos do mesmo dword são o índice da free-list do registry e
//! continuam sendo escritos pela VM enquanto o chunk corre. Por isso toda
//! leitura do índice mascara e toda escrita de flag é read-modify-write: um
//! store puro de `0x7000_0000` apagaria o índice e a free-list divergiria.

/// Máscara dos 28 bits baixos: o índice da free-list do registry.
pub const MASCARA_INDICE: u32 = 0x0FFF_FFFF;
/// Os três bits de segurança no nibble alto.
pub const MASCARA_BITS: u32 = 0x7000_0000;

/// Offset de `registryfree` no `global_State` por layout de `lua_State`
/// (`L->global`). Medido com `luaria-offsets seguranca <libroblox.so>`.
/// Payload 3222: `L->global=0x18`, `registryfree=0x630`.
pub fn registry_free_para(l_global: u64) -> Option<u64> {
    match l_global {
        0x18 => Some(0x630),
        0x48 => Some(0x628),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Violacoes {
    /// Só os três bits de segurança (0..=7).
    pub bits: u32,
    /// O dword inteiro lido em `G + registryfree`: os 28 bits baixos são o
    /// índice da lista livre do registry e o nibble alto são as flags.
    pub bruto: u32,
}

impl Violacoes {
    pub const LIMPO: u32 = 0x7;

    pub fn de_flags(flags: u32) -> Self {
        Self { bits: (flags >> 28) & 0x7, bruto: flags }
    }

    pub fn limpo(&self) -> bool {
        self.bits == Self::LIMPO
    }

    /// Índice da free-list do registry. Mascarado de propósito: o campo
    /// carrega as flags no nibble alto e quem usa o índice nunca deve vê-las.
    pub fn indice(&self) -> u32 {
        self.bruto & MASCARA_INDICE
    }

    /// O dword com `bits` ligados e todo o resto preservado (OR). É o que se
    /// usa para re-setar uma flag que caiu: nunca apaga o índice nem uma flag
    /// que já estava de pé.
    pub fn com_bits_ligados(&self, bits: u32) -> u32 {
        self.bruto | ((bits & 0x7) << 28)
    }

    /// O dword com exatamente `bits` no nibble alto e os 28 bits baixos
    /// intactos. Use só quando o estado exato for conhecido.
    pub fn com_bits_exatos(&self, bits: u32) -> u32 {
        (self.bruto & MASCARA_INDICE) | ((bits & 0x7) << 28)
    }

    /// Nomes das violações (bit apagado), na ordem do Luau-Violation-Reader.
    pub fn tags(&self) -> Vec<&'static str> {
        let mut v = Vec::new();
        if self.bits & 0b001 == 0 {
            v.push("vm-operand");
        }
        if self.bits & 0b010 == 0 {
            v.push("gc-object");
        }
        if self.bits & 0b100 == 0 {
            v.push("bytecode-sig");
        }
        v
    }
}

/// Bits que estavam de pé em `referencia`, caíram em `atual` e podem ser
/// re-ligados (interseção com `permitidos`). É a decisão do motor: nunca
/// restaura um bit que já estava apagado antes do nosso chunk.
pub fn bits_caidos(referencia: &Violacoes, atual: &Violacoes, permitidos: u32) -> u32 {
    referencia.bits & !atual.bits & permitidos
}

/// Os três esquemas de ofuscação que o ScriptContext usa nos slots de estado:
/// a chave é o endereço do próprio slot. Devolve os candidatos a `lua_State`
/// (o chamador valida qual é de verdade).
pub fn decifrar_slot(lo: u32, hi: u32, endereco: u64) -> [u64; 3] {
    let chave = endereco as u32;
    let juntar = |a: u32, b: u32| ((b as u64) << 32) | a as u64;
    [
        juntar(lo.wrapping_sub(chave), hi.wrapping_sub(chave)), // soma
        juntar(lo ^ chave, hi ^ chave),                          // xor
        juntar(chave.wrapping_sub(lo), chave.wrapping_sub(hi)),  // chave - valor
    ]
}

/// `G` de um `lua_State` vivo, recusando ponteiros que não podem ser
/// `global_State` (nulo ou nas primeiras páginas).
fn global_de(alvo: &crate::process::Alvo, l: u64, l_global: u64) -> std::io::Result<u64> {
    let g = alvo.u64_em(l + l_global)?;
    if g <= 0x1000 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("global_State inválido: {g:#x}"),
        ));
    }
    Ok(g)
}

/// Lê os bits de violação de um `lua_State` vivo.
pub fn ler(
    alvo: &crate::process::Alvo,
    l: u64,
    l_global: u64,
    registry_free: u64,
) -> std::io::Result<Violacoes> {
    let g = global_de(alvo, l, l_global)?;
    let flags = alvo.u32_em(g + registry_free)?;
    Ok(Violacoes::de_flags(flags))
}

/// Grava um dword já calculado em `G + registryfree`. Nunca é um store de
/// flags puro: o chamador monta o valor com `com_bits_ligados`/`com_bits_exatos`.
pub fn escrever(
    alvo: &crate::process::Alvo,
    l: u64,
    l_global: u64,
    registry_free: u64,
    novo: u32,
) -> std::io::Result<Violacoes> {
    let g = global_de(alvo, l, l_global)?;
    alvo.escrever(g + registry_free, &novo.to_le_bytes())?;
    Ok(Violacoes::de_flags(novo))
}

/// Re-liga `bits` no nibble alto por read-modify-write, preservando o índice
/// do registry e as flags que já estavam de pé. Devolve `(antes, depois)`; se
/// nada mudou, não escreve.
pub fn ligar_bits(
    alvo: &crate::process::Alvo,
    l: u64,
    l_global: u64,
    registry_free: u64,
    bits: u32,
) -> std::io::Result<(Violacoes, Violacoes)> {
    let antes = ler(alvo, l, l_global, registry_free)?;
    let novo = antes.com_bits_ligados(bits);
    if novo == antes.bruto {
        return Ok((antes, antes));
    }
    let depois = escrever(alvo, l, l_global, registry_free, novo)?;
    Ok((antes, depois))
}

#[cfg(test)]
mod testes {
    use super::*;

    #[test]
    fn bits_limpos_e_violacoes() {
        assert!(Violacoes::de_flags(0x7000_0000).limpo());
        assert_eq!(Violacoes::de_flags(0x7000_0000).tags(), Vec::<&str>::new());
        let v = Violacoes::de_flags(0x3000_0000); // bit 30 apagado
        assert!(!v.limpo());
        assert_eq!(v.tags(), vec!["bytecode-sig"]);
        assert_eq!(Violacoes::de_flags(0).tags(), vec!["vm-operand", "gc-object", "bytecode-sig"]);
    }

    #[test]
    fn indice_mascara_as_flags() {
        let v = Violacoes::de_flags(0x7000_525d);
        assert_eq!(v.indice(), 0x525d);
        assert_eq!(v.bits, 0x7);
        let sujo = Violacoes::de_flags(0x3000_5578);
        assert_eq!(sujo.indice(), 0x5578);
        assert_eq!(sujo.tags(), vec!["bytecode-sig"]);
    }

    #[test]
    fn ligar_bits_preserva_indice_e_flags() {
        let v = Violacoes::de_flags(0x3000_525d); // só bit 30 caiu
        // re-liga o 30 sem mexer no índice
        assert_eq!(v.com_bits_ligados(0b100), 0x7000_525d);
        // OR com bits já ligados não muda nada
        let limpo = Violacoes::de_flags(0x7000_525d);
        assert_eq!(limpo.com_bits_ligados(0b111), limpo.bruto);
        // bits exatos: troca as flags, mas nunca o índice
        assert_eq!(v.com_bits_exatos(0b001), 0x1000_525d);
    }

    #[test]
    fn escrever_bits_exatos_nao_apaga_o_indice() {
        // Mesmo pedindo 0x7, o índice continua lá: é o caso que o store puro
        // de 0x7000_0000 quebraria.
        let v = Violacoes::de_flags(0x3000_5578);
        assert_eq!(v.com_bits_exatos(0x7), 0x7000_5578);
        assert_eq!(v.com_bits_exatos(0x7) & MASCARA_INDICE, 0x5578);
    }

    #[test]
    fn bits_caidos_respeita_os_permitidos() {
        let antes = Violacoes::de_flags(0x7000_525d);
        let depois = Violacoes::de_flags(0x1000_5578); // 30 e 29 caíram
        assert_eq!(bits_caidos(&antes, &depois, 0b100), 0b100);
        assert_eq!(bits_caidos(&antes, &depois, 0b111), 0b110);
        // Nada caiu: não restaura nada.
        assert_eq!(bits_caidos(&antes, &antes, 0b111), 0);
        // Bit que já estava apagado antes nunca é re-ligado.
        let ja_sujo = Violacoes::de_flags(0x3000_0000);
        assert_eq!(bits_caidos(&ja_sujo, &ja_sujo, 0b111), 0);
    }

    #[test]
    fn decifrar_slot_recupera_o_estado_em_qualquer_esquema() {
        let endereco = 0x7f12_3456_8000u64;
        let chave = endereco as u32;
        let l = 0x7f00_0000_1234u64;
        let lo = l as u32;
        let hi = (l >> 32) as u32;
        for (a, b) in [
            (lo.wrapping_add(chave), hi.wrapping_add(chave)),
            (lo ^ chave, hi ^ chave),
            (chave.wrapping_sub(lo), chave.wrapping_sub(hi)),
        ] {
            assert!(decifrar_slot(a, b, endereco).contains(&l));
        }
    }
}

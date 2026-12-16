//! Dumper estático de âncoras entre builds do `libroblox.so`.
//!
//! Por que existe: cada build do cliente muda os endereços de tudo. Medir os 15
//! pontos do `Perfil` ao vivo custa uma sessão inteira (às vezes um crash por
//! palpite errado). Aqui a âncora é decodificada com o `iced-x86` a partir de
//! uma build **conhecida** e procurada na build nova com deslocamentos RIP e
//! imediatos mascarados — que é exatamente o que muda com a relocação.
//!
//! O Mocktail usa a mesma ideia no `derive-host-abi`, mas lá a assinatura é
//! byte-exata e qualquer build com o mimalloc recompilado dá
//! `signature small-allocate matched 0 candidate locations`. Aqui há três
//! degradês, do mais forte para o mais fraco:
//!
//! 1. assinatura inteira da função (para no primeiro `ret`, senão funções
//!    curtas como `lua_pushnil` seriam comparadas com a função vizinha);
//! 2. janelas do corpo: se o prólogo mudou, uma sequência do meio ainda
//!    identifica a função, e o início é recuperado subtraindo o deslocamento
//!    da janela;
//! 3. votação entre janelas: cada janela que casa sozinha vota no início que
//!    ela implica. O vencedor é o que mais janelas explicam.
//!
//! O relatório diz *quantas instruções* do início ainda casam, que é o dado que
//! decide entre "só realocar" (basta o VA) e "remedir" (o layout da função
//! mudou).
//!
//! Uso:
//!   luaria-offsets mapa <ref.so> <nova.so>
//!   luaria-offsets sig <ref.so> <va> [n] <nova.so>
//!   luaria-offsets bridges <ref.json> <ref.so> <nova.so>
//!
//! `mapa` percorre o `Perfil` do Luaria (via `nativas::PERFIS`), então não há
//! lista paralela para envelhecer.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::process::ExitCode;

use iced_x86::{
    Decoder, DecoderOptions, FlowControl, Formatter, Instruction, InstructionInfoFactory,
    Mnemonic, NasmFormatter, OpKind, Register,
};
use metamethod::elf::Elf;

/// Bytes fixos mínimos para ancorar a busca. Abaixo disso o `memmem` acha
/// demais e o custo de conferir cada candidato explode.
const ANCORA_MINIMA: usize = 6;
/// Instruções usadas por padrão ao mapear uma âncora (cobre o prólogo inteiro
/// das funções pequenas e o começo das grandes).
const INSTRUCOES: usize = 24;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match args.first().map(String::as_str) {
        Some("mapa") if args.len() == 3 => mapa(&args[1], &args[2]),
        Some("sig") if args.len() == 4 || args.len() == 5 => {
            let va = match parse_num(&args[2]) {
                Some(v) => v,
                None => return erro(&format!("VA inválido: {}", args[2])),
            };
            let (n, nova) = match args.len() {
                4 => (INSTRUCOES, &args[3]),
                _ => match parse_num(&args[3]) {
                    Some(v) => (v as usize, &args[4]),
                    None => return erro(&format!("contagem inválida: {}", args[3])),
                },
            };
            sig(&args[1], va, n, nova)
        }
        Some("bridges") if args.len() == 4 => bridges(&args[1], &args[2], &args[3]),
        Some("sidecar") if args.len() == 4 => sidecar(&args[1], &args[2], &args[3]),
        Some("initarray") if args.len() >= 2 => initarray(&args[1], &args[2..]),
        Some("layout") if args.len() == 3 => layout(&args[1], &args[2]),
        Some("seguranca") if args.len() >= 2 => {
            let mut l_globais = Vec::new();
            for a in &args[2..] {
                match parse_num(a) {
                    Some(v) => l_globais.push(v),
                    None => return erro(&format!("offset inválido: {a}")),
                }
            }
            if l_globais.is_empty() {
                l_globais = vec![0x18, 0x50, 0x68];
            }
            seguranca(&args[1], &l_globais)
        }
        Some("versao") if args.len() == 2 => versao(&args[1]),
        Some("refs") if args.len() == 3 => match parse_num(&args[2]) {
            Some(alvo) => refs(&args[1], alvo),
            None => return erro(&format!("VA inválido: {}", args[2])),
        },
        Some("relocs") if args.len() == 3 || args.len() == 4 => {
            let Some(va) = parse_num(&args[2]) else {
                return erro(&format!("VA inválido: {}", args[2]));
            };
            let n = args.get(3).and_then(|s| parse_num(s)).unwrap_or(32);
            relocs(&args[1], va, n)
        }
        Some("resolver") if args.len() == 2 => resolver(&args[1]),
        _ => {
            ajuda();
            return ExitCode::FAILURE;
        }
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => erro(&e),
    }
}

fn ajuda() {
    eprintln!(
        "uso:\n  \
         luaria-offsets mapa <ref.so> <nova.so>\n    \
         mapeia todas as âncoras do Perfil do Luaria\n  \
         luaria-offsets sig <ref.so> <va> [n_instrucoes] <nova.so>\n    \
         testa uma âncora isolada\n  \
         luaria-offsets layout <ref.so> <nova.so>\n    \
         quais deslocamentos de campo e imediatos mudaram\n  \
         luaria-offsets bridges <ref.json> <ref.so> <nova.so>\n    \
         mapeia as pontes de alocador do Mocktail (sidecar HostAbi)\n  \
         luaria-offsets sidecar <ref.json> <ref.so> <nova.so>\n    \
         mapeia TODAS as assinaturas de um sidecar HostAbi (pontes + âncoras)\n  \
         luaria-offsets initarray <so> [alvo...]\n    \
         reconstrói o .init_array pelas relocações (e procura alvos)\n  \
         luaria-offsets seguranca <so> [l_global...]\n    \
         procura o campo de security bits (28-30) do global_State\n  \
         luaria-offsets versao <so>\n    \
         extrai do luau_load as versões de bytecode/tipos aceitas (LBC_VERSION_MIN..MAX)\n  \
         luaria-offsets refs <so> <va>\n    \
         quem chama/salta para <va> e quem o referencia como dado"
    );
}

fn erro(msg: &str) -> ExitCode {
    eprintln!("erro: {msg}");
    ExitCode::FAILURE
}

fn parse_num(s: &str) -> Option<u64> {
    let s = s.trim();
    if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(h, 16).ok()
    } else {
        s.parse().ok()
    }
}

// ---------------------------------------------------------------------------
// Assinatura: bytes + máscara + texto canônico
// ---------------------------------------------------------------------------

/// Uma âncora decodificada. `pat`/`mask` são os bytes da referência;
/// `mask[i] = false` marca o que a relocação pode mudar (deslocamento RIP,
/// imediatos e alvo de salto).
struct Assinatura {
    va: u64,
    pat: Vec<u8>,
    mask: Vec<bool>,
    /// Byte em `pat` onde começa cada instrução.
    offsets: Vec<usize>,
    insns: Vec<Instruction>,
}

/// Pedaço contíguo da assinatura, com o deslocamento da janela em relação ao
/// início da função — é o que permite voltar do candidato para o prólogo.
struct Janela<'a> {
    pat: &'a [u8],
    mask: &'a [bool],
    deslocamento: u64,
    instrucoes: &'a [Instruction],
}

impl Assinatura {
    fn bytes_fixos(&self, janela: &Janela) -> usize {
        janela.mask.iter().filter(|m| **m).count()
    }

    /// Recorte de `k` instruções a partir do índice `i`.
    fn janela(&self, i: usize, k: usize) -> Janela<'_> {
        let fim = (i + k).min(self.insns.len());
        let ini_byte = self.offsets[i];
        let fim_byte = self
            .offsets
            .get(fim)
            .copied()
            .unwrap_or(self.pat.len());
        Janela {
            pat: &self.pat[ini_byte..fim_byte],
            mask: &self.mask[ini_byte..fim_byte],
            deslocamento: self.insns[i].ip() - self.va,
            instrucoes: &self.insns[i..fim],
        }
    }
}

/// Maior sequência contínua de bytes fixos: é o que o `memmem` procura.
fn ancora(pat_len: usize, mask: &[bool]) -> Option<(usize, usize)> {
    let mut melhor = (0usize, 0usize);
    let mut ini = 0usize;
    let mut correndo = false;
    for i in 0..=mask.len() {
        let ligado = i < mask.len() && mask[i];
        if ligado && !correndo {
            ini = i;
            correndo = true;
        } else if !ligado && correndo {
            if i - ini > melhor.1 {
                melhor = (ini, i - ini);
            }
            correndo = false;
        }
    }
    let _ = pat_len;
    if melhor.1 < ANCORA_MINIMA {
        None
    } else {
        Some(melhor)
    }
}

/// Decodifica até `max` instruções em `va`, parando no primeiro `ret`.
///
/// Parar no `ret` é obrigatório: `lua_pushnil` e `luaC_barrierf` são folhas de
/// poucas instruções, e comparar 20 instruções a partir delas significa
/// comparar também a função seguinte, que muda sem que a âncora tenha mudado.
fn assinatura(elf: &Elf, va: u64, max: usize) -> Result<Assinatura, String> {
    let janela = max.saturating_mul(16).saturating_add(16);
    let bytes = elf
        .bytes_at(va, janela)
        .ok_or_else(|| format!("VA {va:#x} fora dos segmentos com bytes"))?;
    let mut dec = Decoder::with_ip(64, bytes, va, DecoderOptions::NONE);
    let mut pat = Vec::new();
    let mut mask = Vec::new();
    let mut offsets = Vec::new();
    let mut insns = Vec::new();
    for _ in 0..max {
        if !dec.can_decode() {
            break;
        }
        let inicio = dec.position();
        let instr = dec.decode();
        if instr.is_invalid() || instr.len() == 0 {
            break;
        }
        let fim = dec.position();
        let co = dec.get_constant_offsets(&instr);
        offsets.push(pat.len());
        pat.extend_from_slice(&bytes[inicio..fim]);
        mask.resize(pat.len(), true);
        // O que a build nova pode mudar sem mudar o código: deslocamento RIP
        // (tabela/global/string), imediatos (endereço de chamada, ponteiro) e
        // alvo de salto. Constantes pequenas ficam fixas de propósito: são o
        // que dá seletividade à assinatura.
        let mut faixas = vec![
            (co.displacement_offset(), co.displacement_size()),
            (co.immediate_offset(), co.immediate_size()),
            (co.immediate_offset2(), co.immediate_size2()),
        ];
        if matches!(
            instr.flow_control(),
            FlowControl::Call
                | FlowControl::UnconditionalBranch
                | FlowControl::ConditionalBranch
                | FlowControl::IndirectBranch
                | FlowControl::Return
        ) {
            // salto relativo: o alvo muda mesmo que a instrução não
            if instr.op_count() > 0 {
                faixas.push((co.immediate_offset(), co.immediate_size()));
            }
        }
        let base = offsets.last().copied().unwrap_or(0);
        for (off, tam) in faixas {
            if tam == 0 || off + tam > instr.len() {
                continue;
            }
            for i in off..off + tam {
                mask[base + i] = false;
            }
        }
        let ret = instr.flow_control() == FlowControl::Return;
        insns.push(instr);
        if ret && encerra_funcao(bytes, fim) {
            break;
        }
    }
    if insns.is_empty() {
        return Err(format!("nenhuma instrução decodificada em {va:#x}"));
    }
    Ok(Assinatura { va, pat, mask, offsets, insns })
}

/// `ret` só encerra a função quando depois dele vem padding ou outra função.
/// `mi_malloc`, `mi_free` e `lua_pushnil` têm retorno antecipado no meio: parar
/// no primeiro `ret` truncava a assinatura e fazia `free` casar com
/// `usable-size` (as duas começam igual).
fn encerra_funcao(bytes: &[u8], depois: usize) -> bool {
    let proximo = match bytes.get(depois) {
        Some(b) => *b,
        None => return true,
    };
    matches!(proximo, 0xCC | 0xC3 | 0x90 | 0x00 | 0x66) || parece_prologo(bytes, depois)
}

/// Texto da instrução sem nenhum número: registrador e forma do operando
/// permanecem, endereços e constantes viram `#`.
fn canonico(instr: &Instruction) -> String {
    thread_local! {
        static FORMATADOR: RefCell<NasmFormatter> = RefCell::new(NasmFormatter::new());
    }
    let mut texto = String::new();
    FORMATADOR.with(|f| f.borrow_mut().format(instr, &mut texto));
    let mut saida = String::with_capacity(texto.len());
    let mut chars = texto.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() {
            // Consome o número inteiro (hex com sufixo `h`, decimal, 0x...).
            while let Some(&prox) = chars.peek() {
                if prox.is_ascii_alphanumeric() {
                    chars.next();
                } else {
                    break;
                }
            }
            saida.push('#');
        } else {
            saida.push(c);
        }
    }
    saida
}

/// Candidatos onde os bytes fixos da janela casam: (VA da janela, instruções
/// que também batem no texto canônico).
fn procurar(elf: &Elf, janela: &Janela) -> Result<Vec<(u64, usize)>, String> {
    let secao = elf
        .section(".text")
        .ok_or_else(|| "a build não tem seção .text (ELF sem cabeçalhos de seção?)".to_string())?;
    let texto = elf
        .bytes_at(secao.addr, secao.size as usize)
        .ok_or_else(|| ".text fora dos bytes do arquivo".to_string())?;
    let (ancora_off, ancora_tam) = ancora(janela.pat.len(), janela.mask)
        .ok_or_else(|| "janela sem âncora fixa suficiente".to_string())?;
    let ancora = &janela.pat[ancora_off..ancora_off + ancora_tam];
    let mut achados = Vec::new();
    for pos in memchr::memmem::find_iter(texto, ancora) {
        if pos < ancora_off {
            continue;
        }
        let ini = pos - ancora_off;
        if ini + janela.pat.len() > texto.len() {
            continue;
        }
        let candidato = &texto[ini..ini + janela.pat.len()];
        let igual = janela
            .mask
            .iter()
            .enumerate()
            .all(|(i, fixo)| !*fixo || candidato[i] == janela.pat[i]);
        if !igual {
            continue;
        }
        let va = secao.addr + ini as u64;
        let casam = conferir_canonico(elf, va, janela.instrucoes);
        achados.push((va, casam));
    }
    Ok(achados)
}

/// Quantas instruções, a partir de `va`, têm o mesmo texto canônico da
/// referência (para no primeiro desvio).
fn conferir_canonico(elf: &Elf, va: u64, referencia: &[Instruction]) -> usize {
    if referencia.is_empty() {
        return 0;
    }
    let janela = referencia.len().saturating_mul(16).saturating_add(16);
    let bytes = match elf.bytes_at(va, janela) {
        Some(b) => b,
        None => return 0,
    };
    let esperado: Vec<String> = referencia.iter().map(canonico).collect();
    let mut dec = Decoder::with_ip(64, bytes, va, DecoderOptions::NONE);
    let mut casam = 0;
    for alvo in &esperado {
        if !dec.can_decode() {
            break;
        }
        let instr = dec.decode();
        if instr.is_invalid() || &canonico(&instr) != alvo {
            break;
        }
        casam += 1;
    }
    casam
}

/// Primeiras instruções inteiras até 32 bytes, no formato de
/// `FuncaoJogo::prologo`.
fn prologo_bytes(elf: &Elf, va: u64) -> String {
    let bytes = match elf.bytes_at(va, 32) {
        Some(b) => b,
        None => return "?".into(),
    };
    let mut dec = Decoder::with_ip(64, bytes, va, DecoderOptions::NONE);
    let mut total = 0usize;
    while total < 32 && dec.can_decode() {
        let instr = dec.decode();
        if instr.len() == 0 {
            break;
        }
        total += instr.len();
        if total > 32 {
            break;
        }
    }
    let total = total.min(32).min(bytes.len());
    bytes[..total]
        .chunks(12)
        .map(|c| {
            c.iter()
                .map(|b| format!("0x{b:02x}, "))
                .collect::<String>()
                .trim_end()
                .trim_end_matches(',')
                .to_string()
        })
        .collect::<Vec<_>>()
        .join(", ")
}

// ---------------------------------------------------------------------------
// Mapeamento com degradê
// ---------------------------------------------------------------------------

struct Achado {
    va: u64,
    /// Instruções do início que continuam idênticas.
    casam: usize,
    /// Quantas janelas independentes apontam para este início.
    votos: usize,
    /// Como foi encontrado ("assinatura inteira", "janela 8..18"...).
    como: String,
}

fn mapear(referencia: &Elf, nova: &Elf, va: u64) -> Result<Achado, String> {
    mapear_com_pista(referencia, nova, va, None)
}

/// `pista`: endereço estimado na build nova (vindo de uma âncora vizinha já
/// localizada). Usada só quando as assinaturas falham, porque o layout do
/// `lapi.cpp` mantém as funções pequenas encostadas umas nas outras.
fn mapear_com_pista(
    referencia: &Elf,
    nova: &Elf,
    va: u64,
    pista: Option<u64>,
) -> Result<Achado, String> {
    mapear_n(referencia, nova, va, pista, INSTRUCOES)
}

fn mapear_n(
    referencia: &Elf,
    nova: &Elf,
    va: u64,
    pista: Option<u64>,
    instrucoes: usize,
) -> Result<Achado, String> {
    let sig = assinatura(referencia, va, instrucoes)?;
    let n = sig.insns.len();
    if n < 3 {
        return Err(format!("âncora com só {n} instruções; não dá para assinar"));
    }

    // 1) assinatura inteira: o caso bom, normalmente único.
    if let Ok(achados) = procurar(nova, &sig.janela(0, n)) {
        if achados.len() == 1 {
            return Ok(Achado {
                va: achados[0].0,
                casam: achados[0].1,
                votos: 1,
                como: format!("assinatura inteira ({n} instruções)"),
            });
        }
    }

    // 2) votação entre janelas: o prólogo pode ter mudado sem que o corpo
    //    mudasse. Cada janela que casa sozinha vota no início que implica.
    //
    //    A ordem importa para o custo: primeiro o prefixo em todos os
    //    tamanhos (cobre "o corpo é o mesmo, só cresceu no fim"), depois
    //    janelas deslocadas do meio do corpo, que é o caso de prólogo
    //    recompilado.
    let mut ordem: Vec<(usize, usize)> = Vec::new();
    for k in (6..=n).rev() {
        ordem.push((0, k));
    }
    let maximo = n.min(20);
    for k in (10..=maximo).rev() {
        for i in 1..=n.saturating_sub(k).min(6) {
            ordem.push((i, k));
        }
    }
    let mut votos: BTreeMap<u64, (usize, usize, String)> = BTreeMap::new();
    let mut corpo_conhecido: Option<(u64, usize, String)> = None;
    for (i, k) in ordem {
        let janela = sig.janela(i, k);
        let Ok(achados) = procurar(nova, &janela) else {
            continue;
        };
        if achados.len() != 1 {
            continue;
        }
        let (va_janela, casam) = achados[0];
        let como = format!("janela {i}..{} ({k} instruções)", i + k);
        if i > 0 && corpo_conhecido.is_none() {
            corpo_conhecido = Some((va_janela - janela.deslocamento, casam, como.clone()));
        }
        let Some(inicio) = va_janela.checked_sub(janela.deslocamento) else {
            continue;
        };
        // O início tem de continuar parecendo esta função. Se a build mudou o
        // tamanho das instruções antes da janela, a subtração cai no meio de
        // outra função — e `conferir_canonico` devolve 0.
        let do_inicio = conferir_canonico(nova, inicio, &sig.insns);
        if do_inicio < 4 && !entrada_de_funcao(nova, inicio) {
            continue;
        }
        let entrada = votos.entry(inicio).or_insert((0, do_inicio, como.clone()));
        entrada.0 += 1;
        if do_inicio > entrada.1 {
            entrada.1 = do_inicio;
            entrada.2 = como;
        }
        let _ = casam;
    }
    if let Some(centro) = pista {
        if let Some(achado) = vizinhanca(nova, centro, &sig) {
            return Ok(achado);
        }
    }
    let melhor = votos
        .into_iter()
        .max_by_key(|(_, (v, c, _))| (*v, *c))
        .map(|(inicio, (v, c, como))| Achado {
            va: inicio,
            casam: c,
            votos: v,
            como,
        })
        .ok_or_else(|| match corpo_conhecido {
            Some((corpo, casam, como)) => format!(
                "corpo em {corpo:#x} ({casam} instruções, {como}), mas o início não confere"
            ),
            None => format!("nenhuma janela casou (função com {n} instruções)"),
        })?;
    Ok(melhor)
}

/// Varre `±0x1000` em volta de `centro` procurando o início cujo corpo tem o
/// maior prefixo canônico igual ao da referência. É o que salva funções pequenas
/// cujo prólogo foi recompilado: o endereço exato some, mas a função continua
/// encostada na vizinha.
fn vizinhanca(elf: &Elf, centro: u64, sig: &Assinatura) -> Option<Achado> {
    let ini = centro.saturating_sub(0x1000);
    let fim = centro.saturating_add(0x1000);
    let bytes = elf.bytes_at(ini, (fim - ini) as usize)?;
    let mut dec = Decoder::with_ip(64, bytes, ini, DecoderOptions::NONE);
    let mut melhor: Option<(u64, usize)> = None;
    while dec.can_decode() {
        let ip = dec.ip();
        if ip >= fim {
            break;
        }
        if parece_prologo(bytes, (ip - ini) as usize) {
            let casam = conferir_canonico(elf, ip, &sig.insns);
            if casam >= 5 {
                let dist = ip.abs_diff(centro);
                let troca = match melhor {
                    None => true,
                    Some((_, atual)) => casam > atual,
                    // empate: fica o mais perto da estimativa
                };
                if troca {
                    melhor = Some((ip, casam));
                } else if let Some((_, atual)) = melhor {
                    if casam == atual && dist < ip.abs_diff(centro) {
                        melhor = Some((ip, casam));
                    }
                }
            }
        }
        let instr = dec.decode();
        if instr.len() == 0 {
            let _ = dec.set_position(dec.position() + 1);
        }
    }
    let (va, casam) = melhor?;
    Some(Achado { va, casam, votos: 0, como: "vizinhança".into() })
}

/// Prólogos que o compilador emite nas entradas (mesma lista do `scan.rs`).
fn parece_prologo(bytes: &[u8], off: usize) -> bool {
    let b = match bytes.get(off..off + 4) {
        Some(b) => b,
        None => return false,
    };
    (b[0] == 0x55 && b[1] == 0x48 && b[2] == 0x89 && b[3] == 0xE5)
        || (b[0] == 0x48 && b[1] == 0x89 && b[2] == 0x5C && b[3] == 0x24)
        || (b[0] == 0x48 && b[1] == 0x83 && b[2] == 0xEC)
        || (b[0] == 0x41 && b[1] == 0x57 && b[2] == 0x41 && b[3] == 0x56)
        || (b[0] == 0x41 && b[1] == 0x56 && b[2] == 0x41 && b[3] == 0x55)
}

/// `va` é exatamente o começo de uma função (prólogo reconhecido pelo scanner
/// do motor e nada antes dele dentro da mesma instrução).
fn entrada_de_funcao(elf: &Elf, va: u64) -> bool {
    elf.in_exec(va) && metamethod::scan::find_fn_start(elf, va) == Some(va)
}

// ---------------------------------------------------------------------------
// Comandos
// ---------------------------------------------------------------------------

/// Resolve as âncoras do `Perfil` em duas passadas (assinatura própria e,
/// depois, vizinhança das já resolvidas).
fn resolver_ancoras<'a>(
    referencia: &Elf,
    nova: &Elf,
    alvos: &[(&'a str, u64)],
) -> (Vec<Option<Achado>>, Vec<String>) {
    let mut achados: Vec<Option<Achado>> = Vec::new();
    let mut falhas: Vec<String> = Vec::new();
    for (_, va) in alvos {
        match mapear(referencia, nova, *va) {
            Ok(a) => {
                achados.push(Some(a));
                falhas.push(String::new());
            }
            Err(e) => {
                achados.push(None);
                falhas.push(e);
            }
        }
    }
    for indice in 0..alvos.len() {
        if achados[indice].is_some() {
            continue;
        }
        let (_, va) = alvos[indice];
        let bussola = alvos
            .iter()
            .enumerate()
            .filter_map(|(i, (_, outra))| {
                achados[i]
                    .as_ref()
                    .map(|a| (outra.abs_diff(va), *outra, a.va))
            })
            .min_by_key(|(dist, _, _)| *dist);
        if let Some((_, va_ref_vizinha, va_nova_vizinha)) = bussola {
            let estimativa = va_nova_vizinha.wrapping_add(va.wrapping_sub(va_ref_vizinha));
            if let Ok(a) = mapear_com_pista(referencia, nova, va, Some(estimativa)) {
                achados[indice] = Some(a);
            }
        }
    }
    (achados, falhas)
}

/// Âncoras do `Perfil` do Luaria, na ordem em que aparecem.
fn alvos_do_perfil(referencia: &Elf) -> Vec<(&'static str, u64)> {
    let perfil = perfil_da_referencia(referencia);
    println!("perfil da referência: {}", perfil.nome);
    let mut alvos: Vec<(&'static str, u64)> = Vec::new();
    for f in perfil.funcoes() {
        alvos.push((f.nome, f.va));
    }
    for (nome, f) in [
        ("getscriptbytecode", perfil.bc_decompress),
        ("getscriptclosure", perfil.bc_luau_load),
        ("bc_delete", perfil.bc_delete),
        ("namecall_direto", perfil.namecall_direto),
        ("newlclosure", perfil.newlclosure),
    ] {
        if let Some(f) = f {
            alvos.push((nome, f.va));
        }
    }
    alvos
}

/// Escolhe o Perfil embutido que corresponde ao payload de referência,
/// contando quantos prólogos batem exatamente no VA registrado. Evita mapear
/// âncoras de uma build contra o binário de outra.
fn perfil_da_referencia(elf: &Elf) -> &'static metamethod::nativas::Perfil {
    let mut melhor = metamethod::nativas::PERFIS[0];
    let mut melhor_pontos = 0;
    for p in metamethod::nativas::PERFIS {
        let mut pontos = 0;
        for f in p.funcoes() {
            if elf.bytes_at(f.va, f.prologo.len()) == Some(&f.prologo[..]) {
                pontos += 1;
            }
        }
        if pontos > melhor_pontos {
            melhor_pontos = pontos;
            melhor = p;
        }
    }
    melhor
}

fn mapa(ref_so: &str, nova_so: &str) -> Result<(), String> {
    let referencia = abrir(ref_so)?;
    let nova = abrir(nova_so)?;
    let alvos = alvos_do_perfil(&referencia);
    println!("referência {ref_so}\nnova       {nova_so}");
    println!(
        "{:<20} {:>10} {:>10} {:>5} {:>4}  {}",
        "âncora", "ref", "nova", "insn", "voto", "como"
    );
    let (achados, falhas) = resolver_ancoras(&referencia, &nova, &alvos);
    let mut ok = 0;
    for (indice, (nome, va)) in alvos.iter().enumerate() {
        match &achados[indice] {
            Some(a) => {
                ok += 1;
                println!(
                    "{nome:<20} {va:#10x} {:#10x} {:>5} {:>4}  {}",
                    a.va, a.casam, a.votos, a.como
                );
                if a.casam < INSTRUCOES {
                    println!("    prólogo: {}", prologo_bytes(&nova, a.va));
                }
            }
            None => println!(
                "{nome:<20} {va:#10x} {:>10} {:>5} {:>4}  {}",
                "-", "-", "-", falhas[indice]
            ),
        }
    }
    let mut por_endereco: BTreeMap<u64, Vec<&str>> = BTreeMap::new();
    for (indice, (nome, _)) in alvos.iter().enumerate() {
        if let Some(a) = &achados[indice] {
            por_endereco.entry(a.va).or_default().push(nome);
        }
    }
    for (endereco, nomes) in &por_endereco {
        if nomes.len() > 1 {
            println!("CONFLITO em {endereco:#x}: {} (mapeamento ambíguo)", nomes.join(", "));
        }
    }
    println!("{ok}/{} âncoras localizadas", alvos.len());
    Ok(())
}

// ---------------------------------------------------------------------------
// Layout: comparação de constantes campo a campo
// ---------------------------------------------------------------------------

/// Uma instrução já decodificada, com os números que importam para o layout.
struct Instrucao {
    canonico: String,
    texto: String,
    /// Deslocamento de memória (`[reg+0x50]`), exceto RIP-relativo e pilha.
    disp: Option<u64>,
    /// Registrador-base do acesso à memória, quando existe.
    base: Option<Register>,
    /// Imediato que não é alvo de salto.
    imm: Option<u64>,
}

/// `rsp`/`rbp` são quadro de pilha, não campo de estrutura; `rip` é relocação.
/// Deixá-los na conta enchia o relatório de `0x88 -> 0x90` que não significa nada.
fn base_ignorada(reg: Register) -> bool {
    matches!(
        reg,
        Register::RSP
            | Register::RBP
            | Register::RIP
            | Register::ESP
            | Register::EBP
            | Register::EIP
    )
}

fn nome_reg(reg: Option<Register>) -> String {
    match reg {
        Some(r) => format!("{r:?}").to_lowercase(),
        None => "abs".to_string(),
    }
}

/// As instruções de `va` até o fim da função (ou `max`).
fn decodificar(elf: &Elf, va: u64, max: usize) -> Vec<Instrucao> {
    let bytes = match elf.bytes_at(va, max * 16 + 16) {
        Some(b) => b,
        None => return Vec::new(),
    };
    let mut dec = Decoder::with_ip(64, bytes, va, DecoderOptions::NONE);
    let mut saida = Vec::new();
    while saida.len() < max && dec.can_decode() {
        let inicio = dec.position();
        let instr = dec.decode();
        if instr.is_invalid() || instr.len() == 0 {
            break;
        }
        let fim = dec.position();
        let co = dec.get_constant_offsets(&instr);
        let ramo = matches!(
            instr.flow_control(),
            FlowControl::Call
                | FlowControl::UnconditionalBranch
                | FlowControl::ConditionalBranch
                | FlowControl::IndirectBranch
        );
        let ler = |off: usize, tam: usize| -> Option<u64> {
            if tam == 0 || tam > 8 || off + tam > instr.len() {
                return None;
            }
            let mut v = 0u64;
            for (i, byte) in bytes[inicio + off..inicio + off + tam].iter().enumerate() {
                v |= (*byte as u64) << (8 * i);
            }
            Some(v)
        };
        let base = {
            let mut fabrica = InstructionInfoFactory::new();
            let info = fabrica.info(&instr);
            info.used_memory()
                .iter()
                .map(|m| m.base())
                .find(|r| *r != Register::None)
        };
        let disp = if instr.is_ip_rel_memory_operand() {
            None
        } else {
            match base {
                Some(b) if !base_ignorada(b) => {
                    ler(co.displacement_offset(), co.displacement_size())
                }
                // `lea` não acessa memória: o iced não reporta base e sobrava
                // `lea rdi,[rbp-60h]` virando "campo 0xa0". Sem base real, fora.
                _ => None,
            }
        };
        let imm = if ramo {
            None
        } else {
            ler(co.immediate_offset(), co.immediate_size())
        };
        let mut texto = String::new();
        thread_local! {
            static FORMATADOR: RefCell<NasmFormatter> = RefCell::new(NasmFormatter::new());
        }
        FORMATADOR.with(|f| f.borrow_mut().format(&instr, &mut texto));
        saida.push(Instrucao {
            canonico: canonico(&instr),
            texto,
            disp,
            base,
            imm,
        });
        if instr.flow_control() == FlowControl::Return && encerra_funcao(bytes, fim) {
            break;
        }
    }
    saida
}

/// Alinhamento por maior subsequência comum dos textos canônicos: tolera
/// instruções inseridas/removidas pela recompilação sem desalinhar o resto.
fn alinhar(referencia: &[Instrucao], nova: &[Instrucao]) -> Vec<(usize, usize)> {
    let (n, m) = (referencia.len(), nova.len());
    let mut dp = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if referencia[i].canonico == nova[j].canonico {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }
    let (mut i, mut j) = (0usize, 0usize);
    let mut pares = Vec::new();
    while i < n && j < m {
        if referencia[i].canonico == nova[j].canonico {
            pares.push((i, j));
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    pares
}

/// Um par campo-antigo → campo-novo aceito dentro de uma função.
struct Campo {
    base: String,
    velho: u64,
    novo: u64,
    fortes: usize,
    fracos: usize,
    como: &'static str,
    exemplo: String,
}

#[derive(Default, Clone)]
struct Voto {
    fortes: usize,
    fracos: usize,
    exemplo: String,
}

/// `layout <ref.so> <nova.so>`: quais constantes de campo mudaram entre builds.
///
/// É o que evita remedir o `lua_State` no cliente: alinhando as funções já
/// mapeadas, cada deslocamento antigo recebe votos do deslocamento novo, com a
/// função e a instrução que o usam como prova.
///
/// Não basta votar por número: o compilador reordena as estruturas e troca
/// registradores, e o alinhamento textual casa `mov rax,[rbx+0x20]` (top) com
/// `mov rcx,[rbx+0x70]` (ci) só porque os dois viraram `mov r?,[rbx+#]`. Por
/// isso a votação é fechada por (função, registrador-base) numa bijeção: cada
/// campo antigo aponta para um único campo novo e vice-versa, e o destino mais
/// votado ganha. Um voto só é "forte" quando o registrador-base também se
/// manteve — se o compilador trocou o registrador do objeto, o par é suspeito.
fn layout(ref_so: &str, nova_so: &str) -> Result<(), String> {
    let referencia = abrir(ref_so)?;
    let nova = abrir(nova_so)?;
    let alvos = alvos_do_perfil(&referencia);
    let (achados, _) = resolver_ancoras(&referencia, &nova, &alvos);

    let mut por_funcao: BTreeMap<&str, Vec<Campo>> = BTreeMap::new();
    let mut agregado: BTreeMap<u64, BTreeMap<u64, Voto>> = BTreeMap::new();
    let mut imm: BTreeMap<u64, BTreeMap<u64, Voto>> = BTreeMap::new();
    let mut funcoes = 0usize;
    let mut descartados = 0usize;

    for (indice, (nome, va_ref)) in alvos.iter().enumerate() {
        let Some(a) = &achados[indice] else {
            continue;
        };
        if a.casam < 6 {
            continue;
        }
        funcoes += 1;
        let antes = decodificar(&referencia, *va_ref, 64);
        let depois = decodificar(&nova, a.va, 64);

        // (base, deslocamento antigo) -> novo -> (fortes, fracos, prova)
        let mut bruto: BTreeMap<(String, u64), BTreeMap<u64, (usize, usize, String)>> =
            BTreeMap::new();
        for (i, j) in alinhar(&antes, &depois) {
            let (velho, novo) = (&antes[i], &depois[j]);
            if let (Some(dv), Some(dn)) = (velho.disp, novo.disp) {
                let base = nome_reg(velho.base);
                let forte = velho.base == novo.base;
                let e = bruto.entry((base, dv)).or_default().entry(dn).or_default();
                if forte {
                    e.0 += 1;
                } else {
                    e.1 += 1;
                }
                if e.2.is_empty() {
                    e.2 = format!("`{}` -> `{}`", velho.texto, novo.texto);
                }
            }
            if let (Some(a), Some(b)) = (velho.imm, novo.imm) {
                let e = imm.entry(a).or_default().entry(b).or_default();
                e.fortes += 1;
                if e.exemplo.is_empty() {
                    e.exemplo = format!("{nome}: `{}` -> `{}`", velho.texto, novo.texto);
                }
            }
        }

        // Bijeção por base: o destino que mais votos levou fica com ele.
        let mut por_base: BTreeMap<String, Vec<(u64, u64, usize, usize, String)>> = BTreeMap::new();
        for ((base, velho), novos) in &bruto {
            for (novo, (fortes, fracos, prova)) in novos {
                por_base.entry(base.clone()).or_default().push((
                    *velho,
                    *novo,
                    *fortes,
                    *fracos,
                    prova.clone(),
                ));
            }
        }

        let mut campos: Vec<Campo> = Vec::new();
        for (base, mut candidatos) in por_base {
            candidatos.sort_by(|a, b| {
                b.2.cmp(&a.2)
                    .then((b.2 + b.3).cmp(&(a.2 + a.3)))
                    .then(a.0.abs_diff(a.1).cmp(&b.0.abs_diff(b.1)))
            });
            let todos_velhos: Vec<u64> = candidatos.iter().map(|c| c.0).collect();
            let todos_novos: Vec<u64> = candidatos.iter().map(|c| c.1).collect();
            let mut usados: Vec<u64> = Vec::new();
            for (velho, novo, fortes, fracos, prova) in candidatos {
                let repetido = usados.contains(&novo)
                    || campos
                        .iter()
                        .any(|c| c.base == base && c.velho == velho);
                if repetido {
                    descartados += 1;
                    continue;
                }
                usados.push(novo);
                campos.push(Campo {
                    base: base.clone(),
                    velho,
                    novo,
                    fortes,
                    fracos,
                    como: if fortes > 0 { "forte" } else { "fraco" },
                    exemplo: prova,
                });
            }
            // Eliminação: se sobrou exatamente um campo antigo e um novo na mesma
            // base, eles são o par — é assim que `ci` (0x08) aparece quando o
            // compilador troca os registradores e o casamento textual cruza os
            // dois. Vale menos que um voto e por isso vem marcado.
            let restantes_velhos: Vec<u64> = todos_velhos
                .iter()
                .copied()
                .filter(|v| !campos.iter().any(|c| c.base == base && c.velho == *v))
                .collect();
            let restantes_novos: Vec<u64> = todos_novos
                .iter()
                .copied()
                .filter(|v| !usados.contains(v))
                .collect();
            if restantes_velhos.len() == 1 && restantes_novos.len() == 1 {
                campos.push(Campo {
                    base: base.clone(),
                    velho: restantes_velhos[0],
                    novo: restantes_novos[0],
                    fortes: 0,
                    fracos: 0,
                    como: "eliminação",
                    exemplo: "únicos restantes nesta base".to_string(),
                });
            }
        }

        for c in &campos {
            let v = agregado.entry(c.velho).or_default().entry(c.novo).or_default();
            v.fortes += c.fortes;
            v.fracos += c.fracos;
            if v.exemplo.is_empty() {
                v.exemplo = format!("{nome}: {}", c.exemplo);
            }
        }
        if !campos.is_empty() {
            por_funcao.insert(nome, campos);
        }
    }

    println!(
        "{funcoes} funções alinhadas; {descartados} pares descartados pela bijeção\n"
    );
    println!("== provas por função (campo antigo -> novo, base do acesso)");
    for (nome, campos) in &por_funcao {
        println!("  {nome}");
        for c in campos {
            println!(
                "    [{}] {:#06x} -> {:#06x}  {:>2}v {:<10} {}",
                c.base,
                c.velho,
                c.novo,
                c.fortes + c.fracos,
                c.como,
                c.exemplo
            );
        }
    }
    println!();

    imprimir_votos("deslocamento de campo (agregado)", &agregado);
    imprimir_votos("imediato", &imm);
    imprimir_campos_conhecidos(&referencia, &por_funcao);
    Ok(())
}

/// Campos que o Luaria usa no 3222, com as funções que os provam. Só entra aqui
/// o que o código da ponte ou o `.S` das nativas realmente lê; campo sem prova
/// aparece como `?` em vez de ser adivinhado. A base é a do 3222 (medida), para
/// não confundir `[rax+4]` do `Closure` com `[r12+4]` do `lua_State`.
const CAMPOS_3222: &[(&str, &str, u64, &str, &[&str])] = &[
    ("lua_State", "ci", 0x08, "rbx", &["lua_getmetatable"]),
    ("lua_State", "global", 0x18, "rbx", &["lua_getmetatable", "lua_createtable"]),
    ("lua_State", "top", 0x20, "rbx", &["lua_getmetatable", "lua_setmetatable"]),
    ("lua_State", "base", 0x28, "rbx", &["lua_getmetatable", "lua_setupvalue"]),
    ("lua_State", "namecall", 0x60, "rbx", &["namecall_direto"]),
    ("Closure", "isC", 0x03, "rax", &["newlclosure"]),
    ("Closure", "preload", 0x04, "rax", &["newlclosure"]),
    ("Closure", "stacksize", 0x05, "rax", &["newlclosure"]),
    ("Closure", "nupvalues", 0x06, "rax", &["newlclosure"]),
    ("Closure", "env", 0x10, "rax", &["newlclosure"]),
    ("Closure", "p", 0x18, "rax", &["newlclosure"]),
    ("Closure", "uprefs", 0x20, "rax", &["newlclosure"]),
];

/// Tabela final só quando a referência é o 3222: é o único mapa que o Luaria já
/// mediu, então é o que dá para nomear sem inventar.
fn imprimir_campos_conhecidos(referencia: &Elf, por_funcao: &BTreeMap<&str, Vec<Campo>>) {
    let perfil = metamethod::nativas::PERFIS[1];
    let e_3222 = referencia
        .bytes_at(perfil.getmetatable.va, 8)
        .map(|b| b == &perfil.getmetatable.prologo[..8])
        .unwrap_or(false);
    if !e_3222 {
        return;
    }
    println!("== campos que o Luaria usa no 3222 -> build nova (só com prova)");
    for (estrutura, campo, antigo, base, provadores) in CAMPOS_3222 {
        let mut achado: Option<(u64, usize, &str)> = None;
        let mut conflito = false;
        for f in *provadores {
            let Some(campos) = por_funcao.get(f) else {
                continue;
            };
            let melhor = campos
                .iter()
                .filter(|c| c.velho == *antigo && c.base == *base)
                .max_by_key(|c| c.fortes + c.fracos);
            if let Some(c) = melhor {
                match achado {
                    Some((novo, _, _)) if novo != c.novo => conflito = true,
                    Some(_) => {}
                    None => achado = Some((c.novo, c.fortes + c.fracos, f)),
                }
            }
        }
        match achado {
            Some((novo, n, f)) => println!(
                "  {estrutura:<11} {campo:<11} {antigo:#06x} -> {novo:#06x}  {n:>2}v  ({f}){}",
                if conflito { "  CONFLITO" } else { "" }
            ),
            None => println!(
                "  {estrutura:<11} {campo:<11} {antigo:#06x} ->      ?  sem prova"
            ),
        }
    }
    println!();
}

fn imprimir_votos(titulo: &str, votos: &BTreeMap<u64, BTreeMap<u64, Voto>>) {
    println!("== {titulo}");
    for (antigo, novos) in votos {
        let total: usize = novos.values().map(|v| v.fortes + v.fracos).sum();
        if total < 2 {
            continue;
        }
        let mudou = !(novos.len() == 1 && novos.contains_key(antigo));
        let marca = if mudou { "MUDOU" } else { "igual" };
        println!("  {antigo:#06x} ({total:>2} votos) {marca}");
        for (novo, v) in novos {
            println!(
                "      -> {novo:#06x}  {:>2}x forte {:>2}x fraco  {}",
                v.fortes, v.fracos, v.exemplo
            );
        }
    }
    println!();
}

fn sig(ref_so: &str, va: u64, n: usize, nova_so: &str) -> Result<(), String> {
    let referencia = abrir(ref_so)?;
    let nova = abrir(nova_so)?;
    let s = assinatura(&referencia, va, n)?;
    let total = s.insns.len();
    let inteira = s.janela(0, total);
    println!(
        "âncora {va:#x}: {total} instruções até o ret, {} bytes ({:.0}% fixos)",
        inteira.pat.len(),
        100.0 * s.bytes_fixos(&inteira) as f64 / inteira.pat.len() as f64
    );
    for instr in s.insns.iter().take(8) {
        println!("  {:#x}: {}", instr.ip(), canonico(instr));
    }
    match procurar(&nova, &inteira) {
        Ok(achados) if achados.is_empty() => println!("assinatura inteira: 0 candidatos"),
        Ok(achados) => {
            for (alvo, casam) in achados.iter().take(6) {
                println!("  candidato {alvo:#x}: canônico {casam}/{total}");
            }
        }
        Err(e) => println!("  {e}"),
    }
    match mapear(&referencia, &nova, va) {
        Ok(a) => {
            println!(
                "mapa: {:#x} (casam {}/{total}, {} votos, {})",
                a.va, a.casam, a.votos, a.como
            );
            if s.insns.get(a.casam).is_some() {
                println!(
                    "  divergiu em {:#x}: esperado `{}`",
                    s.insns[a.casam].ip(),
                    canonico(&s.insns[a.casam])
                );
                let janela = conferir_janelas(&nova, a.va, &s);
                if let Some((i, texto)) = janela {
                    println!("  na build nova: `{texto}` (instrução {i} do início)");
                }
            }
            println!("  prólogo: {}", prologo_bytes(&nova, a.va));
        }
        Err(e) => println!("mapa: {e}"),
    }
    Ok(())
}

/// Primeira instrução da build nova que difere da referência, para leitura
/// humana do que mudou.
fn conferir_janelas(elf: &Elf, va: u64, s: &Assinatura) -> Option<(usize, String)> {
    let bytes = elf.bytes_at(va, s.insns.len() * 16 + 16)?;
    let mut dec = Decoder::with_ip(64, bytes, va, DecoderOptions::NONE);
    for i in 0..s.insns.len() {
        if !dec.can_decode() {
            return Some((i, "<fim do código>".into()));
        }
        let instr = dec.decode();
        if canonico(&instr) != canonico(&s.insns[i]) {
            return Some((i, canonico(&instr)));
        }
    }
    None
}

/// Pontes de alocador do Mocktail: lidas do sidecar HostAbi da build de
/// referência (`/usr/share/mocktail/metadata/roblox_host_abi_reference.json`).
fn bridges(sidecar: &str, ref_so: &str, nova_so: &str) -> Result<(), String> {
    let referencia = abrir(ref_so)?;
    let nova = abrir(nova_so)?;
    let json: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(sidecar).map_err(|e| format!("{sidecar}: {e}"))?,
    )
    .map_err(|e| format!("{sidecar}: {e}"))?;
    let vazio = Vec::new();
    let entradas = json["profile"]["bridge_entries"]
        .as_array()
        .unwrap_or(&vazio);
    if entradas.is_empty() {
        return Err("sidecar sem profile.bridge_entries".into());
    }
    let mut pontes = Vec::new();
    for e in entradas {
        let label = e["label"].as_str().ok_or("bridge sem label")?;
        let rva = e["rva"]
            .as_str()
            .and_then(parse_num)
            .ok_or_else(|| format!("rva inválido em {label}"))?;
        match mapear(&referencia, &nova, rva) {
            Ok(a) => {
                println!(
                    "{label:<24} {rva:#10x} -> {:#10x}  casam {:>2}  {} votos  {}",
                    a.va, a.casam, a.votos, a.como
                );
                pontes.push(serde_json::json!({
                    "rva": format!("{:#x}", a.va),
                    "label": label,
                    "kind": e["kind"],
                }));
            }
            Err(err) => println!("{label:<24} {rva:#10x} ->          ?  {err}"),
        }
    }
    let saida = serde_json::json!({ "bridge_entries": pontes });
    println!("\n{}", serde_json::to_string_pretty(&saida).map_err(|e| e.to_string())?);
    Ok(())
}

/// Reconstrói o `.init_array` a partir das relocações RELATIVE (o arquivo
/// guarda zeros e o valor real é o addend) e, se alvos forem dados, diz em que
/// índice cada um aparece. É o que o derivador do Mocktail lê para casar os
/// papéis de construtor.
fn initarray(so: &str, alvos: &[String]) -> Result<(), String> {
    let elf = abrir(so)?;
    let secao = elf
        .section(".init_array")
        .ok_or_else(|| "build sem seção .init_array".to_string())?;
    let ini = secao.addr;
    let fim = ini + secao.size;
    let mut valores: BTreeMap<u64, u64> = BTreeMap::new();
    let todas = elf.relativas();
    for r in &todas {
        if r.va >= ini && r.va < fim {
            valores.insert(r.va, r.addend);
        }
    }
    if valores.is_empty() {
        // Diagnóstico: mostra onde as relocações realmente estão.
        let perto: Vec<String> = todas
            .iter()
            .filter(|r| r.va.abs_diff(ini) < 0x400000)
            .take(6)
            .map(|r| format!("{:#x}->{:#x}", r.va, r.addend))
            .collect();
        println!(
            "{} relocações no total; perto do .init_array: {}",
            todas.len(),
            perto.join(" ")
        );
    }
    let n = (secao.size / 8) as usize;
    println!(".init_array {ini:#x}..{fim:#x}  ({n} entradas, {} preenchidas)", valores.len());
    let primeiras: Vec<String> = (0..n.min(12))
        .filter_map(|i| valores.get(&(ini + 8 * i as u64)).map(|v| format!("[{i}]={v:#x}")))
        .collect();
    println!("primeiras: {}", primeiras.join(" "));
    let mut alvo_idx: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
    for (i, va) in (0..n).map(|i| (i, ini + 8 * i as u64)) {
        if let Some(v) = valores.get(&va) {
            for a in alvos {
                if let Some(x) = parse_num(a) {
                    if x == *v {
                        alvo_idx.entry(x).or_default().push(i);
                    }
                }
            }
        }
    }
    for a in alvos {
        match parse_num(a) {
            Some(x) => println!("{x:#x}: índice {:?}", alvo_idx.get(&x)),
            None => println!("{a}: alvo inválido"),
        }
    }
    Ok(())
}

fn abrir(caminho: &str) -> Result<Elf, String> {
    Elf::open(caminho).map_err(|e| format!("{caminho}: {e}"))
}

/// Mapeia todas as assinaturas que o derivador HostAbi do Mocktail usa:
/// as 6 pontes de alocador mais as âncoras de dados/init do sidecar de
/// referência. Diferente do `bridges`, aceita uma pista de vizinhança para
/// funções pequenas que foram recompiladas (ex.: `allocate` fica encostada na
/// `small-allocate`). O resultado é o candidato para um future override; nada
/// aqui altera a build.
fn sidecar(sidecar: &str, ref_so: &str, nova_so: &str) -> Result<(), String> {
    let referencia = abrir(ref_so)?;
    let nova = abrir(nova_so)?;
    let json: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(sidecar).map_err(|e| format!("{sidecar}: {e}"))?,
    )
    .map_err(|e| format!("{sidecar}: {e}"))?;
    let vazio = Vec::new();
    let perfil = &json["profile"];
    let ancoras = &json["derivation_anchors"];
    let mut specs: Vec<(String, u64, usize)> = Vec::new();
    for e in perfil["bridge_entries"].as_array().unwrap_or(&vazio) {
        let label = e["label"].as_str().ok_or("bridge sem label")?;
        let rva = e["rva"]
            .as_str()
            .and_then(parse_num)
            .ok_or_else(|| format!("rva inválido em {label}"))?;
        // `usable-size` é uma folha de 18 instruções; as outras pontes usam 24.
        let n = if label == "usable-size" { 18 } else { 24 };
        specs.push((label.to_string(), rva, n));
    }
    let sementes = &perfil["data_seeds"];
    let bootstrap = &perfil["native_pre_jni_bootstrap"];
    let construtores = &ancoras["constructor_rvas"];
    let mut add = |nome: &str, valor: &serde_json::Value, n: usize| -> Result<(), String> {
        let rva = valor
            .as_str()
            .and_then(parse_num)
            .ok_or_else(|| format!("rva inválido em {nome}"))?;
        specs.push((nome.to_string(), rva, n));
        Ok(())
    };
    add("arena-initializer", &sementes["arena_initializer"], 24)?;
    add(
        "allocator-thread-initializer",
        &sementes["allocator_thread_initializer"],
        19,
    )?;
    add(
        "registry-initializer",
        &bootstrap["registry_initializer"],
        20,
    )?;
    add(
        "allocator-object-initializer",
        &ancoras["allocator_object_initializer_rva"],
        19,
    )?;
    add(
        "empty-string-initializer",
        &ancoras["empty_string_initializer_rva"],
        23,
    )?;
    add(
        "jni-singleton-initializer",
        &ancoras["jni_singleton_initializer_rva"],
        11,
    )?;
    for papel in ["2", "3", "4"] {
        let nome = format!("constructor-{papel}");
        add(&nome, &construtores[papel], 24)?;
    }

    let mut achados: BTreeMap<String, Achado> = BTreeMap::new();
    let mut falhas: Vec<(String, u64, usize, String)> = Vec::new();
    for (nome, rva, n) in &specs {
        match mapear_n(&referencia, &nova, *rva, None, *n) {
            Ok(a) => {
                achados.insert(nome.clone(), a);
            }
            Err(e) => falhas.push((nome.clone(), *rva, *n, e)),
        }
    }
    // Segunda passada: para quem falhou, estima o endereço pelo vizinho mais
    // próximo já mapeado (o layout do lapi mantém funções pequenas juntas).
    let mut por_pista = std::collections::BTreeSet::new();
    for (nome, rva, n, _) in &falhas {
        let mut vizinho: Option<(u64, u64)> = None; // (distância, candidato)
        for (outro, a) in &achados {
            let outra_rva = specs
                .iter()
                .find(|(s, _, _)| s == outro)
                .map(|(_, r, _)| *r)
                .unwrap_or(0);
            let dist = rva.abs_diff(outra_rva);
            if dist < 0x40000 && vizinho.is_none_or(|(d, _)| dist < d) {
                let estimado = (a.va as i64 + (*rva as i64 - outra_rva as i64)) as u64;
                vizinho = Some((dist, estimado));
            }
        }
        if let Some((_, pista)) = vizinho {
            if let Ok(a) = mapear_n(&referencia, &nova, *rva, Some(pista), *n) {
                por_pista.insert(nome.clone());
                achados.insert(nome.clone(), a);
            }
        }
    }
    let mut saida = serde_json::Map::new();
    for (nome, rva, _) in &specs {
        match achados.get(nome) {
            Some(a) => {
                let nota = if por_pista.contains(nome) { " (pista)" } else { "" };
                println!(
                    "{nome:<28} {rva:#10x} -> {:#10x}  casam {:>2}  {} votos  {}{nota}",
                    a.va, a.casam, a.votos, a.como
                );
                saida.insert(
                    nome.clone(),
                    serde_json::json!({ "rva": format!("{:#x}", a.va), "casam": a.casam }),
                );
            }
            None => println!("{nome:<28} {rva:#10x} ->          ?  não mapeado"),
        }
    }
    println!(
        "\n{} de {} assinaturas mapeadas",
        achados.len(),
        specs.len()
    );
    println!(
        "\n{}",
        serde_json::to_string_pretty(&serde_json::Value::Object(saida))
            .map_err(|e| e.to_string())?
    );
    Ok(())
}

/// Procura o campo de "security bits" do `global_State`.
///
/// A ideia vem do Luau-Violation-Reader: o Roblox guarda três bits de violação
/// (28 vm-operand, 29 gc-object, 30 bytecode-sig) num campo 32-bit do
/// `global_State`. Aqui procuramos instruções que testam/alteram essas máscaras
/// (`0x1000_0000`, `0x2000_0000`, `0x4000_0000`) sobre `[G + disp]`, onde `G`
/// foi carregado de `[L + l_global]` no mesmo bloco reto. Cada acerto vota em
/// `(l_global, disp)`; o par mais votado é o campo.
fn seguranca(so: &str, l_globais: &[u64]) -> Result<(), String> {
    let elf = abrir(so)?;
    let mut votos: BTreeMap<(u64, u64), usize> = BTreeMap::new();
    let mut exemplos: BTreeMap<(u64, u64), Vec<String>> = BTreeMap::new();
    let mut fmt = NasmFormatter::new();
    let mut total: u64 = 0;
    // SEGURANCA_DISP=0x630 lista TODO acesso (leitura ou escrita) a [G+disp].
    let filtro: Option<u64> = std::env::var("SEGURANCA_DISP")
        .ok()
        .and_then(|v| u64::from_str_radix(v.trim().trim_start_matches("0x"), 16).ok());
    let mut todos: Vec<String> = Vec::new();

    for (ini, fim) in elf.exec_ranges() {
        let len = (fim - ini) as usize;
        let Some(bytes) = elf.bytes_at(ini, len) else { continue };
        let mut dec = Decoder::with_ip(64, bytes, ini, DecoderOptions::NONE);
        // reg -> (reg de onde veio, deslocamento), dentro do bloco reto atual
        let mut origem: BTreeMap<Register, (Register, u64)> = BTreeMap::new();
        while dec.can_decode() {
            let instr = dec.decode();
            total += 1;
            if instr.is_invalid() {
                continue;
            }
            if instr.flow_control() != FlowControl::Next {
                origem.clear();
            }
            if instr.mnemonic() == Mnemonic::Mov && instr.op_count() == 2 && instr.op0_kind() == OpKind::Register {
                let dst = instr.op_register(0);
                match instr.op1_kind() {
                    OpKind::Memory
                        if instr.memory_base() != Register::None && instr.memory_index() == Register::None =>
                    {
                        origem.insert(dst, (instr.memory_base(), instr.memory_displacement64()));
                    }
                    OpKind::Register => {
                        let src = instr.op_register(1);
                        match origem.get(&src).copied() {
                            Some(v) => {
                                origem.insert(dst, v);
                            }
                            None => {
                                origem.remove(&dst);
                            }
                        }
                    }
                    _ => {
                        origem.remove(&dst);
                    }
                }
            }
            let mut mascara = 0u32;
            for i in 0..instr.op_count() {
                if instr.op_kind(i) == OpKind::Immediate32 {
                    let v = instr.immediate32();
                    if v & 0x7000_0000 != 0 {
                        mascara |= v & 0x7000_0000;
                    }
                }
            }
            if mascara == 0 && filtro.is_none() {
                continue;
            }
            for i in 0..instr.op_count() {
                if instr.op_kind(i) != OpKind::Memory
                    || instr.memory_index() != Register::None
                    || instr.memory_base() == Register::None
                {
                    continue;
                }
                let disp = instr.memory_displacement64();
                let Some((_, ldisp)) = origem.get(&instr.memory_base()) else { continue };
                if !l_globais.contains(ldisp) {
                    continue;
                }
                if let Some(d) = filtro {
                    if disp == d {
                        let mut texto = String::new();
                        fmt.format(&instr, &mut texto);
                        todos.push(format!("L+{ldisp:#x}: {texto}  ({:#x})", instr.ip()));
                    }
                }
                if mascara == 0 {
                    continue;
                }
                let chave = (*ldisp, disp);
                *votos.entry(chave).or_insert(0) += 1;
                let lista = exemplos.entry(chave).or_default();
                if lista.len() < 3 {
                    let mut texto = String::new();
                    fmt.format(&instr, &mut texto);
                    lista.push(format!("{:#x}: {texto}", instr.ip()));
                }
            }
        }
    }

    println!("{total} instruções decodificadas em {}", so);
    if let Some(d) = filtro {
        println!("\ntodos os acessos a [G+{d:#x}] ({}):", todos.len());
        for t in &todos {
            println!("  {t}");
        }
    }
    let mut pares: Vec<((u64, u64), usize)> = votos.into_iter().collect();
    pares.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    if pares.is_empty() {
        println!("nenhum candidato (máscaras 28-30 sobre [G+disp] com G de [L+l_global])");
        return Ok(());
    }
    println!("\n{:<10} {:<10} {:>6}  exemplos", "l_global", "disp", "votos");
    for ((lg, disp), n) in pares.iter().take(15) {
        println!("{lg:<#10x} {disp:<#10x} {n:>6}", lg = lg, disp = disp);
        for ex in &exemplos[&(*lg, *disp)] {
            println!("             {ex}");
        }
    }
    Ok(())
}

/// `versao <so>`: extrai do `luau_load` as versões de bytecode e de tipos que o
/// cliente aceita. A prova é o site de erro que formata
/// `"%s: bytecode version mismatch (expected [%d..%d], got %d)"`: a string em
/// `.rodata` é achada, o `lea rsi,[rip+…]` que a referencia é o xref, e os
/// imediatos carregados em `ecx`/`r8d` antes do `call` são `MIN`/`MAX`.
fn versao(so: &str) -> Result<(), String> {
    let elf = abrir(so)?;
    let casos = [
        ("bytecode", "%s: bytecode version mismatch (expected [%d..%d], got %d)"),
        ("tipos", "%s: bytecode type version mismatch (expected [%d..%d], got %d)"),
    ];
    for (rotulo, texto) in casos {
        match versao_aceita(&elf, texto.as_bytes())? {
            Some((str_addr, xref, min, max)) => println!(
                "{rotulo}: aceita [{min}..{max}]  (string @{str_addr:#x}, xref @{xref:#x})"
            ),
            None => println!("{rotulo}: \"{texto}\" não encontrada nesta build"),
        }
    }
    Ok(())
}

/// `refs <so> <va>`: chamadores e referências de dados a um endereço, a partir
/// da mesma tabela de xrefs que o motor usa em runtime. É o começo do gráfico
/// de chamadas quando se segue um reader suspeito até a telemetria.
/// Relocações RELATIVE na faixa [va, va + n*8): reconstitui ponteiros de
/// vtables/tabelas que no arquivo estão zerados.
fn relocs(so: &str, va: u64, n: u64) -> Result<(), String> {
    let elf = abrir(so)?;
    let fim = va.saturating_add(n.saturating_mul(8));
    let mut achou = 0;
    for r in elf.relativas() {
        if r.va >= va && r.va < fim {
            println!("{:#x} -> {:#x}", r.va, r.addend);
            achou += 1;
        }
    }
    println!("{achou} relocação(ões) em [{va:#x}, {fim:#x})");
    Ok(())
}

fn refs(so: &str, alvo: u64) -> Result<(), String> {
    let elf = abrir(so)?;
    let tabela = metamethod::xref::XrefTable::build(&elf);
    let (chamadas, dados) = tabela.total();
    println!("{so}: {chamadas} chamadas/saltos, {dados} referências de dados");
    let chamadores = tabela.chamadores(alvo);
    println!("\nchamadores de {alvo:#x} ({}):", chamadores.len());
    for f in &chamadores {
        println!("  {f:#x}");
    }
    let referencias = tabela.referencias(alvo);
    println!("\nreferências de dados a {alvo:#x} ({}):", referencias.len());
    for f in &referencias {
        println!("  {f:#x}");
    }
    Ok(())
}

fn versao_aceita(elf: &Elf, texto: &[u8]) -> Result<Option<(u64, u64, u32, u32)>, String> {
    let rodata = elf.section(".rodata").ok_or_else(|| "build sem .rodata".to_string())?;
    let dados = elf
        .bytes_at(rodata.addr, rodata.size as usize)
        .ok_or_else(|| ".rodata fora dos bytes do arquivo".to_string())?;
    let Some(pos) = memchr::memmem::find(dados, texto) else {
        return Ok(None);
    };
    let str_addr = rodata.addr + pos as u64;

    let text = elf.section(".text").ok_or_else(|| "build sem .text".to_string())?;
    let codigo = elf
        .bytes_at(text.addr, text.size as usize)
        .ok_or_else(|| ".text fora dos bytes do arquivo".to_string())?;
    let mut dec = Decoder::with_ip(64, codigo, text.addr, DecoderOptions::NONE);
    // Janela aberta num `lea ... [rip+string]`: coleta MIN/MAX até o call que
    // formata o erro (ou desiste se o bloco terminar antes).
    let mut pendente: Option<(u64, Option<u32>, Option<u32>, usize)> = None;
    while dec.can_decode() {
        let instr = dec.decode();
        if instr.is_invalid() {
            continue;
        }
        if let Some((xref, min, max, restam)) = pendente.as_mut() {
            if instr.mnemonic() == Mnemonic::Mov && instr.op1_kind() == OpKind::Immediate32 {
                match instr.op0_register() {
                    Register::ECX => *min = Some(instr.immediate32()),
                    Register::R8D => *max = Some(instr.immediate32()),
                    _ => {}
                }
            }
            let fim = *restam == 0
                || matches!(
                    instr.flow_control(),
                    FlowControl::Call
                        | FlowControl::UnconditionalBranch
                        | FlowControl::ConditionalBranch
                        | FlowControl::Return
                );
            if fim {
                if let (Some(min), Some(max)) = (*min, *max) {
                    return Ok(Some((str_addr, *xref, min, max)));
                }
                pendente = None;
            } else {
                *restam -= 1;
            }
            continue;
        }
        if instr.is_ip_rel_memory_operand() && instr.ip_rel_memory_address() == str_addr {
            pendente = Some((instr.ip(), None, None, 48));
        }
    }
    Ok(None)
}

/// Roda o que o motor faz em runtime ao conectar: resolve as âncoras pela
/// tabela de xrefs (`vm::resolve_com`) e mede as tabelas de opcodes
/// embaralhados (`opcodes::achar_tabelas_luau`). Nenhum cliente é tocado.
fn resolver(so: &str) -> Result<(), String> {
    let elf = abrir(so)?;
    let tabela = metamethod::xref::XrefTable::build(&elf);
    let ancoras = metamethod::vm::resolve_com(&elf, &tabela);
    println!(
        "luau_load={:#x?}\nluau_load_wrapper={:#x?}\nmoderno={}\nlua_d_call={:#x?}\nlua_resume={:#x?}\noff_registry={:#x?}",
        ancoras.luau_load,
        ancoras.luau_load_wrapper,
        ancoras.luau_load_moderno,
        ancoras.lua_d_call,
        ancoras.lua_resume,
        ancoras.off_registry
    );
    match metamethod::opcodes::achar_tabelas_luau(&elf) {
        Ok(t) => println!("tabelas de opcodes: ok ({t:?})"),
        Err(e) => println!("tabelas de opcodes: falhou ({e})"),
    }
    Ok(())
}

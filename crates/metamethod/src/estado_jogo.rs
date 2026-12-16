//! Lógica pura da troca de jogo: quando reconectar e quais `lua_State`s ainda
//! valem a pena lembrar. Fica separada do motor para testar sem cliente.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Quanto tempo um `lua_State` rejeitado (LuaApp) fica na lista. Ao trocar de
/// lugar o cliente libera estados e o alocador reaproveita o endereço, então
/// lembrar para sempre acabaria recusando um estado de jogo legítimo.
pub const VALIDADE_REJEICAO: Duration = Duration::from_secs(20);

/// Teto da lista: acima disso o cliente está no menu e vale parar de insistir.
pub const MAX_REJEITADOS: usize = 64;

/// O que identifica uma instância do cliente. `inicio` vem do `starttime` de
/// `/proc/<pid>/stat`: o kernel reaproveita pid, então só o pid não basta.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Identidade {
    pub pid: i32,
    pub inicio: u64,
    pub base: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Motivo {
    PidNovo,
    ProcessoReaproveitado,
    PayloadRemapeado,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decisao {
    Manter,
    Reconectar(Motivo),
    /// O processo conhecido morreu e não há outro no lugar.
    ClienteSumiu,
}

/// Compara a identidade que o motor guardou com a que existe agora.
/// `atual` é a leitura de `/proc` do pid conhecido; `substituto` é um cliente
/// achado por varredura quando o conhecido não existe mais.
pub fn decidir(
    conhecida: &Identidade,
    atual: Option<&Identidade>,
    substituto: Option<&Identidade>,
) -> Decisao {
    match atual {
        Some(a) if a.pid == conhecida.pid && a.inicio != conhecida.inicio => {
            Decisao::Reconectar(Motivo::ProcessoReaproveitado)
        }
        Some(a) if a.base != conhecida.base => Decisao::Reconectar(Motivo::PayloadRemapeado),
        Some(_) => Decisao::Manter,
        None => match substituto {
            Some(_) => Decisao::Reconectar(Motivo::PidNovo),
            None => Decisao::ClienteSumiu,
        },
    }
}

/// Slots que o `luau_load` + a sonda empurram antes da execução; o resto é folga.
pub const SLOTS_CARGA: u64 = 4;
/// Folga extra somada ao `maxstacksize` do proto antes de executar.
pub const MARGEM_EXEC_SLOTS: u64 = 8;
/// `luaD_call` lança "C stack overflow" em 200 (0xc8).
pub const MAX_NCCALLS: u16 = 180;

/// Slots livres entre `top` e `stack_last`. `None` se o estado é incoerente.
pub fn slots_livres(stack: u64, top: u64, stack_last: u64) -> Option<u64> {
    if stack == 0 || stack_last < stack || top < stack || top > stack_last {
        return None;
    }
    Some((stack_last - top) / 16)
}

/// Por que não crescer a pilha: `luaD_precall` chama `luaD_growstack` quando a
/// folga não cobre `maxstacksize`, e o growstack lança erro Lua sem proteção em
/// chamada remota, derrubando a thread. O `luau_load` também empilha sem checar.
pub fn checar_folga(
    stack: u64,
    top: u64,
    stack_last: u64,
    ncalls: u16,
    necessarios: u64,
) -> Result<u64, String> {
    let Some(livres) = slots_livres(stack, top, stack_last) else {
        return Err(format!("inconsistent stack (top={top:#x} stack_last={stack_last:#x})"));
    };
    if ncalls >= MAX_NCCALLS {
        return Err(format!("nCcalls={ncalls} near the limit of {MAX_NCCALLS}"));
    }
    if livres <= necessarios {
        return Err(format!("{livres} free slots, needs more than {necessarios}"));
    }
    Ok(livres)
}

/// Memória do que já foi visto nesta conexão.
#[derive(Debug, Default)]
pub struct Estados {
    rejeitados: HashMap<u64, Instant>,
    /// VMs (`lua_State` de thread de app) rejeitadas; mesma validade que `rejeitados`.
    vms_app: HashMap<u64, Instant>,
    place_id: Option<u64>,
    novos: u32,
    repetidos: u32,
}

impl Estados {
    pub fn rejeitar(&mut self, l: u64, agora: Instant) {
        self.rejeitados.insert(l, agora);
        self.novos += 1;
    }

    pub fn rejeitar_vm(&mut self, g: u64, agora: Instant) {
        self.vms_app.insert(g, agora);
    }

    pub fn vm_rejeitada(&mut self, g: u64, agora: Instant) -> bool {
        self.vms_app
            .retain(|_, desde| agora.saturating_duration_since(*desde) < VALIDADE_REJEICAO);
        self.vms_app.contains_key(&g)
    }

    pub fn foi_rejeitado(&mut self, l: u64, agora: Instant) -> bool {
        self.descartar_vencidos(agora);
        let visto = self.rejeitados.contains_key(&l);
        if visto {
            self.repetidos += 1;
        }
        visto
    }

    /// (estados novos rejeitados, reencontros de estado já rejeitado). Se os
    /// reencontros dominam, o freio está pegando sempre as mesmas threads do app.
    pub fn contadores(&self) -> (u32, u32) {
        (self.novos, self.repetidos)
    }

    pub fn place(&self) -> Option<u64> {
        self.place_id
    }

    /// Só viu LuaApp: rejeitou algum estado e nunca viu PlaceId. Fica false
    /// depois do primeiro PlaceId, até `limpar()`.
    pub fn so_menu(&self) -> bool {
        self.place_id.is_none() && self.novos > 0
    }

    pub fn quantidade(&self) -> usize {
        self.rejeitados.len()
    }

    /// Poda os vencidos antes de contar: sem isso entradas velhas de LuaApp
    /// somavam com as novas e davam "esgotou" com poucos estados vivos.
    pub fn esgotou(&mut self, agora: Instant) -> bool {
        self.descartar_vencidos(agora);
        self.rejeitados.len() >= MAX_REJEITADOS
    }

    pub fn amostra(&self, n: usize) -> Vec<u64> {
        self.rejeitados.keys().copied().take(n).collect()
    }

    pub fn limpar(&mut self) {
        *self = Self::default();
    }

    /// Registra o PlaceId visto num estado de jogo. Mudou = trocou de lugar:
    /// todo `lua_State` lembrado pertence ao DataModel antigo.
    pub fn observar_place(&mut self, place: u64) -> bool {
        let trocou = self.place_id.is_some_and(|p| p != place);
        if trocou {
            self.rejeitados.clear();
            self.vms_app.clear();
        }
        self.place_id = Some(place);
        trocou
    }

    fn descartar_vencidos(&mut self, agora: Instant) {
        self.rejeitados
            .retain(|_, desde| agora.saturating_duration_since(*desde) < VALIDADE_REJEICAO);
    }
}

const INTERVALO_SCAN_LOG: Duration = Duration::from_secs(3);
const ATRASO_ESTABILIZACAO_JOGO: Duration = Duration::from_millis(2000);
const TIMEOUT_TRANSICAO_JOGO: Duration = Duration::from_secs(15);

/// Caminho do log ativo do cliente (`LUARIA_LOG` ou o mais recente entre os launchers suportados).
pub fn caminho_log_cliente() -> std::path::PathBuf {
    if let Ok(p) = std::env::var("LUARIA_LOG") {
        return std::path::PathBuf::from(p);
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let mut candidatos = vec![std::path::PathBuf::from("/tmp/metamethod-client.log")];
    let mut pastas = vec![
        std::path::PathBuf::from(&home)
            .join(".local/share/tipsy/app-data/com.roblox.client/files/appData/logs"),
        std::path::PathBuf::from(&home)
            .join(".var/app/space.bigrat.mocktail/data/mocktail/android/data/files/appData/logs"),
        std::path::PathBuf::from(&home).join(".local/state/mocktail/logs/sessions"),
        std::path::PathBuf::from(&home)
            .join(".var/app/org.vinegarhq.Sober/data/sober/appData/logs"),
        std::path::PathBuf::from(&home)
            .join(".var/app/org.vinegarhq.Sober/data/sober/sober_logs"),
    ];
    let cordial_profiles = std::path::PathBuf::from(&home).join(".local/share/cordial/profiles");
    if let Ok(perfis) = std::fs::read_dir(&cordial_profiles) {
        for perfil in perfis.flatten() {
            pastas.push(perfil.path().join("data/files/appData/logs"));
        }
    }
    for pasta in pastas {
        if let Ok(lista) = std::fs::read_dir(pasta) {
            candidatos.extend(
                lista
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|x| x == "log")),
            );
        }
    }
    candidatos
        .into_iter()
        .filter_map(|p| Some((std::fs::metadata(&p).ok()?.modified().ok()?, p)))
        .max_by_key(|(t, _)| *t)
        .map(|(_, p)| p)
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp/metamethod-client.log"))
}

pub fn parse_game_loaded_place(linha: &str) -> Option<u64> {
    if !linha.contains("onGameLoaded") {
        return None;
    }
    let pos = linha.find("placeId:")?;
    let resto = linha[pos + "placeId:".len()..].trim_start();
    let digitos: String = resto.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digitos.is_empty() {
        return None;
    }
    digitos.parse::<u64>().ok()
}

/// Acompanha incrementalmente o log do cliente para distinguir menu (LuaApp),
/// transição (teleporte / desconexão) e jogo carregado (`onGameLoaded: placeId:<N>`).
#[derive(Default)]
pub struct RastreadorJogo {
    caminho: Option<std::path::PathBuf>,
    deslocamento: u64,
    cauda: String,
    ultimo_scan: Option<Instant>,
    pub em_jogo: bool,
    pub em_transicao: bool,
    transicao_desde: Option<Instant>,
    pronto_em: Option<Instant>,
    place_id: Option<u64>,
}

impl RastreadorJogo {
    pub fn caminho_cacheado(&mut self) -> std::path::PathBuf {
        let precisa_scan = match (&self.caminho, self.ultimo_scan) {
            (None, _) => true,
            (Some(p), _) if !p.exists() => true,
            (_, None) => true,
            (_, Some(t)) => t.elapsed() >= INTERVALO_SCAN_LOG,
        };
        if precisa_scan {
            self.ultimo_scan = Some(Instant::now());
            let novo = caminho_log_cliente();
            if self.caminho.as_ref() != Some(&novo) {
                return novo;
            }
        }
        self.caminho.clone().unwrap_or_else(caminho_log_cliente)
    }

    pub fn em_jogo(&self) -> bool {
        self.em_jogo
    }

    pub fn em_transicao(&self) -> bool {
        self.em_transicao
    }

    pub fn place_id(&self) -> Option<u64> {
        self.place_id
    }

    pub fn pronto_para_anexar(&self) -> bool {
        self.em_jogo
            && !self.em_transicao
            && self.pronto_em.is_some_and(|t| Instant::now() >= t)
    }

    /// Para testes determinísticos sem esperar o timer de estabilização.
    pub fn forcar_pronto_para_teste(&mut self) {
        if self.em_jogo && !self.em_transicao {
            self.pronto_em = Some(Instant::now());
        }
    }

    fn processar_linha(&mut self, linha: &str, inicial: bool) -> bool {
        if linha.contains("DataModel Loading rbxasset://places/Mobile.rbxl")
            || linha.contains("leaveUGCGameInternal")
            || linha.contains("setStage: (stage:Native)")
            || linha.contains("setStage: (stage:None)")
            || linha.contains("destroyLuaApp")
            || linha.contains("nativeAppBridgeV2DestroyApp")
            || linha.contains("app: lifecycle: clean_exit_success")
        {
            self.em_jogo = false;
            self.em_transicao = false;
            self.transicao_desde = None;
            self.pronto_em = None;
            self.place_id = None;
            return false;
        }
        if linha.contains("SessionTransitionFSM] Teleported.")
            || linha.contains("! Joining game '")
            || linha.contains("Client:Disconnect")
            || linha.contains("Destroying MegaReplicator")
            || linha.contains("DisconnectClientInitiated")
        {
            self.em_transicao = true;
            if self.transicao_desde.is_none() {
                self.transicao_desde = Some(Instant::now());
            }
            self.pronto_em = None;
            return false;
        }
        if let Some(place) = parse_game_loaded_place(linha) {
            if place == 0 {
                self.em_jogo = false;
                self.em_transicao = false;
                self.transicao_desde = None;
                self.pronto_em = None;
                self.place_id = None;
                return false;
            }
            self.em_jogo = true;
            self.em_transicao = false;
            self.transicao_desde = None;
            self.place_id = Some(place);
            let agora = Instant::now();
            self.pronto_em = Some(if inicial { agora } else { agora + ATRASO_ESTABILIZACAO_JOGO });
            return true;
        }
        false
    }

    /// Devolve quantos novos eventos `onGameLoaded: placeId:<N>` (com `N > 0`) apareceram desde a última leitura.
    pub fn atualizar(&mut self, caminho: &std::path::Path) -> usize {
        use std::io::{Read, Seek, SeekFrom};

        if self.em_transicao
            && self
                .transicao_desde
                .is_some_and(|t| t.elapsed() >= TIMEOUT_TRANSICAO_JOGO)
        {
            self.em_transicao = false;
            self.em_jogo = false;
            self.transicao_desde = None;
            self.pronto_em = None;
            self.place_id = None;
        }

        let Ok(meta) = std::fs::metadata(caminho) else {
            return 0;
        };
        let tam = meta.len();
        let mudou_caminho = self.caminho.as_deref() != Some(caminho);
        if mudou_caminho {
            let inicial = self.caminho.is_none();
            self.caminho = Some(caminho.to_path_buf());
            self.cauda.clear();
            self.em_jogo = false;
            self.em_transicao = false;
            self.transicao_desde = None;
            self.pronto_em = None;
            self.place_id = None;
            if inicial {
                // Na primeira observação, lê apenas a cauda (até 64 KiB) para saber se já estamos em jogo ou no menu.
                let ini = tam.saturating_sub(65536);
                if let Ok(mut arq) = std::fs::File::open(caminho) {
                    if arq.seek(SeekFrom::Start(ini)).is_ok() {
                        let mut bytes = Vec::new();
                        if arq.read_to_end(&mut bytes).is_ok() {
                            let txt = String::from_utf8_lossy(&bytes);
                            for l in txt.lines() {
                                let _ = self.processar_linha(l, true);
                            }
                        }
                    }
                }
                self.deslocamento = tam;
                return 0;
            }
            self.deslocamento = 0;
        } else if tam < self.deslocamento {
            self.deslocamento = 0;
            self.cauda.clear();
            self.em_jogo = false;
            self.em_transicao = false;
            self.transicao_desde = None;
            self.pronto_em = None;
            self.place_id = None;
        }

        if tam == self.deslocamento {
            return 0;
        }

        let Ok(mut arq) = std::fs::File::open(caminho) else {
            return 0;
        };
        if arq.seek(SeekFrom::Start(self.deslocamento)).is_err() {
            return 0;
        }
        let mut bytes = Vec::new();
        if arq.read_to_end(&mut bytes).is_err() {
            return 0;
        }
        self.deslocamento += bytes.len() as u64;
        self.cauda.push_str(&String::from_utf8_lossy(&bytes));

        let mut novos = 0usize;
        while let Some(pos) = self.cauda.find('\n') {
            let linha = self.cauda[..pos].to_string();
            if self.processar_linha(&linha, false) {
                novos += 1;
            }
            self.cauda.drain(..=pos);
        }
        novos
    }
}

#[cfg(test)]
mod testes {
    use super::*;

    fn id(pid: i32, inicio: u64, base: u64) -> Identidade {
        Identidade { pid, inicio, base }
    }

    #[test]
    fn mesmo_processo_mantem() {
        let a = id(10, 500, 0x7000);
        assert_eq!(decidir(&a, Some(&a), None), Decisao::Manter);
    }

    #[test]
    fn pid_reaproveitado_reconecta() {
        let a = id(10, 500, 0x7000);
        let b = id(10, 900, 0x7000);
        assert_eq!(
            decidir(&a, Some(&b), None),
            Decisao::Reconectar(Motivo::ProcessoReaproveitado)
        );
    }

    #[test]
    fn base_diferente_reconecta() {
        let a = id(10, 500, 0x7000);
        let b = id(10, 500, 0x9000);
        assert_eq!(
            decidir(&a, Some(&b), None),
            Decisao::Reconectar(Motivo::PayloadRemapeado)
        );
    }

    #[test]
    fn processo_morto_com_substituto_reconecta() {
        let a = id(10, 500, 0x7000);
        let novo = id(77, 800, 0x8000);
        assert_eq!(decidir(&a, None, Some(&novo)), Decisao::Reconectar(Motivo::PidNovo));
    }

    #[test]
    fn processo_morto_sem_substituto_sumiu() {
        let a = id(10, 500, 0x7000);
        assert_eq!(decidir(&a, None, None), Decisao::ClienteSumiu);
    }

    #[test]
    fn rejeicao_vence_com_o_tempo() {
        let t0 = Instant::now();
        let mut e = Estados::default();
        e.rejeitar(0x1000, t0);
        assert!(e.foi_rejeitado(0x1000, t0 + Duration::from_secs(5)));
        assert!(!e.foi_rejeitado(0x1000, t0 + VALIDADE_REJEICAO + Duration::from_secs(1)));
        assert_eq!(e.quantidade(), 0);
    }

    #[test]
    fn troca_de_place_descarta_estados_antigos() {
        let t0 = Instant::now();
        let mut e = Estados::default();
        assert!(!e.observar_place(111));
        e.rejeitar(0x2000, t0);
        assert!(!e.observar_place(111));
        assert!(e.foi_rejeitado(0x2000, t0));
        assert!(e.observar_place(222));
        assert!(!e.foi_rejeitado(0x2000, t0));
    }

    #[test]
    fn esgota_no_limite() {
        let t0 = Instant::now();
        let mut e = Estados::default();
        for i in 0..MAX_REJEITADOS as u64 {
            assert!(!e.esgotou(t0));
            e.rejeitar(0x1000 + i * 8, t0);
        }
        assert!(e.esgotou(t0));
        e.limpar();
        assert!(!e.esgotou(t0));
    }

    #[test]
    fn vencidos_nao_contam_para_esgotar() {
        let t0 = Instant::now();
        let mut e = Estados::default();
        for i in 0..MAX_REJEITADOS as u64 {
            e.rejeitar(0x1000 + i * 8, t0);
        }
        assert!(e.esgotou(t0));
        assert!(!e.esgotou(t0 + VALIDADE_REJEICAO + Duration::from_secs(1)));
    }

    #[test]
    fn so_menu_ate_ver_um_jogo() {
        let t0 = Instant::now();
        let mut e = Estados::default();
        assert!(!e.so_menu());
        e.rejeitar(0x1000, t0);
        assert!(e.so_menu());
        assert_eq!(e.place(), None);
        e.observar_place(42);
        assert!(!e.so_menu());
        assert_eq!(e.place(), Some(42));
    }

    #[test]
    fn vm_rejeitada_vale_ate_a_validade() {
        let t0 = Instant::now();
        let mut e = Estados::default();
        e.rejeitar_vm(0x3000, t0);
        assert!(e.vm_rejeitada(0x3000, t0 + Duration::from_secs(5)));
        assert!(!e.vm_rejeitada(0x3000, t0 + VALIDADE_REJEICAO + Duration::from_secs(1)));
    }

    #[test]
    fn troca_de_place_limpa_vms() {
        let t0 = Instant::now();
        let mut e = Estados::default();
        e.observar_place(111);
        e.rejeitar_vm(0x3000, t0);
        assert!(e.observar_place(222));
        assert!(!e.vm_rejeitada(0x3000, t0));
    }

    /// Pilha com `livres` slots entre `top` e `stack_last`.
    fn pilha_com(livres: u64) -> (u64, u64, u64) {
        let stack = 0x1000;
        let stack_last = stack + 16 * (livres + 100);
        (stack, stack + 16 * 100, stack_last)
    }

    #[test]
    fn carga_com_nativas_exige_mais_de_7_livres() {
        let (s, t, l) = pilha_com(7);
        assert!(checar_folga(s, t, l, 0, SLOTS_CARGA + 3).is_err());
        let (s, t, l) = pilha_com(8);
        assert!(checar_folga(s, t, l, 0, SLOTS_CARGA + 3).is_ok());
    }

    #[test]
    fn folga_exata_e_rejeitada() {
        let (stack, top, last) = pilha_com(10);
        assert!(checar_folga(stack, top, last, 0, 10).is_err());
    }

    #[test]
    fn folga_acima_do_necessario_passa() {
        let (stack, top, last) = pilha_com(10);
        assert_eq!(checar_folga(stack, top, last, 0, 9), Ok(10));
    }

    #[test]
    fn stack_last_antes_do_top_e_erro() {
        let (stack, top, _) = pilha_com(10);
        assert!(checar_folga(stack, top, stack + 16, 0, 1).is_err());
    }

    #[test]
    fn stack_last_zero_e_erro() {
        let (stack, top, _) = pilha_com(10);
        assert!(checar_folga(stack, top, 0, 0, 1).is_err());
    }

    #[test]
    fn ncalls_no_limite_e_erro() {
        let (stack, top, last) = pilha_com(1000);
        assert!(checar_folga(stack, top, last, MAX_NCCALLS, 1).is_err());
        assert!(checar_folga(stack, top, last, MAX_NCCALLS - 1, 1).is_ok());
    }

    #[test]
    fn maxstack_mais_margem_exige_264_livres() {
        let necessarios = 255 + MARGEM_EXEC_SLOTS;
        let (stack, top, last) = pilha_com(263);
        assert!(checar_folga(stack, top, last, 0, necessarios).is_err());
        let (stack, top, last) = pilha_com(264);
        assert!(checar_folga(stack, top, last, 0, necessarios).is_ok());
    }

    #[test]
    fn contadores_separam_novos_de_repetidos() {
        let t0 = Instant::now();
        let mut e = Estados::default();
        e.rejeitar(0x1000, t0);
        assert!(e.foi_rejeitado(0x1000, t0));
        assert!(e.foi_rejeitado(0x1000, t0));
        assert!(!e.foi_rejeitado(0x2000, t0));
        assert_eq!(e.contadores(), (1, 2));
    }
}

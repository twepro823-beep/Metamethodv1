//! Poller do host para o canal jogo→host (anel descrito em `ponte_layout`).
//!
//! Protocolo de escritor único por palavra: o jogo escreve dono, g_req, g_cons,
//! tipo, len_req e flags; o host escreve h_ack, h_resp, status, len_resp e h_pulso.
//! Por isso não há atômicos: cada escrita é um writev separado, e a ordem
//! (corpo, status/len, h_resp) é o que faz o jogo ler algo completo.

use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::unix::io::AsRawFd;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle, Scope};
use std::time::{Duration, Instant};

use crate::ponte_codec::{PedidoHttp, RespostaHttp};
use crate::ponte_layout as anel;
use crate::remoto;

pub const STATUS_TIPO_DESCONHECIDO: u32 = 0xFFFF_0001;
pub const STATUS_REQ_INVALIDA: u32 = 0xFFFF_0002;
pub const STATUS_RESP_TRUNCADA: u32 = 0xFFFF_0003;
pub const STATUS_ATENDIMENTO_FALHOU: u32 = 0xFFFF_0004;

/// Cabeçalho global mais os 8 cabeçalhos de slot: o que o poller lê por passada.
const TAM_CABECALHO: usize = anel::OFF_SLOTS + anel::N_SLOTS * anel::TAM_CAB_SLOT;
const TIPOS_CONHECIDOS: [u32; 12] = [
    anel::TIPO_HTTP,
    anel::TIPO_WS,
    anel::TIPO_CLIP_ESCREVER,
    anel::TIPO_CLIP_LER,
    anel::TIPO_CONSOLE,
    anel::TIPO_FILA_TELEPORT,
    anel::TIPO_COMPILAR,
    anel::TIPO_COMPILAR_PARTE,
    anel::TIPO_COMPILAR_LER,
    anel::TIPO_FS,
    anel::TIPO_DIALOGO,
    anel::TIPO_ASSET,
];
/// Por que 100 ms: o jogo só usa h_pulso para ver que o host está vivo.
const INTERVALO_PULSO: Duration = Duration::from_millis(100);
const INTERVALO_ATIVO: Duration = Duration::from_millis(1);
const INTERVALO_OCIOSO: Duration = Duration::from_millis(20);
const JANELA_ATIVA: Duration = Duration::from_secs(2);
/// Por que 60 s: o jogo consome a resposta logo ao retomar a coroutine; slot parado por esse tempo
/// foi abandonado (ex.: script que errou no meio). Um script lento que demora mais que isso perde a resposta.
const PRAZO_CONSUMO: Duration = Duration::from_secs(60);

extern "C" {
    fn process_vm_readv(pid: i32, local: *const Iovec, liovcnt: usize, remote: *const Iovec, riovcnt: usize, flags: u64) -> isize;
    fn process_vm_writev(pid: i32, local: *const Iovec, liovcnt: usize, remote: *const Iovec, riovcnt: usize, flags: u64) -> isize;
    fn flock(fd: i32, operacao: i32) -> i32;
}

#[repr(C)]
struct Iovec {
    base: *mut u8,
    len: usize,
}

const LOCK_EX: i32 = 2;
const LOCK_NB: i32 = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RespostaPonte {
    pub status: u32,
    pub corpo: Vec<u8>,
}

impl RespostaPonte {
    fn erro(status: u32) -> Self {
        RespostaPonte { status, corpo: Vec::new() }
    }
}

#[derive(Debug)]
pub enum ErroPonte {
    Io(io::Error),
    CabecalhoInvalido,
    JaAtendido,
}

impl From<io::Error> for ErroPonte {
    fn from(e: io::Error) -> Self {
        ErroPonte::Io(e)
    }
}

struct Concluido {
    slot: usize,
    seq: u32,
    sem_resposta: bool,
    resposta: RespostaPonte,
}

pub struct Ponte {
    pid: i32,
    anel: u64,
    pulso: u32,
    ultimo_pulso: Option<Instant>,
    /// Pedidos despachados e ainda não concluídos; cada slot tem no máximo um, então <= N_SLOTS.
    em_voo: usize,
    /// Pedidos aceitos desde o início; o `Vigia` lê para saber se o jogo está ocioso.
    atendidos: Arc<AtomicUsize>,
    /// Pedidos concluídos (resposta gravada). Um HTTP lento conta como atividade
    /// até terminar; sem isso o CLI encerrava a ponte no meio do download.
    concluidos: Arc<AtomicUsize>,
    /// Por slot: (seq, instante em que o host viu Pronta sem consumo) para achar slot abandonado.
    presos: [Option<(u32, Instant)>; anel::N_SLOTS],
    prazo: Duration,
    envio: Sender<Concluido>,
    chegada: Receiver<Concluido>,
}

impl Ponte {
    pub fn nova(pid: i32, anel: u64) -> Self {
        let (envio, chegada) = mpsc::channel();
        Ponte {
            pid,
            anel,
            pulso: 0,
            ultimo_pulso: None,
            em_voo: 0,
            atendidos: Arc::default(),
            concluidos: Arc::default(),
            presos: [None; anel::N_SLOTS],
            prazo: PRAZO_CONSUMO,
            envio,
            chegada,
        }
    }

    /// Uma passada: devolve quantos pedidos foram aceitos e só retorna depois de gravar as respostas deles.
    pub fn passo(&mut self, atender: &(dyn Fn(u32, &[u8]) -> RespostaPonte + Sync)) -> Result<usize, ErroPonte> {
        thread::scope(|s| {
            let aceitos = self.passo_em(s, atender)?;
            self.esperar_voo()?;
            Ok(aceitos)
        })
    }

    /// Marca como consumida a resposta que um vigia anterior gravou e o jogo
    /// nunca leu. Sem isso o slot fica `Pronta` para sempre e o `pe` do jogo não
    /// consegue reusá-lo (ele exige `g_cons == g_req`). Só mexe em slots com
    /// `h_resp == g_req`: pedido pendente/em atendimento de um vigia vivo fica
    /// intacto, então pedir antes da ponte subir não perde a resposta.
    pub fn descartar_prontas(&mut self) -> io::Result<usize> {
        let cab = self.ler(0, TAM_CABECALHO)?;
        if cab[..8] != anel::MAGIC[..] {
            return Ok(0);
        }
        let mut n = 0;
        for slot in 0..anel::N_SLOTS {
            let c = anel::off_cab_slot(slot);
            let g_req = u32_em(&cab, c + anel::SLOT_G_REQ);
            let g_cons = u32_em(&cab, c + anel::SLOT_G_CONS);
            if g_req != 0 && u32_em(&cab, c + anel::SLOT_H_RESP) == g_req && g_cons != g_req {
                self.escrever(c + anel::SLOT_G_CONS, &g_req.to_le_bytes())?;
                n += 1;
            }
        }
        Ok(n)
    }

    /// Zera os cabeçalhos dos slots se o anel ainda for válido. Só chamar sem `Vigia` ativo no mesmo pid.
    pub fn reiniciar_slots(&mut self) -> io::Result<()> {
        self.presos = [None; anel::N_SLOTS];
        let cab = self.ler(0, 16)?;
        if cab[..8] != anel::MAGIC[..] || u32_em(&cab, anel::OFF_VERSAO) != anel::VERSAO {
            return Ok(());
        }
        self.escrever(anel::OFF_SLOTS, &[0u8; anel::N_SLOTS * anel::TAM_CAB_SLOT])
    }

    /// Os workers saem do scope, então o despacho fica dentro dele e a conclusão é feita pelo poller.
    fn passo_em<'s, 'env: 's>(
        &mut self,
        s: &'s Scope<'s, 'env>,
        atender: &'env (dyn Fn(u32, &[u8]) -> RespostaPonte + Sync + 'env),
    ) -> Result<usize, ErroPonte> {
        self.drenar()?;
        let mut aceitos = 0;
        let cab = self.ler(0, TAM_CABECALHO)?;
        if cab[..8] != anel::MAGIC[..] || u32_em(&cab, anel::OFF_VERSAO) != anel::VERSAO {
            return Err(ErroPonte::CabecalhoInvalido);
        }
        self.pulsar()?;
        for slot in 0..anel::N_SLOTS {
            let c = anel::off_cab_slot(slot);
            let g_req = u32_em(&cab, c + anel::SLOT_G_REQ);
            let situacao = anel::estado(
                g_req,
                u32_em(&cab, c + anel::SLOT_G_CONS),
                u32_em(&cab, c + anel::SLOT_H_ACK),
                u32_em(&cab, c + anel::SLOT_H_RESP),
            );
            self.soltar_se_abandonado(slot, situacao, g_req)?;
            if situacao != anel::EstadoSlot::Pendente {
                continue;
            }
            aceitos += 1;
            self.atendidos.fetch_add(1, Ordering::Relaxed);
            self.escrever(c + anel::SLOT_H_ACK, &g_req.to_le_bytes())?;

            let tipo = u32_em(&cab, c + anel::SLOT_TIPO);
            let len = u32_em(&cab, c + anel::SLOT_LEN_REQ) as usize;
            if len > anel::MAX_REQ {
                self.concluir(slot, g_req, false, RespostaPonte::erro(STATUS_REQ_INVALIDA))?;
                continue;
            }
            if !TIPOS_CONHECIDOS.contains(&tipo) {
                self.concluir(slot, g_req, false, RespostaPonte::erro(STATUS_TIPO_DESCONHECIDO))?;
                continue;
            }

            let req = self.ler(anel::off_req(slot), len)?;
            let sem_resposta = u32_em(&cab, c + anel::SLOT_FLAGS) & anel::FLAG_SEM_RESPOSTA != 0;
            self.em_voo += 1;
            let envio = self.envio.clone();
            s.spawn(move || {
                // Sem catch_unwind um pânico no atendimento deixaria o slot para sempre em voo.
                let resposta = catch_unwind(AssertUnwindSafe(|| atender(tipo, &req)))
                    .unwrap_or_else(|_| RespostaPonte::erro(STATUS_ATENDIMENTO_FALHOU));
                envio
                    .send(Concluido { slot, seq: g_req, sem_resposta, resposta })
                    .expect("poller vive enquanto o scope roda");
            });
        }
        Ok(aceitos)
    }

    /// Por que escrever g_cons aqui é seguro: o valor é o mesmo que o jogo grava ao consumir, e o
    /// jogo não reusa o slot enquanto g_cons != g_req. Resíduo: se o jogo lê a resposta exatamente
    /// nesse instante, vê o slot como cancelado e perde a resposta.
    fn soltar_se_abandonado(&mut self, slot: usize, situacao: anel::EstadoSlot, g_req: u32) -> io::Result<()> {
        if situacao != anel::EstadoSlot::Pronta {
            self.presos[slot] = None;
            return Ok(());
        }
        let agora = Instant::now();
        match self.presos[slot] {
            Some((seq, desde)) if seq == g_req => {
                if agora.duration_since(desde) >= self.prazo {
                    self.presos[slot] = None;
                    self.escrever(anel::off_cab_slot(slot) + anel::SLOT_G_CONS, &g_req.to_le_bytes())?;
                }
            }
            _ => self.presos[slot] = Some((g_req, agora)),
        }
        Ok(())
    }

    fn drenar(&mut self) -> Result<(), ErroPonte> {
        while let Ok(concluido) = self.chegada.try_recv() {
            self.finalizar(concluido)?;
        }
        Ok(())
    }

    /// Pulsa enquanto espera: sem isso um atendimento lento (HTTP > 1,5 s) faz o jogo achar que o host morreu.
    fn esperar_voo(&mut self) -> Result<(), ErroPonte> {
        while self.em_voo > 0 {
            self.pulsar()?;
            match self.chegada.recv_timeout(INTERVALO_PULSO) {
                Ok(concluido) => self.finalizar(concluido)?,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => panic!("poller vive enquanto o scope roda"),
            }
        }
        Ok(())
    }

    fn finalizar(&mut self, concluido: Concluido) -> Result<(), ErroPonte> {
        self.em_voo -= 1;
        self.concluidos.fetch_add(1, Ordering::Relaxed);
        self.concluir(concluido.slot, concluido.seq, concluido.sem_resposta, concluido.resposta)
    }

    /// Por que checar `g_cons` aqui: se o jogo cancelou durante o atendimento, ele não lê mais
    /// corpo nem status, então só o h_resp precisa sair.
    fn concluir(&self, slot: usize, seq: u32, sem_resposta: bool, resposta: RespostaPonte) -> Result<(), ErroPonte> {
        let c = anel::off_cab_slot(slot);
        let cancelado = u32_em(&self.ler(c + anel::SLOT_G_CONS, 4)?, 0) == seq;
        if !sem_resposta && !cancelado {
            self.gravar_resposta(slot, resposta)?;
        }
        self.escrever(c + anel::SLOT_H_RESP, &seq.to_le_bytes())?;
        Ok(())
    }

    fn gravar_resposta(&self, slot: usize, resposta: RespostaPonte) -> io::Result<()> {
        let (status, corpo) = if resposta.corpo.len() > anel::MAX_RESP {
            (STATUS_RESP_TRUNCADA, &resposta.corpo[..anel::MAX_RESP])
        } else {
            (resposta.status, &resposta.corpo[..])
        };
        if !corpo.is_empty() {
            self.escrever(anel::off_resp(slot), corpo)?;
        }
        // status e len_resp são 8 bytes contíguos: um writev só.
        let mut cab = [0u8; 8];
        cab[..4].copy_from_slice(&status.to_le_bytes());
        cab[4..].copy_from_slice(&(corpo.len() as u32).to_le_bytes());
        self.escrever(anel::off_cab_slot(slot) + anel::SLOT_STATUS, &cab)
    }

    fn pulsar(&mut self) -> io::Result<()> {
        let agora = Instant::now();
        if let Some(ultimo) = self.ultimo_pulso {
            if agora.duration_since(ultimo) < INTERVALO_PULSO {
                return Ok(());
            }
        }
        self.pulso = self.pulso.wrapping_add(1);
        self.ultimo_pulso = Some(agora);
        self.escrever(anel::OFF_H_PULSO, &self.pulso.to_le_bytes())
    }

    fn ler(&self, off: usize, len: usize) -> io::Result<Vec<u8>> {
        let mut buf = vec![0u8; len];
        let local = Iovec { base: buf.as_mut_ptr(), len };
        let remoto = Iovec { base: (self.anel + off as u64) as *mut u8, len };
        let n = unsafe { process_vm_readv(self.pid, &local, 1, &remoto, 1, 0) };
        checar_transferencia(n, len)?;
        Ok(buf)
    }

    fn escrever(&self, off: usize, bytes: &[u8]) -> io::Result<()> {
        let local = Iovec { base: bytes.as_ptr() as *mut u8, len: bytes.len() };
        let remoto = Iovec { base: (self.anel + off as u64) as *mut u8, len: bytes.len() };
        let n = unsafe { process_vm_writev(self.pid, &local, 1, &remoto, 1, 0) };
        checar_transferencia(n, bytes.len())
    }
}

fn checar_transferencia(n: isize, esperado: usize) -> io::Result<()> {
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    if n as usize != esperado {
        return Err(io::Error::new(ErrorKind::UnexpectedEof, "process_vm_* transferiu menos que o pedido"));
    }
    Ok(())
}

fn u32_em(bytes: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]])
}

const MAX_COMPILAR_BYTES: usize = 8 * 1024 * 1024;
const MAX_SESSOES_COMPILAR: usize = 8;

struct SessaoCompilacao {
    buf: Vec<u8>,
    recebido: usize,
    bc: Option<Vec<u8>>,
    atualizado: Instant,
}

fn sessoes_compilar() -> &'static std::sync::Mutex<std::collections::HashMap<u32, SessaoCompilacao>> {
    use std::sync::{Mutex, OnceLock};
    static SESSOES: OnceLock<Mutex<std::collections::HashMap<u32, SessaoCompilacao>>> = OnceLock::new();
    SESSOES.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

fn ler_u32_le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

fn atender_compilar_parte(req: &[u8]) -> RespostaPonte {
    if req.len() < 12 {
        return erro_texto("compile: invalid chunk header".into());
    }
    let id = ler_u32_le(req, 0);
    let total = ler_u32_le(req, 4) as usize;
    let off = ler_u32_le(req, 8) as usize;
    let dados = &req[12..];
    if total == 0 || total > MAX_COMPILAR_BYTES || off.saturating_add(dados.len()) > total {
        return erro_texto("compile: chunk out of bounds".into());
    }
    let pronto = {
        let mut mapa = sessoes_compilar().lock().unwrap();
        if !mapa.contains_key(&id) && mapa.len() >= MAX_SESSOES_COMPILAR {
            if let Some(&antigo) = mapa.iter().min_by_key(|(_, s)| s.atualizado).map(|(k, _)| k) {
                mapa.remove(&antigo);
            }
        }
        let s = mapa.entry(id).or_insert_with(|| SessaoCompilacao {
            buf: vec![0u8; total],
            recebido: 0,
            bc: None,
            atualizado: Instant::now(),
        });
        if s.buf.len() != total {
            s.buf = vec![0u8; total];
            s.recebido = 0;
            s.bc = None;
        }
        s.buf[off..off + dados.len()].copy_from_slice(dados);
        s.recebido = s.recebido.max(off + dados.len());
        s.atualizado = Instant::now();
        if s.recebido >= total {
            Some(std::mem::take(&mut s.buf))
        } else {
            None
        }
    };
    let Some(buf) = pronto else {
        return RespostaPonte { status: 201, corpo: Vec::new() };
    };
    let Ok(src) = std::str::from_utf8(&buf) else {
        sessoes_compilar().lock().unwrap().remove(&id);
        return erro_texto("compile: source is not valid UTF-8".into());
    };
    let (src_reescrito, _) = crate::remoto::resolver(src, &|_| None, &|_| false, &mut Vec::new());
    match crate::engine::compilar_para_cliente(&src_reescrito) {
        Ok(bc) if bc.len() <= anel::MAX_RESP => {
            sessoes_compilar().lock().unwrap().remove(&id);
            RespostaPonte { status: 200, corpo: bc }
        }
        Ok(bc) => {
            let total_bc = bc.len() as u32;
            let primeiro = (anel::MAX_RESP - 4).min(bc.len());
            let mut corpo = Vec::with_capacity(4 + primeiro);
            corpo.extend_from_slice(&total_bc.to_le_bytes());
            corpo.extend_from_slice(&bc[..primeiro]);
            if let Some(s) = sessoes_compilar().lock().unwrap().get_mut(&id) {
                s.bc = Some(bc);
                s.atualizado = Instant::now();
            }
            RespostaPonte { status: 206, corpo }
        }
        Err(e) => {
            sessoes_compilar().lock().unwrap().remove(&id);
            erro_texto(e)
        }
    }
}

fn atender_compilar_ler(req: &[u8]) -> RespostaPonte {
    if req.len() < 8 {
        return erro_texto("compile: invalid read header".into());
    }
    let id = ler_u32_le(req, 0);
    let off = ler_u32_le(req, 4) as usize;
    let mut mapa = sessoes_compilar().lock().unwrap();
    let Some(s) = mapa.get_mut(&id) else {
        return erro_texto("compile: session expired".into());
    };
    let Some(bc) = s.bc.as_ref() else {
        return erro_texto("compile: bytecode not ready".into());
    };
    if off >= bc.len() {
        mapa.remove(&id);
        return RespostaPonte { status: 200, corpo: Vec::new() };
    }
    let fim = (off + anel::MAX_RESP).min(bc.len());
    let fatia = bc[off..fim].to_vec();
    let completo = fim == bc.len();
    if completo {
        mapa.remove(&id);
    } else {
        s.atualizado = Instant::now();
    }
    RespostaPonte { status: if completo { 200 } else { 206 }, corpo: fatia }
}

const MAX_FILA_TELEPORT: usize = 32;

fn fila_teleport() -> &'static std::sync::Mutex<std::collections::VecDeque<String>> {
    static FILA: std::sync::OnceLock<std::sync::Mutex<std::collections::VecDeque<String>>> =
        std::sync::OnceLock::new();
    FILA.get_or_init(|| std::sync::Mutex::new(std::collections::VecDeque::new()))
}

pub fn tem_fila_teleport() -> bool {
    !fila_teleport().lock().unwrap().is_empty()
}

pub fn drenar_teleport() -> Vec<String> {
    fila_teleport().lock().unwrap().drain(..).collect()
}

fn atender_fila_teleport(req: &[u8]) -> RespostaPonte {
    if req.is_empty() {
        return erro_texto("queue_on_teleport: empty script".into());
    }
    let Ok(src) = std::str::from_utf8(req) else {
        return erro_texto("queue_on_teleport: script is not valid UTF-8".into());
    };
    let mut fila = fila_teleport().lock().unwrap();
    if fila.len() >= MAX_FILA_TELEPORT {
        fila.pop_front();
    }
    fila.push_back(src.to_string());
    RespostaPonte { status: 200, corpo: Vec::new() }
}

fn atender_fs(req: &[u8]) -> RespostaPonte {
    if req.len() < 3 {
        return erro_texto("fs: incomplete request header".into());
    }
    let op = req[0] as char;
    let tam_caminho = u16::from_le_bytes([req[1], req[2]]) as usize;
    if req.len() < 3 + tam_caminho {
        return erro_texto("fs: truncated path".into());
    }
    let Ok(rel) = std::str::from_utf8(&req[3..3 + tam_caminho]) else {
        return erro_texto("fs: path is not valid UTF-8".into());
    };
    let dados = &req[3 + tam_caminho..];
    match crate::arquivos::aplicar_direto(op, rel, dados) {
        Ok(()) => RespostaPonte { status: 200, corpo: Vec::new() },
        Err(e) => erro_texto(e),
    }
}

const MAX_CLIP: usize = 192 * 1024;

fn atender_clip_escrever(req: &[u8]) -> RespostaPonte {
    use std::io::Write;
    use std::process::{Command, Stdio};
    if req.len() > MAX_CLIP {
        return erro_texto("setclipboard: text too large (max 192 KB)".into());
    }
    let Ok(texto) = std::str::from_utf8(req) else {
        return erro_texto("setclipboard: text is not valid UTF-8".into());
    };
    let candidatos: [(&str, &[&str]); 3] = [
        ("wl-copy", &[]),
        ("xclip", &["-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
    ];
    for (programa, args) in candidatos {
        let Ok(mut filho) = Command::new(programa).args(args).stdin(Stdio::piped()).spawn() else {
            continue;
        };
        if let Some(mut entrada) = filho.stdin.take() {
            if let Err(e) = entrada.write_all(texto.as_bytes()) {
                return erro_texto(format!("{programa}: {e}"));
            }
        }
        std::thread::spawn(move || {
            let _ = filho.wait();
        });
        return RespostaPonte { status: 200, corpo: Vec::new() };
    }
    erro_texto("neither wl-copy, xclip nor xsel installed".into())
}

fn atender_clip_ler() -> RespostaPonte {
    use std::process::Command;
    let candidatos: [(&str, &[&str]); 3] = [
        ("wl-paste", &["--no-newline"]),
        ("xclip", &["-selection", "clipboard", "-o"]),
        ("xsel", &["--clipboard", "--output"]),
    ];
    for (programa, args) in candidatos {
        let Ok(out) = Command::new(programa).args(args).output() else {
            continue;
        };
        if out.status.success() {
            let mut corpo = out.stdout;
            if corpo.len() > MAX_CLIP {
                corpo.truncate(MAX_CLIP);
            }
            return RespostaPonte { status: 200, corpo };
        }
        // `wl-paste` / `xclip` saem com status 1 quando o clipboard está vazio.
        return RespostaPonte { status: 200, corpo: Vec::new() };
    }
    erro_texto("neither wl-paste, xclip nor xsel installed".into())
}

/// Atende os tipos ligados ao host. Por ora só HTTP; os demais respondem `STATUS_TIPO_DESCONHECIDO`.
/// Roda no worker do poller, então o curl pode bloquear sem travar a passada.
pub fn atender_padrao(tipo: u32, req: &[u8]) -> RespostaPonte {
    if tipo == anel::TIPO_WS {
        return crate::ws::atender_ws(req);
    }
    if tipo == anel::TIPO_FS {
        return atender_fs(req);
    }
    if tipo == anel::TIPO_DIALOGO {
        return atender_dialogo(req);
    }
    if tipo == anel::TIPO_ASSET {
        return atender_asset(req);
    }
    if tipo == anel::TIPO_CLIP_ESCREVER {
        return atender_clip_escrever(req);
    }
    if tipo == anel::TIPO_CLIP_LER {
        return atender_clip_ler();
    }
    if tipo == anel::TIPO_FILA_TELEPORT {
        return atender_fila_teleport(req);
    }
    if tipo == anel::TIPO_COMPILAR {
        let Ok(src) = std::str::from_utf8(req) else {
            return erro_texto("compile: source is not valid UTF-8".into());
        };
        let (src_reescrito, _) = crate::remoto::resolver(src, &|_| None, &|_| false, &mut Vec::new());
        return match crate::engine::compilar_para_cliente(&src_reescrito) {
            Ok(bc) if bc.len() <= anel::MAX_RESP => RespostaPonte { status: 200, corpo: bc },
            Ok(bc) => erro_texto(format!("compile: bytecode ({} bytes) exceeds bridge limit", bc.len())),
            Err(e) => erro_texto(e),
        };
    }
    if tipo == anel::TIPO_COMPILAR_PARTE {
        return atender_compilar_parte(req);
    }
    if tipo == anel::TIPO_COMPILAR_LER {
        return atender_compilar_ler(req);
    }
    if tipo != anel::TIPO_HTTP {
        return RespostaPonte::erro(STATUS_TIPO_DESCONHECIDO);
    }
    let pedido = match PedidoHttp::decodificar(req) {
        Ok(pedido) => pedido,
        Err(e) => return erro_texto(e.to_string()),
    };
    match remoto::pedir_http(&pedido) {
        Ok(resposta) => caber_no_slot(resposta),
        Err(mensagem) => erro_texto(mensagem),
    }
}

/// Corta a resposta para caber no slot e anota o tamanho real em
/// `X-Luaria-Parcial`. O Lua então pede o resto em faixas com `Range`
/// (o header vai para o curl e o servidor devolve `206`), o que permite baixar
/// arquivos maiores que o anel — o API dump do Dex++ tem 7,7 MB e o slot, 1 MB.
fn caber_no_slot(mut resposta: RespostaHttp) -> RespostaPonte {
    let mut corpo = resposta.codificar();
    if corpo.len() <= anel::MAX_RESP {
        return RespostaPonte { status: resposta.status, corpo };
    }
    let total = resposta.corpo.len();
    resposta.headers.retain(|(nome, _)| !nome.eq_ignore_ascii_case("x-luaria-parcial"));
    resposta.headers.push(("X-Luaria-Parcial".into(), total.to_string()));
    let mut corte = total.saturating_sub(corpo.len() - anel::MAX_RESP + 64);
    loop {
        resposta.corpo.truncate(corte);
        corpo = resposta.codificar();
        let sobra = corpo.len().saturating_sub(anel::MAX_RESP);
        if sobra == 0 {
            return RespostaPonte { status: resposta.status, corpo };
        }
        if corte <= sobra {
            // nem um corpo vazio com esses cabeçalhos caberia: devolve erro local
            return erro_texto("response headers too large".into());
        }
        corte -= sobra;
    }
}

/// Status 0 com a mensagem em texto puro: o Lua trata o erro sem decodificar o corpo.
fn erro_texto(mensagem: String) -> RespostaPonte {
    RespostaPonte { status: 0, corpo: mensagem.into_bytes() }
}

/// Separador dos campos nas mensagens de diálogo (unit separator).
const SEP_DIALOGO: char = '\u{1f}';

/// Roda um binário de diálogo (zenity, kdialog) e devolve o stdout sem a quebra
/// final. `None` = o programa não existe. `Some("")` = usuário cancelou.
fn rodar_dialogo(programa: &str, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new(programa)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return Some(String::new());
    }
    let texto = String::from_utf8_lossy(&out.stdout);
    Some(texto.trim_end_matches(['\n', '\r']).to_string())
}

fn atender_dialogo(req: &[u8]) -> RespostaPonte {
    let Ok(texto) = std::str::from_utf8(req) else {
        return erro_texto("dialog: request is not valid UTF-8".into());
    };
    let mut campos = texto.split(SEP_DIALOGO);
    let op = campos.next().unwrap_or("");
    let a = campos.next().unwrap_or("");
    let b = campos.next().unwrap_or("");
    let c = campos.next().unwrap_or("");

    let resposta = match op {
        "messagebox" => {
            let bandeira = match a {
                "warning" | "warn" => "--warning",
                "error" | "err" => "--error",
                "question" => "--question",
                _ => "--info",
            };
            let titulo = if b.is_empty() { "luaria" } else { b };
            let args = ["--title", titulo, "--text", c, "--no-wrap", "--width=420"];
            match rodar_dialogo("zenity", &[&[bandeira], &args[..]].concat()) {
                Some(_) => Ok(String::new()),
                None => {
                    let kargs = ["--title", titulo, "--msgbox", c];
                    match rodar_dialogo("kdialog", &kargs) {
                        Some(_) => Ok(String::new()),
                        None => Err("dialog: neither zenity nor kdialog is installed".to_string()),
                    }
                }
            }
        }
        "open" | "folder" | "save" => {
            let filtro = if a.is_empty() { "All files|*" } else { a };
            let inicial = b;
            let multiplo = c == "1";
            let mut args: Vec<String> = vec!["--file-selection".into()];
            if op == "folder" {
                args.push("--directory".into());
            }
            if op == "save" {
                args.push("--save".into());
                args.push("--confirm-overwrite".into());
            }
            if multiplo {
                args.push("--multiple".into());
                args.push("--separator=\n".into());
            }
            if op == "messagebox" {
                // inalcançável: mantido para o compilador não reclamar do match
            }
            args.push(format!("--file-filter={filtro}"));
            if !inicial.is_empty() {
                let mut caminho = inicial.to_string();
                if op != "save" && !caminho.ends_with('/') {
                    caminho.push('/');
                }
                args.push(format!("--filename={caminho}"));
            }
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            match rodar_dialogo("zenity", &refs) {
                Some(saida) => Ok(saida),
                None => {
                    let alternativa: Vec<&str> = if op == "save" {
                        vec!["--getsavefilename", inicial, filtro]
                    } else if op == "folder" {
                        vec!["--getexistingdirectory", inicial]
                    } else if multiplo {
                        vec!["--getopenfilename", inicial, filtro, "--multiple", "--separate-output"]
                    } else {
                        vec!["--getopenfilename", inicial, filtro]
                    };
                    match rodar_dialogo("kdialog", &alternativa) {
                        Some(saida) => Ok(saida),
                        None => Err("dialog: neither zenity nor kdialog is installed".to_string()),
                    }
                }
            }
        }
        outra => Err(match outra {
            "" => "dialog: missing operation".to_string(),
            _ => format!("dialog: unknown operation '{outra}'"),
        }),
    };

    match resposta {
        Ok(corpo) => RespostaPonte { status: 200, corpo: corpo.into_bytes() },
        Err(e) => erro_texto(e.into()),
    }
}

/// Servidor de conteúdo local: entrega os arquivos do workspace por HTTP para
/// o cliente carregar como asset (`getcustomasset`). Sobe uma vez por processo.
static PORTA_ASSET: std::sync::OnceLock<Option<u16>> = std::sync::OnceLock::new();

fn porta_asset() -> Option<u16> {
    *PORTA_ASSET.get_or_init(|| {
        let lista = std::net::TcpListener::bind("127.0.0.1:0").ok()?;
        let porta = lista.local_addr().ok()?.port();
        std::thread::spawn(move || {
            for fluxo in lista.incoming() {
                let Ok(mut fluxo) = fluxo else { continue };
                let raiz = crate::arquivos::raiz_padrao();
                std::thread::spawn(move || {
                    use std::io::{Read, Write};
                    let mut buf = [0u8; 4096];
                    let Ok(n) = fluxo.read(&mut buf) else { return };
                    let pedido = String::from_utf8_lossy(&buf[..n]).to_string();
                    let Some(linha) = pedido.lines().next() else { return };
                    let mut partes = linha.split_whitespace();
                    let metodo = partes.next().unwrap_or("");
                    let alvo = partes.next().unwrap_or("/");
                    if metodo != "GET" && metodo != "HEAD" {
                        let _ = fluxo.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n");
                        return;
                    }
                    let rel = alvo.trim_start_matches('/');
                    let rel = rel.split('?').next().unwrap_or("");
                    let rel = percent_decodificar(rel);
                    let Some(caminho) = crate::arquivos::resolver(&raiz, &rel) else {
                        let _ = fluxo.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n");
                        return;
                    };
                    let Ok(dados) = std::fs::read(&caminho) else {
                        let _ = fluxo.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
                        return;
                    };
                    let tipo = tipo_conteudo(&caminho);
                    let cabecalho = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {tipo}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                        dados.len()
                    );
                    let _ = fluxo.write_all(cabecalho.as_bytes());
                    if metodo == "GET" {
                        let _ = fluxo.write_all(&dados);
                    }
                    let _ = fluxo.flush();
                });
            }
        });
        Some(porta)
    })
}

fn percent_decodificar(texto: &str) -> String {
    let bytes = texto.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(a), Some(b)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(a * 16 + b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn tipo_conteudo(caminho: &std::path::Path) -> &'static str {
    match caminho.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref() {
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("bmp") => "image/bmp",
        Some("tga") => "image/x-tga",
        Some("ogg") => "audio/ogg",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("flac") => "audio/flac",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("json") => "application/json",
        Some("txt") | Some("lua") | Some("luau") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn copiar_para_content_mocktail(rel: &str) -> Option<String> {
    let raiz = crate::arquivos::raiz_padrao();
    let origem = crate::arquivos::resolver(&raiz, rel)?;
    if !origem.is_file() {
        return None;
    }
    let home = std::env::var_os("HOME")?;
    let payloads = std::path::PathBuf::from(home).join(".local/share/mocktail/payloads");
    let entradas = std::fs::read_dir(&payloads).ok()?;
    let mut content_dir = None;
    for ent in entradas.flatten() {
        let nome = ent.file_name();
        let s = nome.to_string_lossy();
        if s.starts_with("3222-") {
            let cand = ent.path().join("assets/content");
            if cand.is_dir() {
                content_dir = Some(cand);
                break;
            }
        }
    }
    let content_dir = content_dir?;
    let rel_limpo = rel.replace('\\', "/");
    let rel_limpo = rel_limpo.trim_start_matches('/');
    if rel_limpo.is_empty() {
        return None;
    }
    let destino = content_dir.join("metamethod_custom").join(rel_limpo);
    if let Some(pai) = destino.parent() {
        std::fs::create_dir_all(pai).ok()?;
    }
    std::fs::copy(&origem, &destino).ok()?;
    Some(format!("rbxasset://metamethod_custom/{rel_limpo}"))
}

fn atender_asset(req: &[u8]) -> RespostaPonte {
    let Ok(texto) = std::str::from_utf8(req) else {
        return erro_texto("asset: request is not valid UTF-8".into());
    };
    let mut campos = texto.split(SEP_DIALOGO);
    match campos.next().unwrap_or("") {
        "url" => {
            let rel = campos.next().unwrap_or("");
            if rel.is_empty() {
                return erro_texto("asset: missing path".into());
            }
            if let Some(uri) = copiar_para_content_mocktail(rel) {
                return RespostaPonte {
                    status: 200,
                    corpo: uri.into_bytes(),
                };
            }
            match porta_asset() {
                Some(porta) => {
                    let codificado = codificar_url(rel);
                    RespostaPonte {
                        status: 200,
                        corpo: format!("http://127.0.0.1:{porta}/{codificado}").into_bytes(),
                    }
                }
                None => erro_texto("asset: could not start the local content server".into()),
            }
        }
        outra => erro_texto(format!("asset: unknown operation '{outra}'")),
    }
}

fn codificar_url(rel: &str) -> String {
    let mut out = String::with_capacity(rel.len());
    for b in rel.bytes() {
        let seguro = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/');
        if seguro {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Thread de atendimento contínuo. Um poller por pid: o lock é o arquivo `/tmp`, que sai com o fd.
pub struct Vigia {
    parada: Option<Sender<()>>,
    thread: Option<JoinHandle<Result<(), ErroPonte>>>,
    atendidos: Arc<AtomicUsize>,
    concluidos: Arc<AtomicUsize>,
    _trava: File,
}

impl Vigia {
    pub fn iniciar<F>(pid: i32, anel: u64, atender: F) -> Result<Vigia, ErroPonte>
    where
        F: Fn(u32, &[u8]) -> RespostaPonte + Send + Sync + 'static,
    {
        let trava = travar_pid(pid)?;
        let (parada, ouvir_parada) = mpsc::channel();
        let mut ponte = Ponte::nova(pid, anel);
        // Restos de uma sessão anterior (a UI fechou com resposta não lida)
        // deixam slots presos e o jogo não recebe mais handle novo quando os
        // oito acabam.
        if let Err(e) = ponte.descartar_prontas() {
            eprintln!("[ponte] could not free abandoned slots: {e}");
        }
        let atendidos = ponte.atendidos.clone();
        let concluidos = ponte.concluidos.clone();
        let thread = thread::spawn(move || ponte.laco(&atender, ouvir_parada));
        Ok(Vigia { parada: Some(parada), thread: Some(thread), atendidos, concluidos, _trava: trava })
    }

    pub fn terminou(&self) -> bool {
        self.thread.as_ref().map_or(true, |h| h.is_finished())
    }

    pub fn pedidos_atendidos(&self) -> usize {
        self.atendidos.load(Ordering::Relaxed)
    }

    /// Pedidos com resposta gravada. Usado junto com `pedidos_atendidos` para
    /// detectar atividade: um download lento só fica "ocioso" depois de terminar.
    pub fn pedidos_concluidos(&self) -> usize {
        self.concluidos.load(Ordering::Relaxed)
    }

    /// Erro devolvido aqui é o que fez o poller parar sozinho (ex.: pid morreu).
    pub fn parar(mut self) -> Result<(), ErroPonte> {
        self.parada.take();
        self.thread.take().expect("parar consome o Vigia, a thread ainda está lá").join().expect("poller entrou em pânico")
    }
}

impl Drop for Vigia {
    fn drop(&mut self) {
        // Por que join aqui: o lock do pid só pode sair depois que o poller parou de escrever.
        self.parada.take();
        if let Some(h) = self.thread.take() {
            // O pânico já foi impresso pelo hook padrão; Drop não tem como propagá-lo.
            let _ = h.join();
        }
    }
}

impl Ponte {
    fn laco(mut self, atender: &(dyn Fn(u32, &[u8]) -> RespostaPonte + Sync), parada: Receiver<()>) -> Result<(), ErroPonte> {
        let mut ultima_atividade: Option<Instant> = None;
        thread::scope(|s| {
            let resultado = loop {
                let agora = Instant::now();
                match self.passo_em(s, atender) {
                    Ok(n) if n > 0 => ultima_atividade = Some(agora),
                    Ok(_) => {}
                    Err(e) => break Err(e),
                }
                let ativo = ultima_atividade.map_or(false, |t| agora.duration_since(t) < JANELA_ATIVA);
                let intervalo = if ativo { INTERVALO_ATIVO } else { INTERVALO_OCIOSO };
                match parada.recv_timeout(intervalo) {
                    Err(RecvTimeoutError::Timeout) => {}
                    _ => break Ok(()),
                }
            };
            // Workers em voo ainda precisam do h_resp, senão o slot fica preso.
            resultado.and(self.esperar_voo())
        })
    }
}

fn travar_pid(pid: i32) -> Result<File, ErroPonte> {
    let arquivo = OpenOptions::new()
        .create(true)
        .write(true)
        .open(format!("/tmp/luaria-ponte-{pid}.lock"))?;
    if unsafe { flock(arquivo.as_raw_fd(), LOCK_EX | LOCK_NB) } == 0 {
        return Ok(arquivo);
    }
    let e = io::Error::last_os_error();
    if e.kind() == ErrorKind::WouldBlock {
        Err(ErroPonte::JaAtendido)
    } else {
        Err(ErroPonte::Io(e))
    }
}

#[cfg(test)]
mod testes {
    use super::*;
    use std::os::raw::c_void;
    use std::ptr::{copy_nonoverlapping, null_mut};
    use std::sync::atomic::{AtomicUsize, Ordering};

    extern "C" {
        fn mmap(end: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut c_void;
        fn munmap(end: *mut c_void, len: usize) -> i32;
    }
    const PROT_RW: i32 = 3;
    const MAP_PRIVADO_ANON: i32 = 0x22;
    const MAP_FALHOU: *mut c_void = usize::MAX as *mut c_void;

    /// Região de teste no próprio processo: o poller lê e escreve via process_vm_* no próprio pid.
    struct Anel {
        base: *mut u8,
    }

    // Só o teste acessa o ponteiro; o poller de teste usa o mesmo mmap de forma coordenada.
    unsafe impl Send for Anel {}
    unsafe impl Sync for Anel {}

    impl Anel {
        fn novo() -> Anel {
            let p = unsafe { mmap(null_mut(), anel::TAM_ANEL, PROT_RW, MAP_PRIVADO_ANON, -1, 0) };
            assert!(p != MAP_FALHOU, "mmap falhou");
            let a = Anel { base: p as *mut u8 };
            a.escrever_bruto(anel::OFF_MAGIC, anel::MAGIC);
            a.escrever_bruto(anel::OFF_VERSAO, &anel::VERSAO.to_le_bytes());
            a
        }

        fn addr(&self) -> u64 {
            self.base as u64
        }

        fn escrever_bruto(&self, off: usize, bytes: &[u8]) {
            unsafe { copy_nonoverlapping(bytes.as_ptr(), self.base.add(off), bytes.len()) }
        }

        fn u32_em(&self, off: usize) -> u32 {
            unsafe { (self.base.add(off) as *const u32).read_unaligned() }
        }

        fn set_u32(&self, off: usize, valor: u32) {
            self.escrever_bruto(off, &valor.to_le_bytes());
        }

        fn bytes(&self, off: usize, len: usize) -> Vec<u8> {
            unsafe { std::slice::from_raw_parts(self.base.add(off), len).to_vec() }
        }

        fn cab(&self, slot: usize, campo: usize) -> u32 {
            self.u32_em(anel::off_cab_slot(slot) + campo)
        }

        /// Lado do jogo: payload primeiro, g_req por último (publica o pedido).
        fn pedir(&self, slot: usize, seq: u32, tipo: u32, flags: u32, corpo: &[u8]) {
            let c = anel::off_cab_slot(slot);
            self.escrever_bruto(anel::off_req(slot), corpo);
            self.set_u32(c + anel::SLOT_TIPO, tipo);
            self.set_u32(c + anel::SLOT_LEN_REQ, corpo.len() as u32);
            self.set_u32(c + anel::SLOT_FLAGS, flags);
            self.set_u32(c + anel::SLOT_G_REQ, seq);
        }

        /// Lado do jogo: reaproveita o slot depois de consumir a resposta anterior.
        fn consumir(&self, slot: usize, seq: u32) {
            self.set_u32(anel::off_cab_slot(slot) + anel::SLOT_G_CONS, seq);
        }
    }

    impl Drop for Anel {
        fn drop(&mut self) {
            unsafe { munmap(self.base as *mut c_void, anel::TAM_ANEL) };
        }
    }

    fn ponte_de(a: &Anel) -> Ponte {
        Ponte::nova(std::process::id() as i32, a.addr())
    }

    fn eco(_tipo: u32, req: &[u8]) -> RespostaPonte {
        RespostaPonte { status: 200, corpo: req.to_vec() }
    }

    #[test]
    fn pedido_ok_grava_resposta_e_pulso() {
        let a = Anel::novo();
        let mut p = ponte_de(&a);
        a.pedir(0, 1, anel::TIPO_HTTP, 0, b"ola");
        assert_eq!(p.passo(&eco).unwrap(), 1);
        assert_eq!(a.cab(0, anel::SLOT_H_ACK), 1);
        assert_eq!(a.cab(0, anel::SLOT_H_RESP), 1);
        assert_eq!(a.cab(0, anel::SLOT_STATUS), 200);
        assert_eq!(a.cab(0, anel::SLOT_LEN_RESP), 3);
        assert_eq!(a.bytes(anel::off_resp(0), 3), b"ola");
        assert_eq!(a.u32_em(anel::OFF_H_PULSO), 1);
    }

    #[test]
    fn cancelado_so_recebe_h_resp() {
        let a = Anel::novo();
        let mut p = ponte_de(&a);
        a.pedir(0, 1, anel::TIPO_HTTP, 0, b"ola");
        // O jogo cancela enquanto o atendimento roda.
        p.passo(&|_, _| {
            a.consumir(0, 1);
            RespostaPonte { status: 200, corpo: b"xxx".to_vec() }
        })
        .unwrap();
        assert_eq!(a.cab(0, anel::SLOT_H_RESP), 1);
        assert_eq!(a.cab(0, anel::SLOT_STATUS), 0);
        assert_eq!(a.bytes(anel::off_resp(0), 3), [0, 0, 0]);
    }

    #[test]
    fn wrap_do_u32_no_seq() {
        let a = Anel::novo();
        let mut p = ponte_de(&a);
        a.pedir(0, u32::MAX - 1, anel::TIPO_HTTP, 0, b"a");
        p.passo(&eco).unwrap();
        a.consumir(0, u32::MAX - 1);
        a.pedir(0, u32::MAX, anel::TIPO_HTTP, 0, b"b");
        p.passo(&eco).unwrap();
        assert_eq!(a.cab(0, anel::SLOT_H_RESP), u32::MAX);
        a.consumir(0, u32::MAX);
        a.pedir(0, 0, anel::TIPO_HTTP, 0, b"c");
        p.passo(&eco).unwrap();
        assert_eq!(a.cab(0, anel::SLOT_H_RESP), 0);
        assert_eq!(a.bytes(anel::off_resp(0), 1), b"c");
    }

    #[test]
    fn len_gigante_recusada_sem_executar() {
        let a = Anel::novo();
        let mut p = ponte_de(&a);
        let chamadas = AtomicUsize::new(0);
        a.pedir(0, 1, anel::TIPO_HTTP, 0, b"x");
        a.set_u32(anel::off_cab_slot(0) + anel::SLOT_LEN_REQ, anel::MAX_REQ as u32 + 1);
        p.passo(&|_, _| {
            chamadas.fetch_add(1, Ordering::SeqCst);
            eco(0, &[])
        })
        .unwrap();
        assert_eq!(chamadas.load(Ordering::SeqCst), 0);
        assert_eq!(a.cab(0, anel::SLOT_STATUS), STATUS_REQ_INVALIDA);
        assert_eq!(a.cab(0, anel::SLOT_H_RESP), 1);
    }

    #[test]
    fn tipo_desconhecido_responde_erro() {
        let a = Anel::novo();
        let mut p = ponte_de(&a);
        let chamadas = AtomicUsize::new(0);
        a.pedir(0, 1, 99, 0, b"x");
        p.passo(&|_, _| {
            chamadas.fetch_add(1, Ordering::SeqCst);
            eco(0, &[])
        })
        .unwrap();
        assert_eq!(chamadas.load(Ordering::SeqCst), 0);
        assert_eq!(a.cab(0, anel::SLOT_STATUS), STATUS_TIPO_DESCONHECIDO);
        assert_eq!(a.cab(0, anel::SLOT_H_RESP), 1);
    }

    #[test]
    fn oito_pedidos_rodam_em_paralelo() {
        let a = Anel::novo();
        let mut p = ponte_de(&a);
        for i in 0..anel::N_SLOTS {
            a.pedir(i, 1, anel::TIPO_HTTP, 0, &[i as u8]);
        }
        let ativos = AtomicUsize::new(0);
        let pico = AtomicUsize::new(0);
        p.passo(&|_, req| {
            let agora = ativos.fetch_add(1, Ordering::SeqCst) + 1;
            pico.fetch_max(agora, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(30));
            ativos.fetch_sub(1, Ordering::SeqCst);
            eco(0, req)
        })
        .unwrap();
        for i in 0..anel::N_SLOTS {
            assert_eq!(a.cab(i, anel::SLOT_H_RESP), 1);
            assert_eq!(a.bytes(anel::off_resp(i), 1), [i as u8]);
        }
        let pico = pico.load(Ordering::SeqCst);
        assert!(pico > 1 && pico <= anel::N_SLOTS, "pico de concorrência {pico}");
    }

    #[test]
    fn sem_resposta_so_recebe_h_resp() {
        let a = Anel::novo();
        let mut p = ponte_de(&a);
        let chamadas = AtomicUsize::new(0);
        a.pedir(0, 1, anel::TIPO_CONSOLE, anel::FLAG_SEM_RESPOSTA, b"x");
        p.passo(&|_, _| {
            chamadas.fetch_add(1, Ordering::SeqCst);
            RespostaPonte { status: 500, corpo: b"y".to_vec() }
        })
        .unwrap();
        assert_eq!(chamadas.load(Ordering::SeqCst), 1);
        assert_eq!(a.cab(0, anel::SLOT_H_RESP), 1);
        assert_eq!(a.cab(0, anel::SLOT_STATUS), 0);
        assert_eq!(a.bytes(anel::off_resp(0), 1), [0]);
    }

    #[test]
    fn corpo_maior_que_max_resp_trunca_com_status_de_erro() {
        let a = Anel::novo();
        let mut p = ponte_de(&a);
        a.pedir(0, 1, anel::TIPO_HTTP, 0, b"x");
        let grande = vec![7u8; anel::MAX_RESP + 1];
        p.passo(&|_, _| RespostaPonte { status: 200, corpo: grande.clone() }).unwrap();
        assert_eq!(a.cab(0, anel::SLOT_STATUS), STATUS_RESP_TRUNCADA);
        assert_eq!(a.cab(0, anel::SLOT_LEN_RESP) as usize, anel::MAX_RESP);
    }

    #[test]
    fn panico_no_atendimento_vira_erro_sem_travar_slot() {
        let a = Anel::novo();
        let mut p = ponte_de(&a);
        a.pedir(0, 1, anel::TIPO_HTTP, 0, b"x");
        p.passo(&|_, _| panic!("falha de teste")).unwrap();
        assert_eq!(a.cab(0, anel::SLOT_STATUS), STATUS_ATENDIMENTO_FALHOU);
        assert_eq!(a.cab(0, anel::SLOT_H_RESP), 1);
    }

    #[test]
    fn magic_errado_recusa_passada() {
        let a = Anel::novo();
        let mut p = ponte_de(&a);
        a.escrever_bruto(anel::OFF_MAGIC, b"XXXXXXXX");
        assert!(matches!(p.passo(&eco), Err(ErroPonte::CabecalhoInvalido)));
    }

    #[test]
    fn reiniciar_zera_todos_os_slots() {
        let a = Anel::novo();
        let mut p = ponte_de(&a);
        a.pedir(3, 9, anel::TIPO_HTTP, 0, b"x");
        p.passo(&eco).unwrap();
        p.reiniciar_slots().unwrap();
        for i in 0..anel::N_SLOTS {
            assert_eq!(a.cab(i, anel::SLOT_G_REQ), 0);
            assert_eq!(a.cab(i, anel::SLOT_H_RESP), 0);
            assert_eq!(a.cab(i, anel::SLOT_STATUS), 0);
        }
    }

    #[test]
    fn vigia_atende_trava_pid_e_solta_no_parar() {
        let a = Anel::novo();
        let pid = std::process::id() as i32;
        let vigia = Vigia::iniciar(pid, a.addr(), eco).unwrap();
        assert!(matches!(Vigia::iniciar(pid, a.addr(), eco), Err(ErroPonte::JaAtendido)));

        a.pedir(0, 1, anel::TIPO_HTTP, 0, b"ola");
        let inicio = Instant::now();
        while a.cab(0, anel::SLOT_H_RESP) != 1 {
            assert!(inicio.elapsed() < Duration::from_secs(2), "vigia não respondeu");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(a.bytes(anel::off_resp(0), 3), b"ola");

        vigia.parar().unwrap();
        Vigia::iniciar(pid, a.addr(), eco).expect("lock deveria estar solto após parar").parar().unwrap();
    }

    #[test]
    fn pulso_avanca_durante_atendimento_lento() {
        let a = Anel::novo();
        let mut p = ponte_de(&a);
        a.pedir(0, 1, anel::TIPO_HTTP, 0, b"x");
        let lento = |_: u32, req: &[u8]| {
            thread::sleep(Duration::from_millis(1600));
            eco(0, req)
        };
        let mut valores = Vec::new();
        thread::scope(|s| {
            let trabalho = s.spawn(|| p.passo(&lento));
            while !trabalho.is_finished() {
                valores.push(a.u32_em(anel::OFF_H_PULSO));
                thread::sleep(Duration::from_millis(10));
            }
            trabalho.join().unwrap().unwrap();
        });
        valores.dedup();
        assert!(valores.len() >= 10, "pulso parou durante o atendimento: {valores:?}");
        assert_eq!(a.cab(0, anel::SLOT_H_RESP), 1);
    }

    #[test]
    fn slot_pronto_sem_consumo_e_liberado_apos_prazo() {
        let a = Anel::novo();
        let mut p = ponte_de(&a);
        p.prazo = Duration::from_millis(50);
        a.pedir(0, 1, anel::TIPO_HTTP, 0, b"x");
        p.passo(&eco).unwrap();
        p.passo(&eco).unwrap();
        assert_eq!(a.cab(0, anel::SLOT_G_CONS), 0, "não libera antes do prazo");
        thread::sleep(Duration::from_millis(60));
        p.passo(&eco).unwrap();
        assert_eq!(a.cab(0, anel::SLOT_G_CONS), 1);
        assert!(anel::pode_reusar(1, a.cab(0, anel::SLOT_G_CONS), a.cab(0, anel::SLOT_H_RESP)));
    }

    #[test]
    fn slot_consumido_a_tempo_nao_e_tocado() {
        let a = Anel::novo();
        let mut p = ponte_de(&a);
        p.prazo = Duration::from_millis(50);
        a.pedir(0, 1, anel::TIPO_HTTP, 0, b"x");
        p.passo(&eco).unwrap();
        p.passo(&eco).unwrap();
        a.consumir(0, 1);
        thread::sleep(Duration::from_millis(60));
        p.passo(&eco).unwrap();
        assert!(p.presos[0].is_none());
        assert_eq!(a.cab(0, anel::SLOT_G_CONS), 1);
    }

    #[test]
    fn http_mal_codificado_vira_status_zero_com_texto() {
        let r = atender_padrao(anel::TIPO_HTTP, b"lixo");
        assert_eq!(r.status, 0);
        assert_eq!(r.corpo, "invalid field size".as_bytes());
    }

    #[test]
    fn http_para_ip_privado_e_recusado_sem_rede() {
        let req = crate::ponte_codec::codificar(&[b"GET", b"http://127.0.0.1/", b"0", b""]);
        let r = atender_padrao(anel::TIPO_HTTP, &req);
        assert_eq!(r.status, 0);
        assert!(String::from_utf8_lossy(&r.corpo).contains("destination refused"));
    }

    #[test]
    fn tipo_sem_atendimento_responde_desconhecido() {
        let r = atender_padrao(anel::TIPO_CONSOLE, b"");
        assert_eq!(r.status, STATUS_TIPO_DESCONHECIDO);
        assert!(r.corpo.is_empty());
    }

    #[test]
    fn clip_escrever_valida_tamanho_e_utf8() {
        let grande = vec![b'a'; MAX_CLIP + 1];
        assert_eq!(atender_padrao(anel::TIPO_CLIP_ESCREVER, &grande).status, 0);
        assert_eq!(atender_padrao(anel::TIPO_CLIP_ESCREVER, &[0xff, 0xfe]).status, 0);
    }

    fn montar_parte(id: u32, total: u32, off: u32, dados: &[u8]) -> Vec<u8> {
        let mut req = Vec::with_capacity(12 + dados.len());
        req.extend_from_slice(&id.to_le_bytes());
        req.extend_from_slice(&total.to_le_bytes());
        req.extend_from_slice(&off.to_le_bytes());
        req.extend_from_slice(dados);
        req
    }

    #[test]
    fn compilar_parte_acumula_e_compila_quando_completa() {
        let src = b"local x: number = 40 + 2; return x";
        let meio = src.len() / 2;
        let id = 0x55AA_0001;
        let r1 = atender_padrao(anel::TIPO_COMPILAR_PARTE, &montar_parte(id, src.len() as u32, 0, &src[..meio]));
        assert_eq!(r1.status, 201);
        assert!(r1.corpo.is_empty());

        let r2 = atender_padrao(
            anel::TIPO_COMPILAR_PARTE,
            &montar_parte(id, src.len() as u32, meio as u32, &src[meio..]),
        );
        assert_eq!(r2.status, 200);
        assert!(!r2.corpo.is_empty());
        assert!(!sessoes_compilar().lock().unwrap().contains_key(&id));
    }

    #[test]
    fn compilar_parte_rejeita_fora_dos_limites() {
        let r_zero = atender_padrao(anel::TIPO_COMPILAR_PARTE, &montar_parte(1, 0, 0, b"a"));
        assert_eq!(r_zero.status, 0);
        assert_eq!(r_zero.corpo, b"compile: chunk out of bounds");

        let r_grande = atender_padrao(
            anel::TIPO_COMPILAR_PARTE,
            &montar_parte(2, (MAX_COMPILAR_BYTES + 1) as u32, 0, b"a"),
        );
        assert_eq!(r_grande.status, 0);
        assert_eq!(r_grande.corpo, b"compile: chunk out of bounds");

        let r_off = atender_padrao(anel::TIPO_COMPILAR_PARTE, &montar_parte(3, 4, 3, b"ab"));
        assert_eq!(r_off.status, 0);
        assert_eq!(r_off.corpo, b"compile: chunk out of bounds");
    }

    #[test]
    fn compilar_ler_fatia_bytecode_grande() {
        let id = 0x55AA_0002;
        let tam = anel::MAX_RESP + 123;
        let bc: Vec<u8> = (0..tam).map(|i| (i & 0xFF) as u8).collect();
        sessoes_compilar().lock().unwrap().insert(
            id,
            SessaoCompilacao {
                buf: Vec::new(),
                recebido: 0,
                bc: Some(bc.clone()),
                atualizado: Instant::now(),
            },
        );

        let mut req1 = Vec::with_capacity(8);
        req1.extend_from_slice(&id.to_le_bytes());
        req1.extend_from_slice(&0u32.to_le_bytes());
        let r1 = atender_padrao(anel::TIPO_COMPILAR_LER, &req1);
        assert_eq!(r1.status, 206);
        assert_eq!(r1.corpo, bc[..anel::MAX_RESP]);

        let mut req2 = Vec::with_capacity(8);
        req2.extend_from_slice(&id.to_le_bytes());
        req2.extend_from_slice(&(anel::MAX_RESP as u32).to_le_bytes());
        let r2 = atender_padrao(anel::TIPO_COMPILAR_LER, &req2);
        assert_eq!(r2.status, 200);
        assert_eq!(r2.corpo, bc[anel::MAX_RESP..]);
        assert!(!sessoes_compilar().lock().unwrap().contains_key(&id));
    }

    fn lock_fila_test() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(())).lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn fila_teleport_enfileira_e_drena() {
        let _g = lock_fila_test();
        let _ = drenar_teleport();
        let r = atender_padrao(anel::TIPO_FILA_TELEPORT, b"print('rejoined')");
        assert_eq!(r.status, 200);
        assert!(tem_fila_teleport());
        let itens = drenar_teleport();
        assert_eq!(itens, vec!["print('rejoined')".to_string()]);
        assert!(!tem_fila_teleport());
    }

    #[test]
    fn fila_teleport_rejeita_vazio_e_utf8_invalido() {
        let _g = lock_fila_test();
        let _ = drenar_teleport();
        let r_vazio = atender_padrao(anel::TIPO_FILA_TELEPORT, b"");
        assert_eq!(r_vazio.status, 0);
        let r_utf8 = atender_padrao(anel::TIPO_FILA_TELEPORT, &[0xff, 0xfe]);
        assert_eq!(r_utf8.status, 0);
        assert!(!tem_fila_teleport());
    }

    #[test]
    fn fila_teleport_respeita_limite_maximo_fifo() {
        let _g = lock_fila_test();
        let _ = drenar_teleport();
        for i in 0..(MAX_FILA_TELEPORT + 3) {
            let r = atender_padrao(anel::TIPO_FILA_TELEPORT, format!("s{i}").as_bytes());
            assert_eq!(r.status, 200);
        }
        let itens = drenar_teleport();
        assert_eq!(itens.len(), MAX_FILA_TELEPORT);
        assert_eq!(itens.first().map(String::as_str), Some("s3"));
        assert_eq!(itens.last().map(String::as_str), Some("s34"));
    }

    #[test]
    fn atender_fs_valida_cabecalho() {
        let r_curto = atender_padrao(anel::TIPO_FS, b"w\x01");
        assert_eq!(r_curto.status, 0);
        let r_trunc = atender_padrao(anel::TIPO_FS, b"w\x05\x00ab");
        assert_eq!(r_trunc.status, 0);
        let r_utf8 = atender_padrao(anel::TIPO_FS, b"w\x02\x00\xff\xfe");
        assert_eq!(r_utf8.status, 0);
    }
}

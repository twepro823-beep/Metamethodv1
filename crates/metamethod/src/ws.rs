//! Cliente WebSocket RFC 6455 (ws:// e wss:// via libssl.so.3) para a ponte `TIPO_WS`.

use std::collections::{HashMap, VecDeque};
use std::ffi::{c_char, c_int, c_long, c_void, CString};
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::io::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use crate::ponte::RespostaPonte;
use crate::ponte_layout as anel;

const MAX_CONEXOES: usize = 32;
const MAX_MENSAGENS_FILA: usize = 256;
const MAX_FRAME_LEN: usize = 4 * 1024 * 1024;
const WS_GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

// ===================== TLS dinâmico via libssl.so.3 ==========================

struct LibSsl {
    _handle: *mut c_void,
    tls_client_method: unsafe extern "C" fn() -> *const c_void,
    ctx_new: unsafe extern "C" fn(*const c_void) -> *mut c_void,
    ctx_free: unsafe extern "C" fn(*mut c_void),
    ctx_set_default_verify_paths: unsafe extern "C" fn(*mut c_void) -> c_int,
    ssl_new: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    ssl_free: unsafe extern "C" fn(*mut c_void),
    ssl_set_fd: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
    ssl_ctrl: unsafe extern "C" fn(*mut c_void, c_int, c_long, *mut c_void) -> c_long,
    ssl_connect: unsafe extern "C" fn(*mut c_void) -> c_int,
    ssl_read: unsafe extern "C" fn(*mut c_void, *mut u8, c_int) -> c_int,
    ssl_write: unsafe extern "C" fn(*mut c_void, *const u8, c_int) -> c_int,
    ssl_get_error: unsafe extern "C" fn(*const c_void, c_int) -> c_int,
}

unsafe impl Send for LibSsl {}
unsafe impl Sync for LibSsl {}

extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

const RTLD_LAZY: c_int = 1;
const SSL_CTRL_SET_TLSEXT_HOSTNAME: c_int = 55;
const TLSEXT_NAMETYPE_HOST_NAME: c_long = 0;
const SSL_ERROR_WANT_READ: c_int = 2;
const SSL_ERROR_WANT_WRITE: c_int = 3;

unsafe fn sym<T>(h: *mut c_void, name: &[u8]) -> Result<T, String> {
    let p = dlsym(h, name.as_ptr() as *const c_char);
    if p.is_null() {
        return Err(format!("libssl symbol missing: {}", String::from_utf8_lossy(name)));
    }
    Ok(std::mem::transmute_copy(&p))
}

fn carregar_libssl() -> Result<&'static LibSsl, String> {
    static LIB: OnceLock<Result<LibSsl, String>> = OnceLock::new();
    LIB.get_or_init(|| unsafe {
        let mut h = dlopen(b"libssl.so.3\0".as_ptr() as *const c_char, RTLD_LAZY);
        if h.is_null() {
            h = dlopen(b"libssl.so\0".as_ptr() as *const c_char, RTLD_LAZY);
        }
        if h.is_null() {
            return Err("libssl.so.3 not found for wss://".into());
        }
        Ok(LibSsl {
            _handle: h,
            tls_client_method: sym(h, b"TLS_client_method\0")?,
            ctx_new: sym(h, b"SSL_CTX_new\0")?,
            ctx_free: sym(h, b"SSL_CTX_free\0")?,
            ctx_set_default_verify_paths: sym(h, b"SSL_CTX_set_default_verify_paths\0")?,
            ssl_new: sym(h, b"SSL_new\0")?,
            ssl_free: sym(h, b"SSL_free\0")?,
            ssl_set_fd: sym(h, b"SSL_set_fd\0")?,
            ssl_ctrl: sym(h, b"SSL_ctrl\0")?,
            ssl_connect: sym(h, b"SSL_connect\0")?,
            ssl_read: sym(h, b"SSL_read\0")?,
            ssl_write: sym(h, b"SSL_write\0")?,
            ssl_get_error: sym(h, b"SSL_get_error\0")?,
        })
    })
    .as_ref()
    .map_err(Clone::clone)
}

struct TlsStream {
    tcp: TcpStream,
    lib: &'static LibSsl,
    ctx: *mut c_void,
    ssl: *mut c_void,
}

unsafe impl Send for TlsStream {}

impl TlsStream {
    fn conectar(tcp: TcpStream, host: &str) -> Result<Self, String> {
        let lib = carregar_libssl()?;
        let host_c = CString::new(host).map_err(|_| "invalid TLS hostname".to_string())?;
        unsafe {
            let ctx = (lib.ctx_new)((lib.tls_client_method)());
            if ctx.is_null() {
                return Err("SSL_CTX_new failed".into());
            }
            let _ = (lib.ctx_set_default_verify_paths)(ctx);
            let ssl = (lib.ssl_new)(ctx);
            if ssl.is_null() {
                (lib.ctx_free)(ctx);
                return Err("SSL_new failed".into());
            }
            let _ = (lib.ssl_ctrl)(
                ssl,
                SSL_CTRL_SET_TLSEXT_HOSTNAME,
                TLSEXT_NAMETYPE_HOST_NAME,
                host_c.as_ptr() as *mut c_void,
            );
            if (lib.ssl_set_fd)(ssl, tcp.as_raw_fd()) != 1 {
                (lib.ssl_free)(ssl);
                (lib.ctx_free)(ctx);
                return Err("SSL_set_fd failed".into());
            }
            if (lib.ssl_connect)(ssl) != 1 {
                (lib.ssl_free)(ssl);
                (lib.ctx_free)(ctx);
                return Err("TLS handshake failed".into());
            }
            Ok(Self { tcp, lib, ctx, ssl })
        }
    }
}

impl Drop for TlsStream {
    fn drop(&mut self) {
        unsafe {
            (self.lib.ssl_free)(self.ssl);
            (self.lib.ctx_free)(self.ctx);
        }
    }
}

impl Read for TlsStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let len = buf.len().min(i32::MAX as usize) as c_int;
        let n = unsafe { (self.lib.ssl_read)(self.ssl, buf.as_mut_ptr(), len) };
        if n > 0 {
            return Ok(n as usize);
        }
        if n == 0 {
            return Ok(0);
        }
        let err = unsafe { (self.lib.ssl_get_error)(self.ssl, n) };
        if err == SSL_ERROR_WANT_READ || err == SSL_ERROR_WANT_WRITE {
            return Err(io::Error::new(io::ErrorKind::WouldBlock, "tls would block"));
        }
        Err(io::Error::new(io::ErrorKind::Other, format!("SSL_read error {err}")))
    }
}

impl Write for TlsStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let len = buf.len().min(i32::MAX as usize) as c_int;
        let n = unsafe { (self.lib.ssl_write)(self.ssl, buf.as_ptr(), len) };
        if n > 0 {
            return Ok(n as usize);
        }
        let err = unsafe { (self.lib.ssl_get_error)(self.ssl, n) };
        if err == SSL_ERROR_WANT_READ || err == SSL_ERROR_WANT_WRITE {
            return Err(io::Error::new(io::ErrorKind::WouldBlock, "tls would block"));
        }
        Err(io::Error::new(io::ErrorKind::Other, format!("SSL_write error {err}")))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.tcp.flush()
    }
}

enum Transporte {
    Tcp(TcpStream),
    Tls(TlsStream),
}

impl Read for Transporte {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Transporte {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            Self::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.flush(),
            Self::Tls(s) => s.flush(),
        }
    }
}

// ===================== URL, SHA-1, Base64 e Frames ===========================

#[derive(Debug, PartialEq, Eq)]
struct UrlWs {
    tls: bool,
    host: String,
    porta: u16,
    caminho: String,
}

fn parse_url_ws(url: &str) -> Result<UrlWs, String> {
    let (tls, resto) = if let Some(r) = url.strip_prefix("wss://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("ws://") {
        (false, r)
    } else {
        return Err("WebSocket URL must start with ws:// or wss://".into());
    };
    let (autoridade, caminho) = match resto.find('/') {
        Some(idx) => (&resto[..idx], &resto[idx..]),
        None => (resto, "/"),
    };
    if autoridade.is_empty() {
        return Err("WebSocket URL missing host".into());
    }
    let (host, porta) = if autoridade.starts_with('[') {
        let Some(fim) = autoridade.find(']') else {
            return Err("invalid IPv6 host in WebSocket URL".into());
        };
        let h = &autoridade[1..fim];
        let p = match autoridade[fim + 1..].strip_prefix(':') {
            Some(ps) => ps.parse::<u16>().map_err(|_| "invalid WebSocket port".to_string())?,
            None => if tls { 443 } else { 80 },
        };
        (h.to_string(), p)
    } else if let Some((h, ps)) = autoridade.rsplit_once(':') {
        let p = ps.parse::<u16>().map_err(|_| "invalid WebSocket port".to_string())?;
        (h.to_string(), p)
    } else {
        (autoridade.to_string(), if tls { 443 } else { 80 })
    };
    if host.is_empty() {
        return Err("WebSocket URL missing host".into());
    }
    Ok(UrlWs { tls, host, porta, caminho: caminho.to_string() })
}

fn sha1(dados: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let mut msg = dados.to_vec();
    let bit_len = (dados.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for bloco in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(bloco[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for i in 0..80 {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(w[i]);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn b64_encode(dados: &[u8]) -> String {
    const TAB: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((dados.len() + 2) / 3 * 4);
    for c in dados.chunks(3) {
        let b0 = c[0] as usize;
        let b1 = if c.len() > 1 { c[1] as usize } else { 0 };
        let b2 = if c.len() > 2 { c[2] as usize } else { 0 };
        out.push(TAB[b0 >> 2] as char);
        out.push(TAB[((b0 & 3) << 4) | (b1 >> 4)] as char);
        out.push(if c.len() > 1 { TAB[((b1 & 0xf) << 2) | (b2 >> 6)] as char } else { '=' });
        out.push(if c.len() > 2 { TAB[b2 & 0x3f] as char } else { '=' });
    }
    out
}

fn accept_para(chave_b64: &str) -> String {
    let mut buf = Vec::with_capacity(chave_b64.len() + WS_GUID.len());
    buf.extend_from_slice(chave_b64.as_bytes());
    buf.extend_from_slice(WS_GUID);
    b64_encode(&sha1(&buf))
}

fn chave_aleatoria() -> String {
    let mut bytes = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut bytes);
    } else {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0x1234_5678_9abc_def0);
        bytes.copy_from_slice(&nanos.to_le_bytes());
    }
    b64_encode(&bytes)
}

fn codificar_frame_cliente(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mask = [0x37u8, 0xfa, 0x21, 0x89];
    let mut out = Vec::with_capacity(14 + payload.len());
    out.push(0x80 | (opcode & 0x0f));
    if payload.len() <= 125 {
        out.push(0x80 | (payload.len() as u8));
    } else if payload.len() <= 65535 {
        out.push(0x80 | 126);
        out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    } else {
        out.push(0x80 | 127);
        out.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }
    out.extend_from_slice(&mask);
    for (i, &b) in payload.iter().enumerate() {
        out.push(b ^ mask[i & 3]);
    }
    out
}

fn ler_exato_com_timeout(r: &mut impl Read, buf: &mut [u8]) -> io::Result<()> {
    let mut off = 0;
    while off < buf.len() {
        match r.read(&mut buf[off..]) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof")),
            Ok(n) => off += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Lê um frame WebSocket. Em `WouldBlock` no primeiro byte devolve `Ok(None)`.
fn ler_frame(r: &mut impl Read) -> io::Result<Option<(bool, u8, Vec<u8>)>> {
    let mut hdr = [0u8; 2];
    match r.read(&mut hdr[..1]) {
        Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof")),
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => {
            return Ok(None);
        }
        Err(e) => return Err(e),
    }
    ler_exato_com_timeout(r, &mut hdr[1..2])?;
    let fin = (hdr[0] & 0x80) != 0;
    let opcode = hdr[0] & 0x0f;
    let masked = (hdr[1] & 0x80) != 0;
    let mut len = (hdr[1] & 0x7f) as usize;
    if len == 126 {
        let mut ext = [0u8; 2];
        ler_exato_com_timeout(r, &mut ext)?;
        len = u16::from_be_bytes(ext) as usize;
    } else if len == 127 {
        let mut ext = [0u8; 8];
        ler_exato_com_timeout(r, &mut ext)?;
        len = u64::from_be_bytes(ext) as usize;
    }
    if len > MAX_FRAME_LEN {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
    }
    let mut mask = [0u8; 4];
    if masked {
        ler_exato_com_timeout(r, &mut mask)?;
    }
    let mut payload = vec![0u8; len];
    ler_exato_com_timeout(r, &mut payload)?;
    if masked {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i & 3];
        }
    }
    Ok(Some((fin, opcode, payload)))
}

// ===================== Gerenciador de conexões =============================

struct EstadoWs {
    transporte: Mutex<Transporte>,
    inbox: Mutex<VecDeque<Vec<u8>>>,
    fechado: AtomicBool,
}

fn conexoes() -> &'static Mutex<HashMap<u32, Arc<EstadoWs>>> {
    static MAP: OnceLock<Mutex<HashMap<u32, Arc<EstadoWs>>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn proximo_id() -> u32 {
    static SEQ: AtomicU32 = AtomicU32::new(1);
    SEQ.fetch_add(1, Ordering::Relaxed)
}

fn erro_txt(msg: impl Into<String>) -> RespostaPonte {
    RespostaPonte { status: 0, corpo: msg.into().into_bytes() }
}

fn conectar(url: &str) -> Result<u32, String> {
    let parsed = parse_url_ws(url)?;
    let addrs: Vec<_> = (parsed.host.as_str(), parsed.porta)
        .to_socket_addrs()
        .map_err(|e| format!("DNS resolution failed: {e}"))?
        .collect();
    let addr = addrs.first().ok_or_else(|| "no address resolved".to_string())?;
    let tcp = TcpStream::connect_timeout(addr, Duration::from_secs(10))
        .map_err(|e| format!("TCP connect failed: {e}"))?;
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = tcp.set_write_timeout(Some(Duration::from_secs(10)));

    let mut transporte = if parsed.tls {
        Transporte::Tls(TlsStream::conectar(tcp, &parsed.host)?)
    } else {
        Transporte::Tcp(tcp)
    };

    let chave = chave_aleatoria();
    let esperado_accept = accept_para(&chave);
    let host_hdr = if (parsed.tls && parsed.porta == 443) || (!parsed.tls && parsed.porta == 80) {
        parsed.host.clone()
    } else {
        format!("{}:{}", parsed.host, parsed.porta)
    };
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {host_hdr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {chave}\r\nSec-WebSocket-Version: 13\r\n\r\n",
        parsed.caminho
    );
    transporte
        .write_all(req.as_bytes())
        .and_then(|_| transporte.flush())
        .map_err(|e| format!("handshake write failed: {e}"))?;

    let mut resp = Vec::with_capacity(1024);
    let mut byte = [0u8; 1];
    while resp.len() < 8192 {
        match transporte.read(&mut byte) {
            Ok(0) => return Err("connection closed during handshake".into()),
            Ok(_) => {
                resp.push(byte[0]);
                if resp.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            Err(e) => return Err(format!("handshake read failed: {e}")),
        }
    }
    let resp_str = String::from_utf8_lossy(&resp);
    let primeira = resp_str.lines().next().unwrap_or("");
    if !primeira.contains("101") {
        return Err(format!("unexpected handshake status: {primeira}"));
    }
    let accept_ok = resp_str.lines().any(|l| {
        if let Some((k, v)) = l.split_once(':') {
            k.trim().eq_ignore_ascii_case("sec-websocket-accept") && v.trim() == esperado_accept
        } else {
            false
        }
    });
    if !accept_ok {
        return Err("invalid Sec-WebSocket-Accept".into());
    }

    // Timeout curto no socket para o poll não travar o mutex entre leitura e escrita.
    match &transporte {
        Transporte::Tcp(s) => {
            let _ = s.set_read_timeout(Some(Duration::from_millis(20)));
        }
        Transporte::Tls(s) => {
            let _ = s.tcp.set_read_timeout(Some(Duration::from_millis(20)));
        }
    }

    let id = proximo_id();
    let ws = Arc::new(EstadoWs {
        transporte: Mutex::new(transporte),
        inbox: Mutex::new(VecDeque::new()),
        fechado: AtomicBool::new(false),
    });
    {
        let mut mapa = conexoes().lock().unwrap();
        if mapa.len() >= MAX_CONEXOES {
            return Err("too many open WebSocket connections".into());
        }
        mapa.insert(id, ws.clone());
    }

    std::thread::spawn(move || {
        let mut frag = Vec::new();
        while !ws.fechado.load(Ordering::Acquire) {
            let lido = {
                let mut tr = ws.transporte.lock().unwrap();
                match ler_frame(&mut *tr) {
                    Ok(Some((fin, opcode, payload))) => Some((fin, opcode, payload)),
                    Ok(None) => None,
                    Err(_) => {
                        ws.fechado.store(true, Ordering::Release);
                        break;
                    }
                }
            };
            match lido {
                Some((fin, opcode, payload)) => match opcode {
                    0x1 | 0x2 => {
                        frag = payload;
                        if fin {
                            let mut inbox = ws.inbox.lock().unwrap();
                            if inbox.len() >= MAX_MENSAGENS_FILA {
                                inbox.pop_front();
                            }
                            inbox.push_back(std::mem::take(&mut frag));
                        }
                    }
                    0x0 => {
                        frag.extend_from_slice(&payload);
                        if fin {
                            let mut inbox = ws.inbox.lock().unwrap();
                            if inbox.len() >= MAX_MENSAGENS_FILA {
                                inbox.pop_front();
                            }
                            inbox.push_back(std::mem::take(&mut frag));
                        }
                    }
                    0x8 => {
                        let frame = codificar_frame_cliente(0x8, &[]);
                        let _ = ws.transporte.lock().unwrap().write_all(&frame);
                        ws.fechado.store(true, Ordering::Release);
                        break;
                    }
                    0x9 => {
                        let frame = codificar_frame_cliente(0xA, &payload);
                        let _ = ws.transporte.lock().unwrap().write_all(&frame);
                    }
                    _ => {}
                },
                None => std::thread::sleep(Duration::from_millis(15)),
            }
        }
    });

    Ok(id)
}

pub fn atender_ws(req: &[u8]) -> RespostaPonte {
    if req.is_empty() {
        return erro_txt("ws: empty request");
    }
    match req[0] {
        b'C' => {
            let Ok(url) = std::str::from_utf8(&req[1..]) else {
                return erro_txt("ws: invalid UTF-8 URL");
            };
            match conectar(url) {
                Ok(id) => RespostaPonte { status: 200, corpo: id.to_le_bytes().to_vec() },
                Err(e) => erro_txt(e),
            }
        }
        b'S' => {
            if req.len() < 5 {
                return erro_txt("ws: malformed send");
            }
            let id = u32::from_le_bytes(req[1..5].try_into().unwrap());
            let ws = conexoes().lock().unwrap().get(&id).cloned();
            let Some(ws) = ws else {
                return erro_txt("ws: connection closed");
            };
            if ws.fechado.load(Ordering::Acquire) {
                return erro_txt("ws: connection closed");
            }
            let frame = codificar_frame_cliente(0x1, &req[5..]);
            let mut tr = ws.transporte.lock().unwrap();
            match tr.write_all(&frame).and_then(|_| tr.flush()) {
                Ok(()) => RespostaPonte { status: 200, corpo: Vec::new() },
                Err(e) => {
                    ws.fechado.store(true, Ordering::Release);
                    erro_txt(format!("ws send failed: {e}"))
                }
            }
        }
        b'P' => {
            if req.len() < 5 {
                return erro_txt("ws: malformed poll");
            }
            let id = u32::from_le_bytes(req[1..5].try_into().unwrap());
            let ws = conexoes().lock().unwrap().get(&id).cloned();
            let Some(ws) = ws else {
                // já removida/fechada
                return RespostaPonte { status: 200, corpo: vec![1, 0, 0, 0, 0] };
            };
            let fechado = ws.fechado.load(Ordering::Acquire);
            let mut inbox = ws.inbox.lock().unwrap();
            let mut msgs = Vec::new();
            let mut tam = 5usize;
            while let Some(m) = inbox.front() {
                if tam + 4 + m.len() > anel::MAX_RESP && !msgs.is_empty() {
                    break;
                }
                let m = inbox.pop_front().unwrap();
                tam += 4 + m.len();
                msgs.push(m);
            }
            drop(inbox);
            if fechado && msgs.is_empty() {
                conexoes().lock().unwrap().remove(&id);
            }
            let mut corpo = Vec::with_capacity(tam);
            corpo.push(u8::from(fechado));
            corpo.extend_from_slice(&(msgs.len() as u32).to_le_bytes());
            for m in msgs {
                corpo.extend_from_slice(&(m.len() as u32).to_le_bytes());
                corpo.extend_from_slice(&m);
            }
            RespostaPonte { status: 200, corpo }
        }
        b'X' => {
            if req.len() < 5 {
                return erro_txt("ws: malformed close");
            }
            let id = u32::from_le_bytes(req[1..5].try_into().unwrap());
            if let Some(ws) = conexoes().lock().unwrap().remove(&id) {
                ws.fechado.store(true, Ordering::Release);
                let frame = codificar_frame_cliente(0x8, &[]);
                let _ = ws.transporte.lock().unwrap().write_all(&frame);
            }
            RespostaPonte { status: 200, corpo: Vec::new() }
        }
        _ => erro_txt("ws: unknown command"),
    }
}

#[cfg(test)]
mod testes {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn parse_url_ws_e_wss() {
        assert_eq!(
            parse_url_ws("ws://localhost:8080/chat?a=1").unwrap(),
            UrlWs { tls: false, host: "localhost".into(), porta: 8080, caminho: "/chat?a=1".into() }
        );
        assert_eq!(
            parse_url_ws("wss://echo.websocket.events").unwrap(),
            UrlWs { tls: true, host: "echo.websocket.events".into(), porta: 443, caminho: "/".into() }
        );
        assert!(parse_url_ws("https://example.com").is_err());
    }

    #[test]
    fn rfc6455_accept_key_bate_com_vetor_oficial() {
        // Vetor da RFC 6455 seção 1.3
        assert_eq!(
            accept_para("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn websocket_echo_local_completo() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let srv = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut req = Vec::new();
            let mut b = [0u8; 1];
            while sock.read(&mut b).unwrap() > 0 {
                req.push(b[0]);
                if req.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            let req_str = String::from_utf8_lossy(&req);
            let key = req_str
                .lines()
                .find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case("sec-websocket-key")).map(|(_, v)| v.trim()))
                .unwrap();
            let acc = accept_para(key);
            write!(
                sock,
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {acc}\r\n\r\n"
            )
            .unwrap();
            let (_, op, payload) = ler_frame(&mut sock).unwrap().unwrap();
            assert_eq!(op, 1);
            assert_eq!(payload, b"hello luaria");
            // Servidor envia resposta sem máscara
            let mut resp = vec![0x81u8, payload.len() as u8];
            resp.extend_from_slice(&payload);
            sock.write_all(&resp).unwrap();
        });

        let mut creq = vec![b'C'];
        creq.extend_from_slice(format!("ws://127.0.0.1:{port}/echo").as_bytes());
        let cr = atender_ws(&creq);
        assert_eq!(cr.status, 200, "{}", String::from_utf8_lossy(&cr.corpo));
        let id = u32::from_le_bytes(cr.corpo.try_into().unwrap());

        let mut sreq = vec![b'S'];
        sreq.extend_from_slice(&id.to_le_bytes());
        sreq.extend_from_slice(b"hello luaria");
        assert_eq!(atender_ws(&sreq).status, 200);

        let mut recebido = Vec::new();
        for _ in 0..40 {
            let mut preq = vec![b'P'];
            preq.extend_from_slice(&id.to_le_bytes());
            let pr = atender_ws(&preq);
            assert_eq!(pr.status, 200);
            let count = u32::from_le_bytes(pr.corpo[1..5].try_into().unwrap());
            if count > 0 {
                let len = u32::from_le_bytes(pr.corpo[5..9].try_into().unwrap()) as usize;
                recebido = pr.corpo[9..9 + len].to_vec();
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(recebido, b"hello luaria");

        let mut xreq = vec![b'X'];
        xreq.extend_from_slice(&id.to_le_bytes());
        assert_eq!(atender_ws(&xreq).status, 200);
        srv.join().unwrap();
    }
}

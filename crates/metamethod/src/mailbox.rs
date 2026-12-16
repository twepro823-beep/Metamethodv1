//! Backend sem `ptrace` para Sober/Flatpak: Stub & Mailbox via `process_vm_readv`/`writev`.
//!
//! Em vez de `ptrace` + `mmap`, aproveita caudas livres de segmentos já mapeados:
//! 1. **Code tail** (`>= 0x200` bytes em região `r-xp` sem uso, ex.: padding pré-`.rodata` ou fim do segmento).
//! 2. **Mailbox** (`>= 0x800` bytes em região `rw-p`/`.bss` zerada ou já marcada com `MAILBOX_MAGIC`).
//! 3. **Hook da vtable de `Heartbeat`**: clona `0x140` bytes da vtable original para `mailbox + OFF_VTABLE`,
//!    troca o slot `step()` pelo stub no code tail e sobrescreve o `vptr` do job via `process_vm_writev`.

use std::io;
use std::time::Duration;

use crate::elf::Elf;
use crate::process::{regiao_toda_zerada, Alvo};

pub const MAILBOX_MAGIC: u64 = 0x6574_6f6d_6572_776c; // "lwremote"
pub const TAM_MAILBOX: usize = 0x800;
pub const TAM_STUB_MAX: usize = 0x200;
pub const TAM_VTABLE_CLONE: usize = 0x140;

// Layout da mailbox na cauda da `.bss` (em bytes a partir de `mailbox_addr`):
pub const OFF_MAGIC: u64 = 0x00;
pub const OFF_CMD: u64 = 0x08; // 0=idle, 1=run, 2=running, 3=done
pub const OFF_FN: u64 = 0x10;
pub const OFF_ARG0: u64 = 0x18;
pub const OFF_ARG1: u64 = 0x20;
pub const OFF_ARG2: u64 = 0x28;
pub const OFF_ARG3: u64 = 0x30;
pub const OFF_ARG4: u64 = 0x38;
pub const OFF_ARG5: u64 = 0x40;
pub const OFF_RET: u64 = 0x48;
pub const OFF_ORIG_VPTR: u64 = 0x50;
pub const OFF_JOB_ADDR: u64 = 0x58;
pub const OFF_ORIG_STEP: u64 = 0x60;
pub const OFF_STUB_ADDR: u64 = 0x68;
pub const OFF_VTABLE: u64 = 0x80; // 0x140 bytes de vtable clonada (+0x10 de cabeçalho RTTI/offset)
pub const OFF_SCRATCH: u64 = 0x200; // livre até TAM_MAILBOX (0x800) para strings/descritores

pub const CMD_IDLE: u64 = 0;
pub const CMD_RUN: u64 = 1;
pub const CMD_RUNNING: u64 = 2;
pub const CMD_DONE: u64 = 3;

#[derive(Debug, Clone, Copy)]
pub struct TaskSchedulerOffsets {
    pub task_scheduler_ptr: u64,
    pub jobs_ini: u64,
    pub jobs_fim: u64,
    pub job_nome: u64,
    pub job_dm_a: u64,
    pub job_dm_b: u64,
    pub step_slot_off: u64,
}

#[derive(Debug, Clone)]
pub struct MailboxHook {
    pub pid: i32,
    pub job_addr: u64,
    pub orig_vptr: u64,
    pub orig_step: u64,
    pub vtable_clone: u64,
    pub stub_addr: u64,
    pub mailbox_addr: u64,
}

impl MailboxHook {
    /// Restaura o `vptr` original do `Heartbeat` e aguarda 50ms antes de invalidar.
    pub fn desinstalar(&self, alvo: &Alvo) -> io::Result<()> {
        alvo.escrever(self.job_addr, &self.orig_vptr.to_le_bytes())?;
        std::thread::sleep(Duration::from_millis(50));
        Ok(())
    }

    /// Dispara `fn_addr(arg0, arg1)` no próximo tick de `Heartbeat` e aguarda conclusão.
    pub fn executar_chamada(&self, alvo: &Alvo, fn_addr: u64, arg0: u64, arg1: u64, timeout: Duration) -> io::Result<u64> {
        self.executar_chamada6(alvo, fn_addr, [arg0, arg1, 0, 0, 0, 0], timeout)
    }

    /// Dispara `fn_addr(a0..a5)` (SysV ABI 6 args) no próximo tick de `Heartbeat`.
    pub fn executar_chamada6(
        &self,
        alvo: &Alvo,
        fn_addr: u64,
        args: [u64; 6],
        timeout: Duration,
    ) -> io::Result<u64> {
        let mut frame = [0u8; 8 * 8];
        frame[0..8].copy_from_slice(&fn_addr.to_le_bytes());
        for (i, a) in args.iter().enumerate() {
            frame[(i + 1) * 8..(i + 2) * 8].copy_from_slice(&a.to_le_bytes());
        }
        // OFF_RET zerado
        alvo.escrever(self.mailbox_addr + OFF_FN, &frame)?;
        alvo.escrever(self.mailbox_addr + OFF_CMD, &CMD_RUN.to_le_bytes())?;

        let inicio = std::time::Instant::now();
        while inicio.elapsed() < timeout {
            if let Ok(cmd) = alvo.u64_em(self.mailbox_addr + OFF_CMD) {
                if cmd == CMD_DONE {
                    let ret = alvo.u64_em(self.mailbox_addr + OFF_RET)?;
                    let _ = alvo.escrever(self.mailbox_addr + OFF_CMD, &CMD_IDLE.to_le_bytes());
                    return Ok(ret);
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        Err(io::Error::new(io::ErrorKind::TimedOut, "mailbox call timed out"))
    }
}

/// Procura uma faixa executável livre (`>= tamanho_min` bytes de `0x00` ou `0xCC`)
/// na cauda do segmento `r-xp` ou no padding pré-`.rodata` do ELF.
pub fn encontrar_cauda_codigo(elf: &Elf, alvo: &Alvo, tamanho_min: usize) -> io::Result<u64> {
    let (exec_ini, exec_fim) = alvo.exec;
    if exec_fim <= exec_ini {
        return Err(io::Error::new(io::ErrorKind::NotFound, "no executable segment"));
    }

    let candidatos_off = candidatas_padding_codigo(elf, exec_fim - exec_ini, tamanho_min);
    for off in candidatos_off {
        let addr = alvo.base + off;
        if let Ok(bytes) = alvo.bytes(addr, tamanho_min) {
            if regiao_padding_livre(&bytes) {
                return Ok(addr);
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AddrNotAvailable,
        "no room for the stub in executable tail/padding",
    ))
}

fn regiao_padding_livre(bytes: &[u8]) -> bool {
    bytes.iter().all(|&b| b == 0x00 || b == 0xCC)
}

fn candidatas_padding_codigo(elf: &Elf, exec_len: u64, tamanho_min: usize) -> Vec<u64> {
    let mut out = Vec::new();
    // 1. Cauda direta do segmento executável (alinhada em 16 bytes)
    if exec_len >= tamanho_min as u64 {
        out.push((exec_len - tamanho_min as u64) & !0xF);
    }
    // 2. Padding pré-`.rodata` (entre tabelas dinâmicas/rela e `.rodata`, alinhado em 16 bytes)
    if let Some(rodata_va) = elf.sections.iter().find(|s| s.name == ".rodata").map(|s| s.addr) {
        let limite = (rodata_va as usize).min(elf.data.len());
        let mut i = limite;
        while i > 0 && (elf.data[i - 1] == 0x00 || elf.data[i - 1] == 0xCC) {
            i -= 1;
        }
        let alinhado = (i + 15) & !15;
        if limite.saturating_sub(alinhado) >= tamanho_min {
            out.push(alinhado as u64);
        }
    }
    out
}

/// Procura `>= tamanho_min` bytes livres (zerados ou com `MAILBOX_MAGIC`) na cauda da `.bss`
/// de `libroblox` ou de `/memfd:sober`.
pub fn encontrar_cauda_bss(alvo: &Alvo, tamanho_min: usize) -> io::Result<u64> {
    let mut candidatas = Vec::new();
    for (idx, f) in alvo.faixas.iter().enumerate() {
        let eh_rw = f.perm.starts_with("rw");
        if !eh_rw || f.fim.saturating_sub(f.ini) < tamanho_min as u64 {
            continue;
        }
        let pertence_libroblox = f.ini >= alvo.base && f.ini <= alvo.exec.1 + 0x2000_0000;
        let pertence_sober_bss = alvo.eh_sober
            && f.caminho.is_empty()
            && idx > 0
            && alvo.faixas[idx - 1].caminho.contains("/memfd:sober");
        if pertence_libroblox || pertence_sober_bss {
            candidatas.push((f.fim - tamanho_min as u64) & !0xF);
        }
    }

    for addr in candidatas {
        if let Ok(buf) = alvo.bytes(addr, tamanho_min) {
            let magic = u64::from_le_bytes(buf[..8].try_into().unwrap_or([0; 8]));
            if magic == MAILBOX_MAGIC || regiao_toda_zerada(&buf) {
                return Ok(addr);
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AddrNotAvailable,
        "no room for the mailbox after .bss",
    ))
}

/// Decodifica `std::string` (libc++ SSO: bit 0 de `b[0]` indica heap vs inline).
pub fn sso_string_de_bytes(alvo: &Alvo, raw: &[u8; 24]) -> Option<String> {
    if (raw[0] & 1) == 0 {
        let len = (raw[0] >> 1) as usize;
        if len > 22 {
            return None;
        }
        String::from_utf8(raw[1..1 + len].to_vec()).ok()
    } else {
        let len = u64::from_le_bytes(raw[8..16].try_into().ok()?) as usize;
        let ptr = u64::from_le_bytes(raw[16..24].try_into().ok()?);
        if len == 0 || len > 256 || ptr < 0x10000 {
            return None;
        }
        let buf = alvo.bytes(ptr, len).ok()?;
        String::from_utf8(buf).ok()
    }
}

/// Clona a vtable (`0x140` bytes a partir de `vptr - 0x10`) e substitui o slot `step` pelo stub.
pub fn clonar_e_patchear_vtable(orig_vtable_bloco: &[u8], step_slot_off: usize, stub_addr: u64) -> io::Result<Vec<u8>> {
    if orig_vtable_bloco.len() < TAM_VTABLE_CLONE {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "vtable buffer too small"));
    }
    let idx = 0x10 + step_slot_off;
    if idx + 8 > orig_vtable_bloco.len() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "step slot out of range"));
    }
    let mut clone = orig_vtable_bloco[..TAM_VTABLE_CLONE].to_vec();
    clone[idx..idx + 8].copy_from_slice(&stub_addr.to_le_bytes());
    Ok(clone)
}

/// Monta o stub x86-64 executado no `Heartbeat::step(this, ...)`:
/// se `[mailbox + OFF_CMD] == 1`, marca `2`, chama `fn(arg0..arg5)`, grava `ret`, marca `3`,
/// restaura registradores SysV e salta (`jmp`) para `orig_step`.
pub fn montar_stub_heartbeat(mailbox_addr: u64, orig_step: u64) -> Vec<u8> {
    let mut s = Vec::with_capacity(160);
    // 9 pushes (72 bytes): entrada tem RSP%16==8; 72 bytes deixa RSP%16==0 antes do call (SysV ABI)
    s.extend_from_slice(&[0x57, 0x56, 0x52, 0x51, 0x41, 0x50, 0x41, 0x51, 0x53]);

    // mov rbx, mailbox_addr
    s.extend_from_slice(&[0x48, 0xBB]);
    s.extend_from_slice(&mailbox_addr.to_le_bytes());
    // cmp qword ptr [rbx + OFF_CMD], 1
    s.extend_from_slice(&[0x48, 0x83, 0x7B, OFF_CMD as u8, 0x01]);
    let jne_skip = s.len();
    s.extend_from_slice(&[0x75, 0x00]); // jne .skip

    // mov qword ptr [rbx + OFF_CMD], 2 (CMD_RUNNING)
    s.extend_from_slice(&[0x48, 0xC7, 0x43, OFF_CMD as u8, 0x02, 0x00, 0x00, 0x00]);
    // Carrega arg0..arg5 nos registradores SysV (rdi, rsi, rdx, rcx, r8, r9)
    s.extend_from_slice(&[0x48, 0x8B, 0x7B, OFF_ARG0 as u8]); // mov rdi, [rbx + OFF_ARG0]
    s.extend_from_slice(&[0x48, 0x8B, 0x73, OFF_ARG1 as u8]); // mov rsi, [rbx + OFF_ARG1]
    s.extend_from_slice(&[0x48, 0x8B, 0x53, OFF_ARG2 as u8]); // mov rdx, [rbx + OFF_ARG2]
    s.extend_from_slice(&[0x48, 0x8B, 0x4B, OFF_ARG3 as u8]); // mov rcx, [rbx + OFF_ARG3]
    s.extend_from_slice(&[0x4C, 0x8B, 0x43, OFF_ARG4 as u8]); // mov r8,  [rbx + OFF_ARG4]
    s.extend_from_slice(&[0x4C, 0x8B, 0x4B, OFF_ARG5 as u8]); // mov r9,  [rbx + OFF_ARG5]
    // call qword ptr [rbx + OFF_FN]
    s.extend_from_slice(&[0xFF, 0x53, OFF_FN as u8]);
    // mov [rbx + OFF_RET], rax
    s.extend_from_slice(&[0x48, 0x89, 0x43, OFF_RET as u8]);
    // mov qword ptr [rbx + OFF_CMD], 3 (CMD_DONE)
    s.extend_from_slice(&[0x48, 0xC7, 0x43, OFF_CMD as u8, 0x03, 0x00, 0x00, 0x00]);

    let skip_target = s.len();
    s[jne_skip + 1] = (skip_target - (jne_skip + 2)) as u8;

    // Restaura registradores na ordem inversa e salta para `orig_step`
    s.extend_from_slice(&[0x5B, 0x41, 0x59, 0x41, 0x58, 0x59, 0x5A, 0x5E, 0x5F]);
    s.extend_from_slice(&[0x48, 0xB8]); // mov rax, orig_step
    s.extend_from_slice(&orig_step.to_le_bytes());
    s.extend_from_slice(&[0xFF, 0xE0]); // jmp rax
    s
}

/// Localiza o job `"Heartbeat"` no `TaskScheduler` via `process_vm_readv` e instala o hook de vtable.
pub fn instalar_heartbeat_hook(
    elf: &Elf,
    alvo: &Alvo,
    off: &TaskSchedulerOffsets,
    datamodel_esperado: Option<u64>,
) -> io::Result<MailboxHook> {
    let ts = alvo.u64_em(alvo.base + off.task_scheduler_ptr)?;
    if ts < 0x10000 {
        return Err(io::Error::new(io::ErrorKind::NotFound, "TaskScheduler is null"));
    }
    let jobs_ini = alvo.u64_em(ts + off.jobs_ini)?;
    let jobs_fim = alvo.u64_em(ts + off.jobs_fim)?;
    if jobs_ini < 0x10000 || jobs_fim <= jobs_ini {
        return Err(io::Error::new(io::ErrorKind::NotFound, "TaskScheduler jobs list empty"));
    }
    let qtd = ((jobs_fim - jobs_ini) / 16).min(0x100) as usize;
    let buf = alvo.bytes(jobs_ini, qtd * 16)?;

    let mut job_addr = None;
    for i in 0..qtd {
        let ptr = u64::from_le_bytes(buf[i * 16..i * 16 + 8].try_into().unwrap());
        if ptr < 0x10000 {
            continue;
        }
        let Ok(nome_raw) = alvo.bytes(ptr + off.job_nome, 24) else {
            continue;
        };
        let arr: [u8; 24] = nome_raw.try_into().unwrap();
        if sso_string_de_bytes(alvo, &arr).as_deref() != Some("Heartbeat") {
            continue;
        }
        if let Some(dm_esp) = datamodel_esperado {
            let Ok(a) = alvo.u64_em(ptr + off.job_dm_a) else { continue };
            let Ok(dm) = alvo.u64_em(a + off.job_dm_b) else { continue };
            if dm != dm_esp {
                continue;
            }
        }
        job_addr = Some(ptr);
        break;
    }
    let job_addr = job_addr.ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "no Heartbeat job found in TaskScheduler")
    })?;

    let mailbox_addr = encontrar_cauda_bss(alvo, TAM_MAILBOX)?;
    let magic_atual = alvo.u64_em(mailbox_addr + OFF_MAGIC).unwrap_or(0);
    let stub_salvo = alvo.u64_em(mailbox_addr + OFF_STUB_ADDR).unwrap_or(0);
    let stub_addr = if magic_atual == MAILBOX_MAGIC && stub_salvo >= alvo.exec.0 && stub_salvo < alvo.exec.1 {
        stub_salvo
    } else {
        encontrar_cauda_codigo(elf, alvo, TAM_STUB_MAX)?
    };

    let vptr = alvo.u64_em(job_addr)?;
    let vtable_base = mailbox_addr + OFF_VTABLE + 0x10;
    let orig_vptr = if vptr == vtable_base {
        alvo.u64_em(mailbox_addr + OFF_ORIG_VPTR)?
    } else {
        vptr
    };
    if orig_vptr < alvo.base || orig_vptr >= alvo.exec.1 + 0x2000_0000 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Heartbeat vtable outside libroblox"));
    }
    let orig_step = alvo.u64_em(orig_vptr + off.step_slot_off)?;
    if orig_step < alvo.exec.0 || orig_step >= alvo.exec.1 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Heartbeat step outside libroblox"));
    }

    let orig_vtable_bloco = alvo.bytes(orig_vptr - 0x10, TAM_VTABLE_CLONE)?;
    let vtable_clonada = clonar_e_patchear_vtable(&orig_vtable_bloco, off.step_slot_off as usize, stub_addr)?;
    let stub = montar_stub_heartbeat(mailbox_addr, orig_step);
    if stub.len() > TAM_STUB_MAX {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "stub exceeded TAM_STUB_MAX"));
    }

    if vptr == vtable_base {
        alvo.escrever(job_addr, &orig_vptr.to_le_bytes())?;
        std::thread::sleep(Duration::from_millis(50));
    }

    let zeros = [0u8; TAM_MAILBOX];
    alvo.escrever(mailbox_addr, &zeros)?;
    alvo.escrever(mailbox_addr + OFF_MAGIC, &MAILBOX_MAGIC.to_le_bytes())?;
    alvo.escrever(mailbox_addr + OFF_ORIG_VPTR, &orig_vptr.to_le_bytes())?;
    alvo.escrever(mailbox_addr + OFF_JOB_ADDR, &job_addr.to_le_bytes())?;
    alvo.escrever(mailbox_addr + OFF_ORIG_STEP, &orig_step.to_le_bytes())?;
    alvo.escrever(mailbox_addr + OFF_STUB_ADDR, &stub_addr.to_le_bytes())?;
    alvo.escrever(mailbox_addr + OFF_VTABLE, &vtable_clonada)?;
    alvo.escrever(stub_addr, &stub)?;
    alvo.escrever(job_addr, &vtable_base.to_le_bytes())?;

    Ok(MailboxHook {
        pid: alvo.pid,
        job_addr,
        orig_vptr,
        orig_step,
        vtable_clone: vtable_base,
        stub_addr,
        mailbox_addr,
    })
}

/// Resolve o endereço (VA no ELF) do slot GOT de `mmap` via `.rela.plt` / `.dynsym` / `.dynstr`.
pub fn resolver_mmap_got(elf: &Elf) -> Option<u64> {
    let rela = elf.sections.iter().find(|s| s.name == ".rela.plt")?;
    let dynsym = elf.sections.iter().find(|s| s.name == ".dynsym")?;
    let dynstr = elf.sections.iter().find(|s| s.name == ".dynstr")?;

    let r_ini = rela.offset as usize;
    let r_fim = r_ini + rela.size as usize;
    let s_ini = dynsym.offset as usize;
    let st_ini = dynstr.offset as usize;
    let st_fim = st_ini + dynstr.size as usize;
    if r_fim > elf.data.len() || st_fim > elf.data.len() {
        return None;
    }

    let mut off = r_ini;
    while off + 24 <= r_fim {
        let r_offset = u64::from_le_bytes(elf.data[off..off + 8].try_into().ok()?);
        let r_info = u64::from_le_bytes(elf.data[off + 8..off + 16].try_into().ok()?);
        let sym_idx = (r_info >> 32) as usize;
        let sym_off = s_ini + sym_idx * 24;
        if sym_off + 24 <= elf.data.len() {
            let st_name = u32::from_le_bytes(elf.data[sym_off..sym_off + 4].try_into().ok()?) as usize;
            let name_pos = st_ini + st_name;
            if name_pos < st_fim {
                let end = elf.data[name_pos..st_fim].iter().position(|&b| b == 0).map(|p| name_pos + p).unwrap_or(st_fim);
                if let Ok(nome) = std::str::from_utf8(&elf.data[name_pos..end]) {
                    if nome == "mmap" || nome == "mmap64" {
                        return Some(r_offset);
                    }
                }
            }
        }
        off += 24;
    }
    None
}

/// Resolve o endereço de `lua_newthread(L)` no ELF.
pub fn resolver_lua_newthread(elf: &Elf) -> Option<u64> {
    // Padrão: luaC_threadbarrier inline (`8A 03 A8 04 74 .. 48 8B 4B .. 24 FB 88 03`)
    // dentro da função `lua_newthread` (`55 48 89 E5 41 56 53 48 89 FB` + `48 83 C1 10`).
    for hit in crate::scan::find_all(&elf.data, &[0x8A, 0x03, 0xA8, 0x04, 0x74]) {
        if hit < 0x40 || hit + 0x60 > elf.data.len() {
            continue;
        }
        let Some(va_hit) = elf.off_to_va(hit as u64) else { continue };
        if !elf.in_exec(va_hit) {
            continue;
        }
        let window_after = &elf.data[hit..hit + 0x50];
        if !window_after.windows(3).any(|w| w == [0x24, 0xFB, 0x88]) {
            continue;
        }
        if !window_after.windows(4).any(|w| w == [0x48, 0x83, 0xC1, 0x10]) {
            continue;
        }
        // Procura o prólogo `55 48 89 E5 41 56 53 48 89 FB` nos últimos 0x40 bytes
        let prologo = [0x55, 0x48, 0x89, 0xE5, 0x41, 0x56, 0x53, 0x48, 0x89, 0xFB];
        if let Some(pos) = elf.data[hit - 0x40..hit].windows(prologo.len()).rposition(|w| w == prologo) {
            return elf.off_to_va((hit - 0x40 + pos) as u64);
        }
    }
    None
}

/// Dado o endereço do helper interno `resume(L, firstArg)` (`anchors.lua_resume`),
/// resolve a função pública `lua_resume(L, from, narg)` que faz `lea rsi, [rip + resume]`
/// e chama `luaD_rawrunprotected`.
pub fn resolver_lua_resume_publico(elf: &Elf, resume_interno: u64) -> Option<u64> {
    // Procura `48 8D 35 <disp32>` (`lea rsi, [rip + disp32]`) apontando para `resume_interno`
    for hit in crate::scan::find_all(&elf.data, &[0x48, 0x8D, 0x35]) {
        if hit < 0x50 || hit + 7 > elf.data.len() {
            continue;
        }
        let Some(va) = elf.off_to_va(hit as u64) else { continue };
        if !elf.in_exec(va) {
            continue;
        }
        let disp = i32::from_le_bytes(elf.data[hit + 3..hit + 7].try_into().ok()?) as i64;
        if (va as i64 + 7 + disp) as u64 == resume_interno {
            let prologo = [0x55, 0x48, 0x89, 0xE5];
            if let Some(pos) = elf.data[hit - 0x50..hit].windows(prologo.len()).rposition(|w| w == prologo) {
                return elf.off_to_va((hit - 0x50 + pos) as u64);
            }
        }
    }
    None
}

/// Resolve `TaskSchedulerOffsets` dinamicamente pelo padrão do singleton `TaskScheduler`
/// (`mov edi, 0x230` após `__cxa_guard_acquire` + `mov rdi, [rip+ts_ptr]`) validando ao vivo na memória.
pub fn resolver_task_scheduler(elf: &Elf, alvo: &Alvo) -> Option<TaskSchedulerOffsets> {
    // `bf 30 02 00 00 e8` = mov edi, 0x230; call operator new
    for hit in crate::scan::find_all(&elf.data, &[0xBF, 0x30, 0x02, 0x00, 0x00, 0xE8]) {
        if hit < 0x40 {
            continue;
        }
        let Some(va_hit) = elf.off_to_va(hit as u64) else { continue };
        if !elf.in_exec(va_hit) {
            continue;
        }
        // Procura `48 8B 3D <disp32>` (mov rdi, [rip+ts_ptr]) e `48 8D 3D <disp32>` (lea rdi, [rip+guard])
        let win = &elf.data[hit - 0x38..hit];
        let mut ts_ptrs = Vec::new();
        for i in 0..win.len().saturating_sub(7) {
            if win[i] == 0x48 && win[i + 1] == 0x8B && win[i + 2] == 0x3D {
                let disp = i32::from_le_bytes(win[i + 3..i + 7].try_into().ok()?) as i64;
                let ins_va = (va_hit as i64) - 0x38 + (i as i64) + 7;
                let target = (ins_va + disp) as u64;
                ts_ptrs.push(target);
            }
        }
        for ts_ptr in ts_ptrs {
            let Ok(ts) = alvo.u64_em(alvo.base + ts_ptr) else { continue };
            if ts < 0x10000 {
                continue;
            }
            // Testa offsets comuns do vetor de jobs (`0xd0`, `0xc8`, `0xd8`, `0xc0`)
            for jobs_ini_off in [0xd0u64, 0xc8, 0xd8, 0xc0] {
                let Ok(ini) = alvo.u64_em(ts + jobs_ini_off) else { continue };
                let Ok(fim) = alvo.u64_em(ts + jobs_ini_off + 8) else { continue };
                if ini < 0x10000 || fim <= ini || (fim - ini) % 16 != 0 {
                    continue;
                }
                let qtd = ((fim - ini) / 16) as usize;
                if qtd == 0 || qtd > 0x200 {
                    continue;
                }
                let Ok(buf) = alvo.bytes(ini, qtd.min(64) * 16) else { continue };
                let mut achou_hb = false;
                for j in 0..qtd.min(64) {
                    let ptr = u64::from_le_bytes(buf[j * 16..j * 16 + 8].try_into().unwrap());
                    if ptr < 0x10000 {
                        continue;
                    }
                    if let Ok(nome_raw) = alvo.bytes(ptr + 0x18, 24) {
                        let arr: [u8; 24] = nome_raw.try_into().unwrap();
                        if sso_string_de_bytes(alvo, &arr).as_deref() == Some("Heartbeat") {
                            achou_hb = true;
                            break;
                        }
                    }
                }
                if achou_hb {
                    return Some(TaskSchedulerOffsets {
                        task_scheduler_ptr: ts_ptr,
                        jobs_ini: jobs_ini_off,
                        jobs_fim: jobs_ini_off + 8,
                        job_nome: 0x18,
                        job_dm_a: 0x1a8,
                        job_dm_b: 0x1b0,
                        step_slot_off: 0x48,
                    });
                }
            }
        }
    }
    None
}

/// Desencripta um ponteiro XOR-ofuscado com o próprio endereço:
/// `lo = u32(addr) ^ (addr as u32)`, `hi = u32(addr+4) ^ (addr as u32)`.
pub fn ler_ptr_xor(alvo: &Alvo, addr: u64) -> io::Result<u64> {
    let raw = alvo.bytes(addr, 8)?;
    let k = addr as u32;
    let lo = u32::from_le_bytes(raw[0..4].try_into().unwrap()) ^ k;
    let hi = u32::from_le_bytes(raw[4..8].try_into().unwrap()) ^ k;
    Ok(((hi as u64) << 32) | (lo as u64))
}

/// Encontra `WaitingHybridScriptsJob` -> `ScriptContext*` -> `GlobalState` (`lua_State*`).
/// Retorna `(script_context, global_L)`.
pub fn encontrar_global_state_sober(
    alvo: &Alvo,
    off: &TaskSchedulerOffsets,
    prefer_core: bool,
) -> io::Result<(u64, u64)> {
    let ts = alvo.u64_em(alvo.base + off.task_scheduler_ptr)?;
    if ts < 0x10000 {
        return Err(io::Error::new(io::ErrorKind::NotFound, "TaskScheduler is null"));
    }
    let ini = alvo.u64_em(ts + off.jobs_ini)?;
    let fim = alvo.u64_em(ts + off.jobs_fim)?;
    if ini < 0x10000 || fim <= ini {
        return Err(io::Error::new(io::ErrorKind::NotFound, "TaskScheduler jobs list empty"));
    }
    let qtd = ((fim - ini) / 16).min(0x100) as usize;
    let buf = alvo.bytes(ini, qtd * 16)?;
    let offs = if prefer_core { [0x6e8u64, 0x3f8] } else { [0x3f8u64, 0x6e8] };
    let mut found_sc = false;
    for i in 0..qtd {
        let ptr = u64::from_le_bytes(buf[i * 16..i * 16 + 8].try_into().unwrap());
        if ptr < 0x10000 {
            continue;
        }
        let Ok(nome_raw) = alvo.bytes(ptr + off.job_nome, 24) else { continue };
        let arr: [u8; 24] = nome_raw.try_into().unwrap();
        if sso_string_de_bytes(alvo, &arr).as_deref() == Some("WaitingHybridScriptsJob") {
            let Ok(sc) = alvo.u64_em(ptr + 0x1b0) else { continue };
            if sc < 0x10000 {
                continue;
            }
            found_sc = true;
            for gs_off in offs {
                if let Ok(l) = ler_ptr_xor(alvo, sc + gs_off) {
                    if l >= 0x10000 {
                        if let Ok(head) = alvo.bytes(l, 0x90) {
                            if head[0] == 8 {
                                return Ok((sc, l));
                            }
                        }
                    }
                }
            }
        }
    }
    if !found_sc {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "WaitingHybridScriptsJob / ScriptContext not found",
        ));
    }
    Err(io::Error::new(io::ErrorKind::NotFound, "could not decrypt GlobalState from ScriptContext"))
}

#[cfg(test)]
mod testes {
    use super::*;
    use iced_x86::{Decoder, DecoderOptions, Mnemonic};

    #[test]
    fn stub_heartbeat_desmonta_valido_e_termina_em_jmp() {
        let stub = montar_stub_heartbeat(0x7000_1000_0000, 0x7000_2000_1234);
        assert!(stub.len() <= TAM_STUB_MAX);
        let mut d = Decoder::with_ip(64, &stub, 0x7000_0022_4800, DecoderOptions::NONE);
        let mut ops = Vec::new();
        while d.can_decode() {
            ops.push(d.decode());
        }
        assert!(ops.iter().all(|i| !i.is_invalid()));
        assert_eq!(ops.last().unwrap().mnemonic(), Mnemonic::Jmp);
    }

    #[test]
    fn clonar_e_patchear_vtable_troca_apenas_step() {
        let mut orig = vec![0xAAu8; TAM_VTABLE_CLONE];
        orig[0x10 + 0x48..0x10 + 0x50].copy_from_slice(&0x1111_2222_3333_4444u64.to_le_bytes());
        let cloned = clonar_e_patchear_vtable(&orig, 0x48, 0xDEAD_BEEF_CAFE_0000).unwrap();
        assert_eq!(cloned.len(), TAM_VTABLE_CLONE);
        assert_eq!(&cloned[..0x58], &orig[..0x58]);
        assert_eq!(
            u64::from_le_bytes(cloned[0x58..0x60].try_into().unwrap()),
            0xDEAD_BEEF_CAFE_0000
        );
        assert_eq!(&cloned[0x60..], &orig[0x60..]);
    }

    #[test]
    fn regiao_padding_livre_aceita_zeros_e_int3() {
        assert!(regiao_padding_livre(&[0x00; 512]));
        assert!(regiao_padding_livre(&[0xCC; 512]));
        assert!(!regiao_padding_livre(&[0x00, 0x00, 0x48, 0x00]));
    }
}

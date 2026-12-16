//! Conexão com o cliente: valida as âncoras do payload e reconecta
//! quando o jogo troca (processo novo, pid reaproveitado, payload remapeado).

use crate::eh_frame::Indice;
use crate::elf::Elf;
use crate::engine::{hex, ErroMotor, Motor};
use crate::hook::Hook;
use crate::estado_jogo::{decidir, Decisao, Identidade, Motivo};
use crate::process::Alvo;
use crate::vm::Anchors;

impl Motor {
    /// Confere, no payload vivo, que as âncoras resolvidas são coerentes: todas
    /// presentes, cada uma dentro de uma função do `.eh_frame` do **arquivo** e
    /// com os mesmos bytes no processo vivo (prova de que a base derivada dos
    /// maps aponta para o mesmo payload que o ELF lido). Payload que não passa
    /// nisso falha alto antes de qualquer chamada.
    pub(crate) fn validar_ancoras(
        alvo: &Alvo,
        elf: &Elf,
        indice: &Indice,
        anchors: &Anchors,
    ) -> Result<(), ErroMotor> {
        const TAM_PROLOGO: usize = 16;
        let checar = |nome: &str, off: Option<u64>| -> Result<(), ErroMotor> {
            let Some(o) = off else {
                return Err(ErroMotor::SemAncoras);
            };
            if indice.contendo(o).is_none() {
                return Err(ErroMotor::Io(format!("{nome} (+{o:#x}) outside any function in the payload")));
            }
            let vivos = alvo
                .bytes(alvo.base + o, TAM_PROLOGO)
                .map_err(|e| ErroMotor::Io(format!("{nome}: {e}")))?;
            let Some(arquivo) = elf.bytes_at(o, TAM_PROLOGO) else {
                return Err(ErroMotor::Io(format!("{nome} (+{o:#x}) unreadable in the payload file")));
            };
            if vivos != arquivo && !eh_freio_legado(alvo, o) {
                return Err(ErroMotor::Io(format!(
                    "{nome} (+{o:#x}) prologue differs from the file ({} vs {}); payload remapped?",
                    hex(arquivo),
                    hex(&vivos)
                )));
            }
            Ok(())
        };
        checar("luau_load", anchors.luau_load)?;
        checar("luau_load_wrapper", anchors.luau_load_wrapper)?;
        checar("luaD_call", anchors.lua_d_call)?;
        Ok(())
    }

    fn identidade_de(pid: i32) -> Option<Identidade> {
        let alvo = Alvo::novo(pid).ok()?;
        Some(Identidade {
            pid,
            inicio: crate::process::inicio_do_processo(pid)?,
            base: alvo.base,
        })
    }

    /// Garante que o motor aponta para o cliente que está vivo agora. Troca de
    /// jogo costuma significar processo novo: tudo que dependia do processo
    /// antigo (base, hook, estados rejeitados) é descartado e as âncoras são
    /// revalidadas do zero. Falha alto com `SemCliente` se não há cliente.
    pub fn revalidar(&mut self, log: &mut Vec<String>) -> Result<(), ErroMotor> {
        self.revalidar_excluindo(log, &[])
    }

    /// `outros` são pids de clientes que já têm motor: o substituto nunca cai neles.
    pub fn revalidar_excluindo(&mut self, log: &mut Vec<String>, outros: &[i32]) -> Result<(), ErroMotor> {
        let atual = Self::identidade_de(self.pid);
        let substituto = match atual {
            Some(_) => None,
            None => {
                let excluidos = [outros, &[self.pid]].concat();
                let pid = crate::process::escolher_candidato(&crate::process::candidatos_payload(), &excluidos);
                pid.and_then(Self::identidade_de)
            }
        };
        match decidir(&self.identidade, atual.as_ref(), substituto.as_ref()) {
            Decisao::Manter => Ok(()),
            Decisao::ClienteSumiu => Err(ErroMotor::SemCliente),
            Decisao::Reconectar(motivo) => {
                let novo_pid = substituto.map(|i| i.pid).unwrap_or(self.pid);
                log.push(format!("client switched ({}): reconnecting to pid {novo_pid}", descrever(motivo)));
                *self = Motor::conectar_pid(novo_pid)?;
                Ok(())
            }
        }
    }
}

/// Reconhece o freio do próprio Luaria pendurado por uma sessão anterior que
/// morreu sem limpar: prólogo do alvo vira `ff 25 00 00 00 00 <stub>` com o
/// stub dentro da faixa executável do payload e primeiro byte 0x50 — os mesmos
/// critérios de `Hook::adotar`. Tolerar isso aqui importa porque a sessão nova
/// solta o freio logo depois da validação (`soltar_hook`), e falhar antes
/// esconderia o único remapeamento que o projeto sabe desfazer.
fn eh_freio_legado(alvo: &Alvo, off: u64) -> bool {
    Hook::adotar(alvo, off).is_ok()
}

fn descrever(m: Motivo) -> &'static str {
    match m {
        Motivo::PidNovo => "old process died",
        Motivo::ProcessoReaproveitado => "pid reused",
        Motivo::PayloadRemapeado => "payload remapped",
    }
}

# Security bits (`registryfree`) per payload

Roblox's Luau keeps three violation bits in the high bits of a 32-bit field of
`global_State` (bits 28 `vm-operand`, 29 `gc-object`, 30 `bytecode-sig`; clean =
`0x7`). The idea and the bit names come from
[Luau-Violation-Reader](https://github.com/papernikky/Luau-Violation-Reader);
the measurement below is ours.

The offset is found from the client binary alone, without a live session:

```sh
CARGO_TARGET_DIR=$HOME/.cache/luaria-target cargo build --release --bin luaria-offsets
~/.cache/luaria-target/release/luaria-offsets seguranca \
    ~/.local/share/mocktail/payloads/<build>/libroblox.so [l_global...]
```

It decodes every executable byte with `iced-x86`, keeps a record of
`reg -> [base + disp]` loads inside each straight-line block, and votes for
`(l_global, disp)` whenever an instruction tests/clears the masks `0x1000_0000`,
`0x2000_0000` or `0x4000_0000` on `[G + disp]` where `G` came from `[L + l_global]`.

| payload | `L->global` | `registryfree` | evidence |
|---|---|---|---|
| `3222-a67a91…` | `0x18` | `0x630` | `and dword [rax+630h],0BFFFFFFFh` / `0EFFFFFFFh` (3×) |
| `24086-b05839…` | `0x48` | `0x628` | `and dword [rax+628h],0BFFFFFFFh` / `0EFFFFFFFh` (3×) |

Live reading on 3222 (raw dword at `G+0x630`):

```
antes=0x7(0x7000525d)  load=0x3(0x3000525d)  fim=0x3(0x30005578)
```

The low 28 bits are the registry free-list index (21,085 → 21,880, +795
slots during one chunk) and bits 28–30 are the security flags: that is the
`int registryfree; // next free slot in registry` field of Luau's
`global_State`, with the flags packed in the high nibble. This confirms the
field identity; the flags were cleared by our load (`0x7 → 0x3`, bit 30
`bytecode-sig`) and restored later in a previous run (the next execution
started at `0x7` again). Whether the client reports the flags to Roblox is
not established.

Offsets are per build. When the client updates, re-measure with the command
above and add the pair to `violacoes::registry_free_para`, or set
`LUARIA_REGISTRY_FREE` for a one-off run.

`0xBFFFFFFF` clears bit 30 and `0xEFFFFFFF` clears bit 28, which is exactly the
violation bookkeeping. The engine reads the field before and after each chunk
(`Motor::relatar_violacoes`) and logs `violations: 0x7 -> 0x3 (bytecode-sig)`
only when it changed or is not clean; `LUARIA_VIOLACOES=1` also shows the clean
line and `LUARIA_REGISTRY_FREE=0x…` overrides the offset for an unmeasured build.

## Versões de bytecode que o `luau_load` aceita

`luaria-offsets versao <so>` acha a string de erro
`"%s: bytecode version mismatch (expected [%d..%d], got %d)"` em `.rodata`, o
`lea rsi,[rip+…]` que a referencia e os imediatos carregados em `ecx`/`r8d`
antes do `call` (MIN/MAX). O mesmo para a mensagem de versão de tipos.

| payload | bytecode | tipos |
|---|---|---|
| `3222-a67a91…` | `[3..14]` | `[1..3]` |
| `24086-b05839…` | `[3..14]` | `[1..3]` |

A release pública fixada em `tools/luau.sh` é a **0.735** (commit
`367f9d83cc29804a6d5938ec85b6116d34d8743b`), cujo `LBC_VERSION_TARGET` é 9; a
0.749 usa 14. As duas caem dentro da faixa aceita, então a versão do header
sozinha não explica o bit 30 caindo: ele é apagado num caminho de
hash/assinatura do próprio load (`0x2719f5b` no 3222).

## Monitor contínuo

Os três pontos do motor (antes, depois do load, depois da call) perdem uma
violação que caia e volte antes do fim da execução. O monitor
(`violacoes::Monitor`) amostra `G + registryfree` numa thread do host a cada
`LUARIA_MONITOR_MS` ms (padrão 5) enquanto o chunk roda e registra a primeira
leitura, cada transição dos três bits e um resumo por estado:

```
monitor: violations 0x7(0x7000525d) at 0 ms (clean)
monitor: violations 0x3(0x30005260) at 14 ms (bytecode-sig)
monitor: violations 0x7(0x70005578) at 61 ms (clean)
monitor: 812 samples, states: 0x7(798), 0x3(14); registry index 0x525d -> 0x5578
```

O índice muda a cada alocação e não é evento: a transição é decidida só pelos
três bits. O monitor **só lê**: durante a execução a VM escreve no mesmo dword,
e um read-modify-write nosso poderia reverter o índice da free-list entre a
leitura e a escrita. A restauração continua depois da call, com as threads
paradas, em `Motor::restaurar_violacoes`.

A janela do monitor é maior que a chamada remota: o embrulho do script faz
`coroutine.yield()` e agenda o corpo com `task.defer`, então o script roda no
escalonador do jogo depois que a call retorna e o hook é solto. Por isso o
monitor é colhido só depois de `LUARIA_MONITOR_CAUDA_MS` (padrão 2000 ms) de
amostragem com o jogo já rodando. Uma execução de 2 s rende ~400 amostras na
janela inteira.

## Limpeza final

Depois da cauda, com as threads paradas de novo, `Motor::limpar_violacoes_final`
devolve os três bits a `0x7` por read-modify-write que preserva o índice da
free-list, cobrindo também violações que já existiam antes do chunk (o restore
por referência não as toca de propósito). Medido ao vivo: o exec começa em
`0x7`, o load derruba o bit 30, a execução derruba o bit 28 por volta de 5 ms,
e a limpeza final devolve `0x7(0x70005184)` sem mexer no índice. É escrita, não
prevenção: se o anti-cheat lê o bit no meio da execução, a limpeza posterior não
desfaz a leitura. `LUARIA_LIMPAR_VIOLACOES=0` desliga.

## Restauração por read-modify-write

`violacoes::ligar_bits` lê o dword, faz `or` só no nibble alto e grava de volta:
o índice da free-list nos 28 bits baixos nunca é sobrescrito. O motor usa isso
em `Motor::restaurar_violacoes` depois do load (só o bit 30, se ele estava de pé
antes e caiu) e depois da call (todos os bits que caíram, se a execução
terminou Ok). Cada restauração vira uma linha
`violations restored (…): 0x3(0x3000…) -> 0x7(0x7000…); registry index …`.
`LUARIA_RESTAURAR_VIOLACOES=0` desliga. Ler o índice é sempre
`Violacoes::indice()` (`& 0x0FFF_FFFF`).

## Caminho do reader até a telemetria

O reader que faz AND entre as duas VMs começa em `0x473dbe9` no 3222.
`luaria-offsets refs <so> <va>` (nova tabela de xrefs) mostra **zero** chamadores
diretos e **zero** referências de dados a esse endereço: ele é alcançado de
forma indireta (callback/vtable).

Desmontado no 3222, o reader busca dois estados por `0x35afa70` (índices 2 e 3)
via `0x473db4c`, e lê `L->global` (`+0x18`), `[G+0x630]` e `shr 28`: os três bits
reduzidos a `0..7`. É exatamente o campo descrito abaixo.

O reader não é a entrada da função: ela começa em `0x473dbde` (o `0x473dbe9` é
só onde a desmontagem começou). Com o endereço certo, a tabela de xrefs mostra
**um** chamador, `0x6509023`, e ali está o caminho de telemetria no próprio 3222:

```
call 0x46c5108            ; obtém o objeto de estado
test rax,rax ; je ...
mov  rdi,rax
call 0x473dbde            ; reader -> bits em eax
mov  [rbx+0x60],eax        ; guarda o resultado no objeto (PingItem+0x60)
```

É o mesmo formato do achado externo (`PingItem+96`), no nosso payload. Antes, o
endereço errado fazia o xrefs responder zero chamadores e a conclusão era
"alcançado indiretamente".

Um RE externo (build da classe 0.746, `registryfree=0x628`) fechou o caminho até
o servidor:

- os bits 28/29/30 ficam em `global_State+1576` (`0x628` naquele build);
- o único coletor é `sub_42D5EC8`, cujo único chamador é o construtor do
  `RBX::Network::Replicator::PingItem` (`sub_609EECA`), que guarda o resultado
  em `PingItem+96`;
- o serializador do PingItem (`sub_609F2CC`) grava `[+64] ^ [+96]` no pacote:
  o estado vai mascarado por XOR com o timestamp do ping, dentro do ping normal
  de replicação cliente→servidor.

Endereços desse build, não deste. Conclusão que vale para qualquer um: se os
bits estiverem sujos no instante da leitura, o valor viaja para o servidor pelo
ping. Por isso a correção certa é impedir a queda do bit, não só limpá-la depois.

## Desarmar os sites que apagam os bits

`seguranca.rs` acha os ANDs que apagam os bits sem símbolo: o imediato é a
máscara (`0xBFFF_FFFF` apaga 30, `0xEFFF_FFFF` apaga 28, `0xDFFF_FFFF` apaga 29)
e o deslocamento é o `registryfree` do payload; a instrução é validada com
iced-x86. `Motor::desarmar_seguranca` troca cada uma por um NOP de 10 bytes,
com as threads paradas, só quando os bytes atuais batem com o arquivo do
payload (payload novo nunca é patchado às cegas) e de forma idempotente.
`LUARIA_DESARMAR_SEGURANCA=0` desliga.

Medido ao vivo no 3222 com um script de 200 ms que antes derrubava o bit 28
(~5 ms depois do início):

```
antes:  monitor: violations 0x6(…) at 5 ms (vm-operand), resto 0x6
depois: security sites disarmed: 3/3 (bits no longer cleared)
        monitor: 408 samples in 2070 ms, all clean (0x7)
```

Nos três sites do 3222 as flags do AND são sobrescritas antes de qualquer
desvio (`jmp` logo depois ou `mov`/`cmp` que regravam as flags), então o NOP
não muda fluxo.

## Bytecode Auth Check

A string `"Bytecode Auth Check missing or wrong version."` existe no 3222 em
`.rodata` (`0x32b516`). No x86_64 ela é usada em dois pontos, ambos com a mesma
checagem:

```
cmpq $0x0,0x3898(%r14)    ; o objeto do auth check
je   <throw>
```

(`0x64185f7` → `0x64199f5` e `0x641c7bc` → `0x641c84d`). No 0.746 arm64 do
Discord o mesmo check é `ldr x8,[x20+0x3b48]; cbz x8, throw`. O campo é o objeto
de autenticação de bytecode do cliente; se ele sumir, o cliente lança essa
exceção. Nas execuções validadas ele não dispara.

## Bit 29 (`gc-object`)

Neste caminho o chunk é carregado pelo `luau_load` do próprio cliente com o
`lua_State` do jogo: `Proto`, constantes, tabelas e as closures C das nativas
nascem todos no `global_State` alvo. Não há `Proto*` compartilhado entre VMs no
código atual, então o bit 29 não tem o que detectar aqui. Se algum dia um
argumento vier de outra VM, ele tem de ser clonado para o `global_State` alvo
antes de entrar no chunk.

## O que ainda falta (precisa de sessão ao vivo)

- Hookar os dois sites que apagam o bit 28 (`0x35fb476`, `0x36019e0` no 3222),
  o que apaga o bit 30 (`0x2719f5b`) e o reader (`0x473dbe9`) para amostrar o
  dword a cada N instruções durante o `luaV_execute`.
- Diff de bytecode contra a saída do compilador do cliente: o cliente só
  recebe bytecode pronto (o compilador roda no servidor), então a referência
  vem de `getscriptbytecode` numa sessão ao vivo, não do `.so`.
- Critério de aceite (três execuções reais com `antes=load=fim=0x7` e o índice
  baixo crescendo): sem cliente aberto não há como fechar aqui.

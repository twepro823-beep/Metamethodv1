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
forma indireta (callback/vtable), então se Roblox reporta os bits ao backend
continua **não provado**.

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
